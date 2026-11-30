//! Wake-word projects on disk.
//!
//! ```text
//! <data dir>/
//!   studio.json                       active model + optional-data state
//!   projects/<id>/project.json        phrase, people, counts, job state, metrics
//!   projects/<id>/raw/pos/<person>/<nnn>.pcm         one take each (i16 LE, 16 kHz)
//!   projects/<id>/raw/{speech,background}/<person>_<rec>_<seq>.pcm   chunked recordings
//!   projects/<id>/work/...            synthesized clips, features, checkpoint
//!   models/<id>-v<n>.onnx + .json     what displays download
//!   cache/...                         phrase-independent synthesis, downloaded data
//! ```
//!
//! Every write is a temporary file renamed into place. Names that come from a
//! display (project ids, people, indexes) are checked here so nothing a client sends
//! can reach outside the data folder.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use super::eval::Metrics;
use super::synth::Variety;

pub const MAX_PROJECTS: usize = 10;
pub const MAX_PEOPLE: usize = 8;
pub const MAX_TAKES_PER_PERSON: usize = 60;
/// Seconds of each of speech and background per project.
pub const MAX_RECORDING_SECS: usize = 5 * 60;
/// A positive take is at most this long.
pub const MAX_TAKE_SECS: f32 = 4.0;
pub const MAX_PROJECT_BYTES: u64 = 150 * 1024 * 1024;

/// Where a project's training job is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Takes are still being recorded.
    Collecting,
    Queued,
    Synthesizing,
    Featurizing,
    Training,
    Evaluating,
    Exporting,
    Ready,
    Failed,
    Cancelled,
}

impl JobState {
    /// A job in one of these states is (or should be) running.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::Synthesizing
                | Self::Featurizing
                | Self::Training
                | Self::Evaluating
                | Self::Exporting
        )
    }
}

/// What kind of audio an upload carries.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UploadKind {
    Positive,
    Speech,
    Background,
    /// A household member saying the near-misses ("Okay Bruce", "Hey Brutus") when
    /// prompted: the hardest negatives, in the voices that matter.
    Near,
}

impl UploadKind {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "positive" => Self::Positive,
            "speech" => Self::Speech,
            "background" => Self::Background,
            "near" => Self::Near,
            _ => bail!("unknown upload kind {s:?}"),
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Counts {
    /// Positive takes per person.
    pub takes: BTreeMap<String, usize>,
    pub speech_secs: f32,
    pub background_secs: f32,
    #[serde(default)]
    pub near_secs: f32,
}

impl Counts {
    pub fn total_takes(&self) -> usize {
        self.takes.values().sum()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Project {
    pub id: String,
    pub phrase: String,
    pub slug: String,
    pub created_ms: u64,
    pub state: JobState,
    /// Human-readable step within the state, for progress screens.
    pub stage: String,
    /// 0..1 through the whole job.
    pub progress: f32,
    pub error: Option<String>,
    pub counts: Counts,
    /// Bumped by each successful training run.
    pub model_version: u32,
    pub metrics: Option<Metrics>,
    pub seed: u64,
}

/// A trained model as listed to displays.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelMeta {
    pub format: u32,
    pub id: String,
    pub phrase: String,
    pub slug: String,
    pub version: u32,
    pub sha256: String,
    pub bytes: usize,
    pub input_shape: [usize; 3],
    /// The feature models the classifier expects (the display's bundled copies).
    pub mel_sha256: String,
    pub emb_sha256: String,
    pub threshold: f32,
    pub active_threshold: f32,
    pub smoothing_window: u32,
    pub metrics: Metrics,
    pub synth_variety: Variety,
    /// Trained with the optional non-commercial download.
    pub trained_with_extra_data: bool,
    pub created_ms: u64,
}

/// The household-wide choice and the optional download's state.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StudioState {
    /// The model every following display uses; `None` = the built-in wake word.
    pub active: Option<ActiveModel>,
    /// The household accepted the optional download's non-commercial licence.
    #[serde(default)]
    pub extra_data_accepted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveModel {
    pub id: String,
    pub version: u32,
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        fs::create_dir_all(root.join("projects"))?;
        fs::create_dir_all(root.join("models"))?;
        fs::create_dir_all(root.join("cache"))?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn project_dir(&self, id: &str) -> Result<PathBuf> {
        check_id(id)?;
        Ok(self.root.join("projects").join(id))
    }

    pub fn work_dir(&self, id: &str) -> Result<PathBuf> {
        Ok(self.project_dir(id)?.join("work"))
    }

    pub fn studio(&self) -> StudioState {
        read_json(&self.root.join("studio.json")).unwrap_or_default()
    }

    pub fn save_studio(&self, s: &StudioState) -> Result<()> {
        write_json(&self.root.join("studio.json"), s)
    }

    pub fn create(&self, phrase: &str, slug: &str, seed: u64) -> Result<Project> {
        ensure!(
            self.list()?.len() < MAX_PROJECTS,
            "There are already {MAX_PROJECTS} wake words. Delete one first."
        );
        let id = format!("{slug}-{:06x}", seed & 0xff_ffff);
        let p = Project {
            id: id.clone(),
            phrase: phrase.into(),
            slug: slug.into(),
            created_ms: crate::clock::now_millis() as u64,
            state: JobState::Collecting,
            stage: String::new(),
            progress: 0.0,
            error: None,
            counts: Counts::default(),
            model_version: 0,
            metrics: None,
            seed,
        };
        fs::create_dir_all(self.project_dir(&id)?.join("raw"))?;
        self.save(&p)?;
        Ok(p)
    }

    pub fn load(&self, id: &str) -> Result<Project> {
        read_json(&self.project_dir(id)?.join("project.json"))
            .with_context(|| format!("no wake word project {id}"))
    }

    pub fn save(&self, p: &Project) -> Result<()> {
        write_json(&self.project_dir(&p.id)?.join("project.json"), p)
    }

    /// Projects, newest first.
    pub fn list(&self) -> Result<Vec<Project>> {
        let mut out = Vec::new();
        for e in fs::read_dir(self.root.join("projects"))? {
            let e = e?;
            if let Some(name) = e.file_name().to_str() {
                if let Ok(p) = self.load(name) {
                    out.push(p);
                }
            }
        }
        out.sort_by(|a, b| b.created_ms.cmp(&a.created_ms));
        Ok(out)
    }

    /// Remove a project, its work, and its models.
    pub fn delete(&self, id: &str) -> Result<()> {
        let dir = self.project_dir(id)?;
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        for e in fs::read_dir(self.root.join("models"))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(&format!("{id}-v")) {
                fs::remove_file(e.path())?;
            }
        }
        let mut studio = self.studio();
        if studio.active.as_ref().is_some_and(|a| a.id == id) {
            studio.active = None;
            self.save_studio(&studio)?;
        }
        Ok(())
    }

    /// Store one uploaded piece of audio and update the project's counts. A retry
    /// of the same `(kind, person, index, seq)` overwrites rather than adds.
    pub fn put_audio(
        &self,
        id: &str,
        kind: UploadKind,
        person: &str,
        index: usize,
        seq: usize,
        pcm: &[i16],
    ) -> Result<Project> {
        let mut p = self.load(id)?;
        ensure!(
            matches!(
                p.state,
                JobState::Collecting | JobState::Ready | JobState::Failed | JobState::Cancelled
            ),
            "This wake word is training right now."
        );
        let person = check_person(person)?;
        let path = self.audio_path(id, kind, &person, index, seq)?;
        let replacing = path.exists();
        match kind {
            UploadKind::Positive => {
                ensure!(
                    index < MAX_TAKES_PER_PERSON,
                    "That's enough takes for one person."
                );
                ensure!(
                    pcm.len() as f32 <= MAX_TAKE_SECS * 16_000.0,
                    "A take can be at most {MAX_TAKE_SECS} seconds."
                );
                if !p.counts.takes.contains_key(&person) {
                    ensure!(
                        p.counts.takes.len() < MAX_PEOPLE,
                        "That's the most people one wake word can have."
                    );
                }
            }
            UploadKind::Speech | UploadKind::Background | UploadKind::Near => {
                let secs = self.recorded_secs(id, kind)?;
                ensure!(
                    secs + pcm.len() as f32 / 16_000.0 <= MAX_RECORDING_SECS as f32 + 1.0,
                    "That's enough of this kind of recording."
                );
            }
        }
        ensure!(
            dir_bytes(&self.project_dir(id)?.join("raw")) + (pcm.len() * 2) as u64
                <= MAX_PROJECT_BYTES,
            "This wake word has used all its storage."
        );
        write_pcm(&path, pcm)?;
        if !replacing || kind != UploadKind::Positive {
            self.recount(&mut p)?;
        }
        // New audio after a finished run means the next run is a retrain.
        if matches!(p.state, JobState::Failed | JobState::Cancelled) {
            p.state = JobState::Collecting;
            p.error = None;
        }
        self.save(&p)?;
        Ok(p)
    }

    pub fn delete_take(&self, id: &str, person: &str, index: usize) -> Result<Project> {
        let mut p = self.load(id)?;
        let person = check_person(person)?;
        let path = self.audio_path(id, UploadKind::Positive, &person, index, 0)?;
        if path.exists() {
            fs::remove_file(path)?;
        }
        self.recount(&mut p)?;
        self.save(&p)?;
        Ok(p)
    }

    fn audio_path(
        &self,
        id: &str,
        kind: UploadKind,
        person: &str,
        index: usize,
        seq: usize,
    ) -> Result<PathBuf> {
        let raw = self.project_dir(id)?.join("raw");
        Ok(match kind {
            UploadKind::Positive => raw.join("pos").join(person).join(format!("{index:03}.pcm")),
            UploadKind::Speech => raw
                .join("speech")
                .join(format!("{person}_{index:03}_{seq:04}.pcm")),
            UploadKind::Background => raw
                .join("background")
                .join(format!("{person}_{index:03}_{seq:04}.pcm")),
            UploadKind::Near => raw
                .join("near")
                .join(format!("{person}_{index:03}_{seq:04}.pcm")),
        })
    }

    fn recorded_secs(&self, id: &str, kind: UploadKind) -> Result<f32> {
        let dir = self.project_dir(id)?.join("raw").join(kind_dir(kind));
        Ok(dir_bytes(&dir) as f32 / 32_000.0)
    }

    fn recount(&self, p: &mut Project) -> Result<()> {
        let raw = self.project_dir(&p.id)?.join("raw");
        let mut takes = BTreeMap::new();
        if let Ok(people) = fs::read_dir(raw.join("pos")) {
            for person in people.flatten() {
                let n = fs::read_dir(person.path())?.count();
                if n > 0 {
                    takes.insert(person.file_name().to_string_lossy().to_string(), n);
                }
            }
        }
        p.counts = Counts {
            takes,
            speech_secs: dir_bytes(&raw.join("speech")) as f32 / 32_000.0,
            background_secs: dir_bytes(&raw.join("background")) as f32 / 32_000.0,
            near_secs: dir_bytes(&raw.join("near")) as f32 / 32_000.0,
        };
        Ok(())
    }

    /// Every positive take: `(person, pcm)`, in a stable order.
    pub fn takes(&self, id: &str) -> Result<Vec<(String, Vec<i16>)>> {
        let mut out = Vec::new();
        let pos = self.project_dir(id)?.join("raw").join("pos");
        for (person, files) in sorted_tree(&pos)? {
            for f in files {
                out.push((person.clone(), read_pcm(&f)?));
            }
        }
        Ok(out)
    }

    /// Each speech or background recording, its chunks joined: `(person, pcm)`.
    pub fn recordings(&self, id: &str, kind: UploadKind) -> Result<Vec<(String, Vec<i16>)>> {
        ensure!(kind != UploadKind::Positive, "takes are not recordings");
        let dir = self.project_dir(id)?.join("raw").join(kind_dir(kind));
        let mut files: Vec<PathBuf> = match fs::read_dir(&dir) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(_) => return Ok(Vec::new()),
        };
        files.sort();
        let mut out: Vec<(String, String, Vec<i16>)> = Vec::new();
        for f in files {
            let name = f
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let mut parts = name.rsplitn(3, '_');
            let (_seq, rec, person) = (
                parts.next(),
                parts.next().unwrap_or(""),
                parts.next().unwrap_or(""),
            );
            let key = format!("{person}_{rec}");
            let pcm = read_pcm(&f)?;
            match out.last_mut() {
                Some((k, _, buf)) if *k == key => buf.extend(pcm),
                _ => out.push((key, person.to_string(), pcm)),
            }
        }
        Ok(out
            .into_iter()
            .map(|(_, person, pcm)| (person, pcm))
            .collect())
    }

    pub fn model_paths(&self, id: &str, version: u32) -> Result<(PathBuf, PathBuf)> {
        check_id(id)?;
        let base = self.root.join("models").join(format!("{id}-v{version}"));
        Ok((base.with_extension("onnx"), base.with_extension("json")))
    }

    pub fn save_model(&self, meta: &ModelMeta, onnx: &[u8]) -> Result<()> {
        let (onnx_path, meta_path) = self.model_paths(&meta.id, meta.version)?;
        write_atomic(&onnx_path, onnx)?;
        write_json(&meta_path, meta)
    }

    pub fn model_meta(&self, id: &str, version: u32) -> Result<ModelMeta> {
        read_json(&self.model_paths(id, version)?.1)
    }

    pub fn model_bytes(&self, id: &str, version: u32) -> Result<Vec<u8>> {
        Ok(fs::read(self.model_paths(id, version)?.0)?)
    }

    /// The newest model of every project.
    pub fn models(&self) -> Result<Vec<ModelMeta>> {
        let mut out = Vec::new();
        for p in self.list()? {
            if p.model_version > 0 {
                if let Ok(m) = self.model_meta(&p.id, p.model_version) {
                    out.push(m);
                }
            }
        }
        Ok(out)
    }
}

fn kind_dir(kind: UploadKind) -> &'static str {
    match kind {
        UploadKind::Positive => "pos",
        UploadKind::Speech => "speech",
        UploadKind::Background => "background",
        UploadKind::Near => "near",
    }
}

/// Project ids are `[a-z0-9_-]`, which [`Store::create`] guarantees.
fn check_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'),
        "bad wake word id"
    );
    Ok(())
}

/// People are named by the family ("Ana", "Dad"); keep letters and digits, so a name
/// is a safe folder name.
pub fn check_person(person: &str) -> Result<String> {
    let p: String = person
        .trim()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(24)
        .collect();
    let p = p.to_lowercase();
    Ok(if p.is_empty() { "someone".into() } else { p })
}

fn sorted_tree(dir: &Path) -> Result<Vec<(String, Vec<PathBuf>)>> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return Ok(out);
    };
    let mut people: Vec<_> = rd.flatten().collect();
    people.sort_by_key(|e| e.file_name());
    for p in people {
        let mut files: Vec<PathBuf> = fs::read_dir(p.path())?
            .flatten()
            .map(|e| e.path())
            .collect();
        files.sort();
        out.push((p.file_name().to_string_lossy().to_string(), files));
    }
    Ok(out)
}

fn dir_bytes(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .map(|e| {
            let m = e.metadata();
            match m {
                Ok(m) if m.is_dir() => dir_bytes(&e.path()),
                Ok(m) => m.len(),
                Err(_) => 0,
            }
        })
        .sum()
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("")
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let mut s = String::new();
    fs::File::open(path)?.read_to_string(&mut s)?;
    Ok(serde_json::from_str(&s)?)
}

pub fn write_pcm(path: &Path, pcm: &[i16]) -> Result<()> {
    let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    write_atomic(path, &bytes)
}

pub fn read_pcm(path: &Path) -> Result<Vec<i16>> {
    Ok(pcm_from_bytes(&fs::read(path)?))
}

pub fn pcm_from_bytes(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

/// Variable-length clips in one file: `[u32 len][len × i16]…`. How synthesized
/// clips are kept between stages.
pub struct ClipWriter {
    file: std::io::BufWriter<fs::File>,
    tmp: PathBuf,
    path: PathBuf,
}

impl ClipWriter {
    pub fn create(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("clips.tmp");
        Ok(Self {
            file: std::io::BufWriter::new(fs::File::create(&tmp)?),
            tmp,
            path: path.to_path_buf(),
        })
    }

    pub fn push(&mut self, clip: &[f32]) -> Result<()> {
        self.file.write_all(&(clip.len() as u32).to_le_bytes())?;
        for &s in clip {
            self.file
                .write_all(&(s.clamp(-32768.0, 32767.0) as i16).to_le_bytes())?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        fs::rename(&self.tmp, &self.path)?;
        Ok(())
    }
}

pub fn read_clips(path: &Path) -> Result<Vec<Vec<i16>>> {
    let bytes = fs::read(path)?;
    let mut out = Vec::new();
    let mut at = 0;
    while at + 4 <= bytes.len() {
        let n = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        ensure!(
            at + n * 2 <= bytes.len(),
            "truncated clips file {}",
            path.display()
        );
        out.push(pcm_from_bytes(&bytes[at..at + n * 2]));
        at += n * 2;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!(
            "ww-store-{name}-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        Store::open(&dir).unwrap()
    }

    #[test]
    fn a_project_collects_takes_per_person() {
        let s = store("takes");
        let p = s.create("Okay Brutus", "okay_brutus", 0xabc).unwrap();
        assert_eq!(p.id, "okay_brutus-000abc");
        s.put_audio(&p.id, UploadKind::Positive, "Ana", 0, 0, &[1; 16_000])
            .unwrap();
        s.put_audio(&p.id, UploadKind::Positive, "Ana", 1, 0, &[2; 16_000])
            .unwrap();
        // A retry overwrites.
        let p2 = s
            .put_audio(&p.id, UploadKind::Positive, "Ana", 1, 0, &[3; 16_000])
            .unwrap();
        s.put_audio(&p.id, UploadKind::Positive, "Dad", 0, 0, &[4; 8000])
            .unwrap();
        assert_eq!(p2.counts.takes["ana"], 2);
        let p3 = s.delete_take(&p.id, "Ana", 0).unwrap();
        assert_eq!(p3.counts.total_takes(), 2);
        let takes = s.takes(&p.id).unwrap();
        assert_eq!(takes[0], ("ana".into(), vec![3; 16_000]));
        assert_eq!(takes[1].0, "dad");
    }

    #[test]
    fn chunked_recordings_are_joined_in_order() {
        let s = store("rec");
        let p = s.create("Okay Brutus", "okay_brutus", 1).unwrap();
        s.put_audio(&p.id, UploadKind::Background, "ana", 0, 1, &[2; 10])
            .unwrap();
        s.put_audio(&p.id, UploadKind::Background, "ana", 0, 0, &[1; 10])
            .unwrap();
        s.put_audio(&p.id, UploadKind::Background, "ana", 1, 0, &[9; 5])
            .unwrap();
        let recs = s.recordings(&p.id, UploadKind::Background).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].1, [vec![1; 10], vec![2; 10]].concat());
        assert_eq!(recs[1].1, vec![9; 5]);
        assert!((s.load(&p.id).unwrap().counts.background_secs - 25.0 / 16_000.0).abs() < 1e-6);
    }

    #[test]
    fn client_names_cannot_escape_the_data_folder() {
        let s = store("escape");
        assert!(s.load("../../etc").is_err());
        assert!(s.project_dir("a/b").is_err());
        assert_eq!(check_person("../../root").unwrap(), "root");
        assert_eq!(check_person("  ").unwrap(), "someone");
        assert_eq!(check_person("Mary Jo").unwrap(), "mary-jo");
    }

    #[test]
    fn limits_are_enforced() {
        let s = store("limits");
        let p = s.create("Okay Brutus", "okay_brutus", 2).unwrap();
        assert!(s
            .put_audio(&p.id, UploadKind::Positive, "a", 60, 0, &[0; 10])
            .is_err());
        assert!(s
            .put_audio(&p.id, UploadKind::Positive, "a", 0, 0, &vec![0; 16_000 * 5])
            .is_err());
        for i in 0..MAX_PEOPLE {
            s.put_audio(
                &p.id,
                UploadKind::Positive,
                &format!("p{i}"),
                0,
                0,
                &[0; 10],
            )
            .unwrap();
        }
        assert!(s
            .put_audio(&p.id, UploadKind::Positive, "one-too-many", 0, 0, &[0; 10])
            .is_err());
    }

    #[test]
    fn models_and_the_active_choice_go_with_their_project() {
        let s = store("models");
        let p = s.create("Okay Brutus", "okay_brutus", 3).unwrap();
        let meta = ModelMeta {
            format: 1,
            id: p.id.clone(),
            phrase: p.phrase.clone(),
            slug: p.slug.clone(),
            version: 1,
            sha256: "x".into(),
            bytes: 3,
            input_shape: [1, 16, 96],
            mel_sha256: String::new(),
            emb_sha256: String::new(),
            threshold: 0.5,
            active_threshold: 0.65,
            smoothing_window: 2,
            metrics: super::super::eval::evaluate(&[0.9], &[], &[], 0.5),
            synth_variety: Variety::High,
            trained_with_extra_data: false,
            created_ms: 0,
        };
        s.save_model(&meta, b"abc").unwrap();
        assert_eq!(s.model_bytes(&p.id, 1).unwrap(), b"abc");
        s.save_studio(&StudioState {
            active: Some(ActiveModel {
                id: p.id.clone(),
                version: 1,
            }),
            extra_data_accepted: false,
        })
        .unwrap();
        s.delete(&p.id).unwrap();
        assert!(s.model_bytes(&p.id, 1).is_err());
        assert_eq!(s.studio().active, None);
    }

    #[test]
    fn clips_round_trip() {
        let path = std::env::temp_dir().join(format!("ww-clips-{}.clips", std::process::id()));
        let mut w = ClipWriter::create(&path).unwrap();
        w.push(&[1.0, -2.0]).unwrap();
        w.push(&[]).unwrap();
        w.push(&[40_000.0]).unwrap();
        w.finish().unwrap();
        assert_eq!(
            read_clips(&path).unwrap(),
            vec![vec![1, -2], vec![], vec![32767]]
        );
    }
}
