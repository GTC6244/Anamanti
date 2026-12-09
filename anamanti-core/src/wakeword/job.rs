//! One training run for a project, start to finish:
//!
//! 1. **Synthesize** the phrase, near-misses and everyday sentences with Piper.
//! 2. **Featurize** the household's takes and recordings plus the synthetic clips,
//!    with augmentation, into window files (and held-out validation sets).
//! 3. **Train** the classifier, checkpointing and keeping the best version.
//! 4. **Evaluate** it, pick its threshold, **export** it and check the export.
//!
//! Each stage leaves its output in the project's `work/` folder, written atomically,
//! so a run interrupted by a Core restart picks up at the stage it was in. A fresh
//! run (a retrain) clears `work/` first.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use futures_util::stream::{self, StreamExt};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

use super::augment::{self, NoiseBank};
use super::eval::{self, Metrics, NegativeScores};
use super::features::{self, FeatureExtractor, WINDOW_LEN};
use super::onnx_export;
use super::phrase;
use super::store::{self, ClipWriter, JobState, ModelMeta, Project, Store, UploadKind};
use super::synth::{Synth, Variety};
use super::train::{self, Mlp, TrainConfig, TrainSet, Trainer};
use super::windows::{MappedWindows, WindowSource, WindowWriter};

/// Knobs for a run. The defaults suit a household (a few people, ~30 takes each)
/// and finish in roughly ten minutes on an Apple-silicon Mac.
#[derive(Debug, Clone)]
pub struct JobConfig {
    pub max_threads: usize,
    pub target_fa_per_hour: f32,
    pub synth_positives: usize,
    pub near_miss_clips: usize,
    pub generic_sentences: usize,
    /// Augmented copies of each real take.
    pub real_copies: usize,
    /// Also cut the household's own takes into partial-phrase negatives (synthetic
    /// takes always are). A badly placed cut in a real take teaches the model to
    /// reject the household's own wake word, so this is off by default.
    pub partial_from_real: bool,
    pub train: TrainConfig,
    /// The optional downloaded negative features (rows file), if present.
    pub extra_negatives: Option<PathBuf>,
    /// The optional downloaded validation set (`.npy`), if present.
    pub validation_negatives: Option<PathBuf>,
}

impl Default for JobConfig {
    fn default() -> Self {
        Self {
            max_threads: 3,
            target_fa_per_hour: 0.5,
            synth_positives: 1500,
            near_miss_clips: 1200,
            generic_sentences: 1500,
            real_copies: 10,
            partial_from_real: false,
            train: TrainConfig::default(),
            extra_negatives: None,
            validation_negatives: None,
        }
    }
}

/// A progress report: the state, how far through the whole run (0..1), and what
/// is happening in words.
#[derive(Debug, Clone)]
pub struct Progress {
    pub state: JobState,
    pub fraction: f32,
    pub message: String,
}

/// Where progress goes (the studio saves it and pushes it to displays).
pub type Reporter = Arc<dyn Fn(Progress) + Send + Sync>;
type Report<'a> = &'a (dyn Fn(Progress) + Sync);

/// Where each stage's share of the progress bar starts.
const SYNTH_AT: f32 = 0.0;
const FEATURES_AT: f32 = 0.35;
const TRAIN_AT: f32 = 0.55;
const EVAL_AT: f32 = 0.95;

#[derive(Debug, Serialize, Deserialize)]
struct SynthDone {
    variety: Variety,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct FeaturesDone {
    real_takes: usize,
    real_val_takes: usize,
}

/// Run (or resume) a project's training. Returns the new model's metadata.
pub async fn run(
    store: &Store,
    id: &str,
    synth: &dyn Synth,
    cfg: &JobConfig,
    resume: bool,
    cancel: Arc<AtomicBool>,
    reporter: Reporter,
) -> Result<ModelMeta> {
    let project = store.load(id)?;
    let work = store.work_dir(id)?;
    if !resume && work.exists() {
        std::fs::remove_dir_all(&work)?;
    }
    std::fs::create_dir_all(&work)?;
    ensure!(
        project.counts.total_takes() >= 3,
        "Record at least a few takes of the wake word first."
    );

    // 1. Synthesize.
    let synth_done = work.join("synth.json");
    let variety = if let Ok(d) = store::read_json::<SynthDone>(&synth_done) {
        d.variety
    } else {
        synthesize(store, &project, synth, cfg, &cancel, &*reporter).await?;
        let d = SynthDone {
            variety: synth.variety(),
        };
        store::write_json(&synth_done, &d)?;
        d.variety
    };

    // 2–4 are CPU work: off the async runtime.
    let store_root = store.root().to_path_buf();
    let id = id.to_string();
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        let report: Report = &*reporter;
        let store = Store::open(&store_root)?;
        let project = store.load(&id)?;
        let work = store.work_dir(&id)?;
        let feats = work.join("features.json");
        let summary = if let Ok(s) = store::read_json::<FeaturesDone>(&feats) {
            s
        } else {
            let s = featurize(&store, &project, &cfg, &cancel, report)?;
            store::write_json(&feats, &s)?;
            s
        };
        let net = train_stage(&work, &cfg, &cancel, report)?;
        evaluate_and_export(&store, &project, &net, &cfg, variety, &summary, report)
    })
    .await
    .context("training task panicked")?
}

fn check(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    Ok(())
}

// ---------------------------------------------------------------- 1. synthesize

async fn synthesize(
    store: &Store,
    project: &Project,
    synth: &dyn Synth,
    cfg: &JobConfig,
    cancel: &AtomicBool,
    report: Report<'_>,
) -> Result<()> {
    let work = store.work_dir(&project.id)?;
    let mut rng = StdRng::seed_from_u64(project.seed);
    let mut speakers = synth.speakers().await.unwrap_or_default();
    speakers.shuffle(&mut rng);
    let pick = |i: usize| -> Option<String> {
        (!speakers.is_empty()).then(|| speakers[i % speakers.len()].clone())
    };

    let variants = phrase::spoken_variants(&project.phrase);
    let positives: Vec<(String, Option<String>)> = (0..cfg.synth_positives)
        .map(|i| (variants[i % variants.len()].clone(), pick(i)))
        .collect();
    let near = phrase::near_misses(&project.phrase);
    let near_jobs: Vec<(String, Option<String>)> = (0..cfg.near_miss_clips)
        .map(|i| (format!("{}.", near[i % near.len().max(1)]), pick(i * 7 + 3)))
        .collect();
    let sentences = phrase::everyday_sentences(&project.phrase, cfg.generic_sentences);
    let generic_jobs: Vec<(String, Option<String>)> = sentences
        .iter()
        .enumerate()
        .map(|(i, s)| (s.clone(), pick(i * 13 + 5)))
        .collect();

    let total = (positives.len() + near_jobs.len() + generic_jobs.len()) as f32;
    let mut done = 0usize;
    let mut say_all = |label: &'static str, jobs: Vec<(String, Option<String>)>, path: PathBuf| {
        let base = done;
        done += jobs.len();
        async move {
            if path.exists() {
                return Ok::<(), anyhow::Error>(());
            }
            let mut writer = ClipWriter::create(&path)?;
            let mut failures = 0usize;
            let n = jobs.len();
            let mut results = stream::iter(jobs.into_iter())
                .map(|(text, speaker)| async move { synth.say(&text, speaker.as_deref()).await })
                .buffered(2)
                .enumerate();
            while let Some((i, r)) = results.next().await {
                check(cancel)?;
                match r {
                    Ok(clip) => writer.push(&clip)?,
                    Err(e) => {
                        failures += 1;
                        log::warn!("wake-word synthesis failed: {e:#}");
                        ensure!(failures * 20 <= n.max(20), "Piper keeps failing: {e:#}");
                    }
                }
                if i % 25 == 0 {
                    report(Progress {
                        state: JobState::Synthesizing,
                        fraction: SYNTH_AT + (FEATURES_AT - SYNTH_AT) * (base + i) as f32 / total,
                        message: format!("Making practice voices: {label}"),
                    });
                }
            }
            writer.finish()
        }
    };
    say_all("the wake word", positives, work.join("synth_pos.clips")).await?;
    say_all("similar-sounding words", near_jobs, work.join("near.clips")).await?;
    // Everyday sentences don't depend on the phrase much; cache them by content.
    let cache = store.cache_dir().join(format!(
        "generic-{:016x}-{}.clips",
        hash_of(&generic_jobs),
        synth.variety() as u8
    ));
    say_all("everyday speech", generic_jobs, cache.clone()).await?;
    // Point the project at the cached clips.
    std::fs::write(
        work.join("generic.path"),
        cache.to_string_lossy().as_bytes(),
    )?;
    Ok(())
}

fn hash_of<T: Hash>(v: &T) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

// ---------------------------------------------------------------- 2. featurize

/// Where in a clip the speech is: `(start, end)` samples, with a little margin.
/// An energy gate against the clip's own quiet parts.
pub fn voiced_span(pcm: &[f32]) -> Option<(usize, usize)> {
    const FRAME: usize = 160; // 10 ms
    let levels: Vec<f32> = pcm
        .chunks(FRAME)
        .map(|c| {
            let r = augment::rms(c) / 32768.0;
            if r > 1e-5 {
                20.0 * r.log10()
            } else {
                -100.0
            }
        })
        .collect();
    if levels.is_empty() {
        return None;
    }
    let mut sorted = levels.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let floor = sorted[sorted.len() / 5];
    let peak = sorted[sorted.len() - 1];
    // Speech must stand clear of the floor and not be near-silence itself.
    let gate = (floor + 12.0).max(peak - 30.0).max(-55.0);
    let first = levels.iter().position(|&l| l > gate)?;
    let last = levels.iter().rposition(|&l| l > gate)?;
    if (last - first + 1) * FRAME < 3200 {
        return None; // under 200 ms: a bump, not a phrase
    }
    let margin = 5 * FRAME;
    Some((
        (first * FRAME).saturating_sub(margin),
        ((last + 1) * FRAME + margin).min(pcm.len()),
    ))
}

fn trim(pcm: &[f32]) -> Option<Vec<f32>> {
    voiced_span(pcm).map(|(a, b)| pcm[a..b].to_vec())
}

/// Where to cut a trimmed take into "first part" and "rest": the quietest 30 ms in
/// its middle 25–75%, which for a two-word phrase is usually the gap between the
/// words. Both parts become negatives, so the model learns that only the whole
/// phrase counts ("Okay…" alone or "…Brutus" alone must not wake it).
pub fn split_point(clip: &[f32]) -> Option<usize> {
    const WIN: usize = 480;
    let (lo, hi) = (clip.len() / 4, clip.len() * 3 / 4);
    if hi <= lo + WIN {
        return None;
    }
    (lo..hi - WIN)
        .step_by(80)
        .min_by(|&a, &b| {
            augment::rms(&clip[a..a + WIN])
                .partial_cmp(&augment::rms(&clip[b..b + WIN]))
                .unwrap()
        })
        .map(|at| at + WIN / 2)
}

/// Seeded per item and purpose, so results don't depend on thread scheduling.
fn item_rng(seed: u64, purpose: &str, i: usize) -> StdRng {
    StdRng::seed_from_u64(seed ^ hash_of(&(purpose, i)))
}

/// Run `f` over `items` on up to `threads` workers (each with its own feature
/// extractor), returning results in order.
fn par_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    cancel: &AtomicBool,
    f: impl Fn(&FeatureExtractor, usize, &T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let threads = threads.clamp(1, 8).min(items.len().max(1));
    let per = items.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(per.max(1))
            .enumerate()
            .map(|(k, chunk)| {
                let f = &f;
                scope.spawn(move || -> Result<Vec<R>> {
                    let fx = FeatureExtractor::new()?;
                    let mut out = Vec::with_capacity(chunk.len());
                    for (j, item) in chunk.iter().enumerate() {
                        check(cancel)?;
                        out.push(f(&fx, k * per + j, item)?);
                    }
                    Ok(out)
                })
            })
            .collect();
        let mut all = Vec::with_capacity(items.len());
        for h in handles {
            all.extend(
                h.join()
                    .map_err(|_| anyhow::anyhow!("feature worker panicked"))??,
            );
        }
        Ok(all)
    })
}

/// Windows for one positive placed so it ends `tail` samples before the end.
fn positive_window(
    fx: &FeatureExtractor,
    clip: &[f32],
    tail: usize,
    rng: &mut StdRng,
) -> Result<Option<[f32; WINDOW_LEN]>> {
    let x = augment::place_at_end(clip, features::min_clip_samples(), tail, rng, 20.0);
    Ok(features::last_window(&fx.embeddings(&x)?))
}

/// The windows the device scores around a held-out take, from just before it ends
/// to half a second after: the take counts as heard if any of them fires.
fn validation_windows(
    fx: &FeatureExtractor,
    clip: &[f32],
    rng: &mut StdRng,
) -> Result<Vec<[f32; WINDOW_LEN]>> {
    let x = augment::place_at_end(
        clip,
        features::min_clip_samples() + 8 * features::CHUNK_SAMPLES,
        8000,
        rng,
        20.0,
    );
    let w = features::windows(&fx.embeddings(&x)?, 1);
    Ok(w[w.len().saturating_sub(10)..].to_vec())
}

/// Copies of a held-out take judged as separate takes: the take itself plus three
/// harder versions (room echo, low-SNR household noise, far-field dulling, a
/// different pace). Takes held out from the same recording session sound almost
/// exactly like the training takes, so on their own they make every threshold look
/// perfect; these stand in for the same person another day, across the room.
fn hard_validation(
    fx: &FeatureExtractor,
    clip: &[f32],
    bank: &NoiseBank,
    rng: &mut StdRng,
) -> Result<Vec<Vec<[f32; WINDOW_LEN]>>> {
    let mut out = vec![validation_windows(fx, clip, rng)?];
    for _ in 0..3 {
        let mut x = augment::change_speed(clip, 1.0 + rng.gen_range(-0.12..0.12));
        x = augment::reverb(&x, rng.gen_range(0.3..0.7), rng);
        augment::low_pass(&mut x, rng.gen_range(3500.0..5500.0));
        if !bank.recordings.is_empty() {
            let noise = bank.recordings[rng.gen_range(0..bank.recordings.len())];
            augment::mix_noise(&mut x, noise, rng.gen_range(0.0..8.0), rng);
        }
        augment::gain_db(&mut x, rng.gen_range(-10.0..0.0));
        out.push(validation_windows(fx, &x, rng)?);
    }
    Ok(out)
}

fn write_windows(
    path: &Path,
    groups: impl IntoIterator<Item = Vec<[f32; WINDOW_LEN]>>,
) -> Result<Vec<usize>> {
    let mut w = WindowWriter::create(path)?;
    let mut counts = Vec::new();
    for g in groups {
        counts.push(g.len());
        for win in g {
            w.push(&win)?;
        }
    }
    w.finish()?;
    Ok(counts)
}

fn featurize(
    store: &Store,
    project: &Project,
    cfg: &JobConfig,
    cancel: &AtomicBool,
    report: Report,
) -> Result<FeaturesDone> {
    let work = store.work_dir(&project.id)?;
    let feat = work.join("feat");
    std::fs::create_dir_all(&feat)?;
    let seed = project.seed;
    let threads = cfg.max_threads;
    let step = |frac: f32, msg: &str| {
        report(Progress {
            state: JobState::Featurizing,
            fraction: FEATURES_AT + (TRAIN_AT - FEATURES_AT) * frac,
            message: msg.into(),
        });
    };

    // Household audio: background is also the noise mixed under every clip.
    let background: Vec<Vec<f32>> = store
        .recordings(&project.id, UploadKind::Background)?
        .into_iter()
        .map(|(_, p)| augment::to_f32(&p))
        .collect();
    let speech: Vec<Vec<f32>> = store
        .recordings(&project.id, UploadKind::Speech)?
        .into_iter()
        .map(|(_, p)| augment::to_f32(&p))
        .collect();
    let near_real: Vec<Vec<f32>> = store
        .recordings(&project.id, UploadKind::Near)?
        .into_iter()
        .map(|(_, p)| augment::to_f32(&p))
        .collect();
    let bank = NoiseBank {
        recordings: background.iter().map(Vec::as_slice).collect(),
    };

    // Real takes: every fifth take of each person is held out.
    step(0.0, "Listening to your recordings");
    let takes = store.takes(&project.id)?;
    let mut per_person_index = std::collections::BTreeMap::<String, usize>::new();
    let mut train_takes = Vec::new();
    let mut val_takes = Vec::new();
    for (person, pcm) in &takes {
        let i = per_person_index.entry(person.clone()).or_default();
        let n_person = takes.iter().filter(|(p, _)| p == person).count();
        let Some(clip) = trim(&augment::to_f32(pcm)) else {
            *i += 1;
            continue;
        };
        if n_person >= 5 && *i % 5 == 4 {
            val_takes.push(clip);
        } else {
            train_takes.push(clip);
        }
        *i += 1;
    }
    ensure!(
        train_takes.len() >= 3,
        "Too few of the recordings had clear speech in them. Try recording again, a little closer."
    );
    let real_copies = cfg.real_copies;
    let pos_real = par_map(&train_takes, threads, cancel, |fx, i, clip| {
        let mut rng = item_rng(seed, "real", i);
        let mut out = Vec::new();
        for c in 0..real_copies {
            let a = if c == 0 {
                clip.clone()
            } else {
                augment::augment(clip, &bank, true, &mut rng)
            };
            let tail = rng.gen_range(0..3200);
            out.extend(positive_window(fx, &a, tail, &mut rng)?);
        }
        Ok(out)
    })?;
    write_windows(&feat.join("pos_real.f16"), pos_real)?;
    let val_real = par_map(&val_takes, threads, cancel, |fx, i, clip| {
        hard_validation(fx, clip, &bank, &mut item_rng(seed, "val_real", i))
    })?;
    let val_real_counts =
        write_windows(&feat.join("val_real.f16"), val_real.into_iter().flatten())?;
    store::write_json(&feat.join("val_real.json"), &val_real_counts)?;

    // Synthetic positives: every tenth held out.
    step(0.2, "Learning from practice voices");
    let synth_clips: Vec<Vec<f32>> = store::read_clips(&work.join("synth_pos.clips"))?
        .iter()
        .filter_map(|c| trim(&augment::to_f32(c)))
        .collect();
    let (val_synth, train_synth): (Vec<_>, Vec<_>) = synth_clips
        .iter()
        .enumerate()
        .partition(|(i, _)| i % 10 == 0);
    let train_synth: Vec<&Vec<f32>> = train_synth.into_iter().map(|(_, c)| c).collect();
    let val_synth: Vec<&Vec<f32>> = val_synth.into_iter().map(|(_, c)| c).collect();
    let pos_synth = par_map(&train_synth, threads, cancel, |fx, i, clip| {
        let mut rng = item_rng(seed, "synth", i);
        let mut out = Vec::new();
        for _ in 0..2 {
            let a = augment::augment(clip, &bank, false, &mut rng);
            let tail = rng.gen_range(0..3200);
            out.extend(positive_window(fx, &a, tail, &mut rng)?);
        }
        Ok(out)
    })?;
    write_windows(&feat.join("pos_synth.f16"), pos_synth)?;
    let val_synth_w = par_map(&val_synth, threads, cancel, |fx, i, clip| {
        hard_validation(fx, clip, &bank, &mut item_rng(seed, "val_synth", i))
    })?;
    let val_synth_counts = write_windows(
        &feat.join("val_synth.f16"),
        val_synth_w.into_iter().flatten(),
    )?;
    store::write_json(&feat.join("val_synth.json"), &val_synth_counts)?;

    // Partial takes: each real and synthetic take cut at its word gap; each half
    // placed where the device would score it, as a hard negative.
    step(0.4, "Learning that only the whole phrase counts");
    let real_partials: &[Vec<f32>] = if cfg.partial_from_real {
        &train_takes
    } else {
        &[]
    };
    let partial_sources: Vec<&Vec<f32>> = real_partials
        .iter()
        .chain(train_synth.iter().copied())
        .collect();
    let neg_partial = par_map(&partial_sources, threads, cancel, |fx, i, clip| {
        let mut rng = item_rng(seed, "partial", i);
        let mut out = Vec::new();
        let Some(cut) = split_point(clip) else {
            return Ok(out);
        };
        for part in [&clip[..cut], &clip[cut..]] {
            let a = augment::augment(part, &bank, true, &mut rng);
            let tail = rng.gen_range(0..4800);
            let x = augment::place_at_end(&a, features::min_clip_samples(), tail, &mut rng, 20.0);
            out.extend(
                features::windows(&fx.embeddings(&x)?, 1)
                    .into_iter()
                    .rev()
                    .take(4),
            );
        }
        Ok(out)
    })?;
    write_windows(&feat.join("neg_partial.f16"), neg_partial)?;

    // Near-misses: the hard negatives.
    step(0.45, "Learning what not to wake on");
    let near: Vec<Vec<f32>> = store::read_clips(&work.join("near.clips"))?
        .iter()
        .map(|c| augment::to_f32(c))
        .collect();
    let neg_near = par_map(&near, threads, cancel, |fx, i, clip| {
        let mut rng = item_rng(seed, "near", i);
        let mut out = Vec::new();
        for _ in 0..2 {
            let a = augment::augment(clip, &bank, false, &mut rng);
            let x = augment::place_at_end(&a, features::min_clip_samples(), 6400, &mut rng, 20.0);
            out.extend(features::windows(&fx.embeddings(&x)?, 2));
        }
        Ok(out)
    })?;
    write_windows(&feat.join("neg_near.f16"), neg_near)?;

    // Everyday speech: every tenth sentence held out as one continuous stream.
    step(0.65, "Learning everyday speech");
    let generic_path = PathBuf::from(std::fs::read_to_string(work.join("generic.path"))?);
    let generic: Vec<Vec<f32>> = store::read_clips(&generic_path)?
        .iter()
        .map(|c| augment::to_f32(c))
        .collect();
    let train_generic: Vec<&Vec<f32>> = generic
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 10 != 0)
        .map(|(_, c)| c)
        .collect();
    let neg_generic = par_map(&train_generic, threads, cancel, |fx, i, clip| {
        let mut rng = item_rng(seed, "generic", i);
        let a = augment::augment(clip, &bank, false, &mut rng);
        let x = augment::place_at_end(&a, features::min_clip_samples(), 3200, &mut rng, 20.0);
        Ok(features::windows(&fx.embeddings(&x)?, 2))
    })?;
    write_windows(&feat.join("neg_generic.f16"), neg_generic)?;
    let held_out: Vec<f32> = generic
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 10 == 0)
        .flat_map(|(_, c)| c.iter().copied())
        .collect();
    let val_generic = par_map(&[held_out], 1, cancel, |fx, _, x| {
        Ok(features::windows(&fx.embeddings(x)?, 1))
    })?;
    write_windows(&feat.join("val_generic.f16"), val_generic)?;

    // The household's own room and voices: the first three quarters train, the
    // rest measure false accepts. Speech is the family talking normally (and
    // saying the read-aloud near-misses), the most valuable negative there is, so
    // it gets several augmented passes.
    step(0.85, "Learning your room");
    let bank_ref = &bank;
    let house_windows = |recs: &[Vec<f32>], name: &'static str, copies: usize| {
        par_map(recs, threads, cancel, move |fx, i, rec| {
            let bank = bank_ref;
            let mut rng = item_rng(seed, name, i);
            let cut = rec.len() * 3 / 4;
            let mut out = features::windows(&fx.embeddings(&rec[..cut])?, 1);
            for _ in 0..copies {
                let noisy = augment::augment(&rec[..cut], bank, true, &mut rng);
                out.extend(features::windows(&fx.embeddings(&noisy)?, 2));
            }
            Ok(out)
        })
    };
    write_windows(
        &feat.join("neg_background.f16"),
        house_windows(&background, "background", 1)?,
    )?;
    write_windows(
        &feat.join("neg_speech.f16"),
        house_windows(&speech, "speech", 4)?,
    )?;
    write_windows(
        &feat.join("neg_near_real.f16"),
        house_windows(&near_real, "near_real", 6)?,
    )?;
    let house: Vec<&Vec<f32>> = background.iter().chain(&speech).chain(&near_real).collect();
    let val_house = par_map(&house, threads, cancel, |fx, _, rec| {
        Ok(features::windows(
            &fx.embeddings(&rec[rec.len() * 3 / 4..])?,
            1,
        ))
    })?;
    write_windows(&feat.join("val_house.f16"), val_house)?;

    Ok(FeaturesDone {
        real_takes: train_takes.len(),
        real_val_takes: val_takes.len(),
    })
}

// ---------------------------------------------------------------- 3. train

/// Validation sets, loaded once per evaluation.
struct ValSets {
    real: (MappedWindows, Vec<usize>),
    synth: (MappedWindows, Vec<usize>),
    house: MappedWindows,
    generic: MappedWindows,
    extra: Option<MappedWindows>,
}

impl ValSets {
    fn open(feat: &Path, cfg: &JobConfig) -> Result<Self> {
        let counts = |name: &str| -> Result<Vec<usize>> { store::read_json(&feat.join(name)) };
        Ok(Self {
            real: (
                MappedWindows::open(&feat.join("val_real.f16"))?,
                counts("val_real.json")?,
            ),
            synth: (
                MappedWindows::open(&feat.join("val_synth.f16"))?,
                counts("val_synth.json")?,
            ),
            house: MappedWindows::open(&feat.join("val_house.f16"))?,
            generic: MappedWindows::open(&feat.join("val_generic.f16"))?,
            extra: cfg
                .validation_negatives
                .as_ref()
                .and_then(|p| MappedWindows::open_npy(p).ok()),
        })
    }

    fn evaluate(&self, net: &Mlp, target: f32) -> Metrics {
        let per_clip = |(src, counts): &(MappedWindows, Vec<usize>)| -> Vec<f32> {
            let scores = train::score_all(net, src);
            let mut at = 0;
            counts
                .iter()
                .map(|&n| {
                    let best = scores[at..at + n].iter().copied().fold(0.0, f32::max);
                    at += n;
                    best
                })
                .collect()
        };
        let house = train::score_all(net, &self.house);
        let generic = train::score_all(net, &self.generic);
        let extra = self.extra.as_ref().map(|e| train::score_all(net, e));
        let mut negs = vec![
            NegativeScores {
                name: "your room",
                scores: &house,
                stride: 1,
            },
            NegativeScores {
                name: "everyday speech",
                scores: &generic,
                stride: 1,
            },
        ];
        if let Some(e) = &extra {
            negs.push(NegativeScores {
                name: "downloaded set",
                scores: e,
                stride: 1,
            });
        }
        negs.retain(|n| !n.scores.is_empty());
        eval::evaluate(&per_clip(&self.real), &per_clip(&self.synth), &negs, target)
    }
}

/// Higher is better: recall at the picked threshold, then fewer false accepts.
fn rank(m: &Metrics) -> (f32, f32) {
    let frr = if m.n_real_val > 0 {
        m.frr_real
    } else {
        m.frr_synth
    };
    let worst_fa = m.fa_per_hour.iter().map(|(_, r)| *r).fold(0.0, f32::max);
    (1.0 - frr, -worst_fa)
}

fn train_stage(work: &Path, cfg: &JobConfig, cancel: &AtomicBool, report: Report) -> Result<Mlp> {
    let best_path = work.join("best.bin");
    if work.join("train.done").exists() {
        return Mlp::from_bytes(&std::fs::read(&best_path)?);
    }
    let feat = work.join("feat");
    let open = |n: &str| MappedWindows::open(&feat.join(n));
    let (pos_real, pos_synth) = (open("pos_real.f16")?, open("pos_synth.f16")?);
    let (neg_near, neg_generic, neg_partial) = (
        open("neg_near.f16")?,
        open("neg_generic.f16")?,
        open("neg_partial.f16")?,
    );
    let (neg_background, neg_speech) = (open("neg_background.f16")?, open("neg_speech.f16")?);
    let neg_near_real = open("neg_near_real.f16")?;
    let extra = cfg
        .extra_negatives
        .as_ref()
        .and_then(|p| MappedWindows::open(p).ok());
    let mut set = TrainSet {
        positives: vec![(&pos_real, 0.4), (&pos_synth, 0.6)],
        negatives: vec![
            (&neg_partial, 0.2),
            (&neg_near, 0.15),
            (&neg_near_real, 0.25),
            (&neg_speech, 0.2),
            (&neg_generic, 0.1),
            (&neg_background, 0.1),
        ],
    };
    if let Some(e) = &extra {
        set.negatives.push((e, 0.4));
    }
    set.positives.retain(|(s, _)| s.rows() > 0);
    set.negatives.retain(|(s, _)| s.rows() > 0);
    let val = ValSets::open(&feat, cfg)?;

    let ckpt = work.join("ckpt.bin");
    let mut trainer = match std::fs::read(&ckpt) {
        Ok(b) => Trainer::resume(cfg.train.clone(), &b)
            .unwrap_or_else(|_| Trainer::new(cfg.train.clone())),
        Err(_) => Trainer::new(cfg.train.clone()),
    };
    let mut best: Option<((f32, f32), Mlp)> = std::fs::read(&best_path)
        .ok()
        .and_then(|b| Mlp::from_bytes(&b).ok())
        .map(|m| (rank(&val.evaluate(&m, cfg.target_fa_per_hour)), m));
    let steps = cfg.train.steps;
    let mut failure: Option<anyhow::Error> = None;
    let result = trainer.run(&set, cancel, |t, _| {
        if failure.is_some() {
            return;
        }
        let s = t.step;
        if s % 100 == 0 {
            report(Progress {
                state: JobState::Training,
                fraction: TRAIN_AT + (EVAL_AT - TRAIN_AT) * s as f32 / steps as f32,
                message: "Training your wake word".into(),
            });
        }
        if s % 1000 == 0 || s == steps {
            // Only judge once training has settled a little.
            if s >= steps / 4 {
                let r = rank(&val.evaluate(&t.net, cfg.target_fa_per_hour));
                if best.as_ref().is_none_or(|(b, _)| r > *b) {
                    if let Err(e) = store::write_atomic(&best_path, &t.net.to_bytes()) {
                        failure = Some(e);
                        return;
                    }
                    best = Some((r, t.net.clone()));
                }
            }
        }
        if s % 500 == 0 {
            if let Err(e) = store::write_atomic(&ckpt, &t.checkpoint()) {
                failure = Some(e);
            }
        }
    });
    if let Some(e) = failure {
        return Err(e);
    }
    result?;
    let net = match best {
        Some((_, m)) => m,
        None => {
            store::write_atomic(&best_path, &trainer.net.to_bytes())?;
            trainer.net
        }
    };
    std::fs::write(work.join("train.done"), b"")?;
    Ok(net)
}

// ---------------------------------------------------------------- 4. evaluate + export

fn evaluate_and_export(
    store: &Store,
    project: &Project,
    net: &Mlp,
    cfg: &JobConfig,
    variety: Variety,
    _summary: &FeaturesDone,
    report: Report,
) -> Result<ModelMeta> {
    report(Progress {
        state: JobState::Evaluating,
        fraction: EVAL_AT,
        message: "Checking how well it works".into(),
    });
    let work = store.work_dir(&project.id)?;
    let feat = work.join("feat");
    let val = ValSets::open(&feat, cfg)?;
    let metrics = val.evaluate(net, cfg.target_fa_per_hour);

    report(Progress {
        state: JobState::Exporting,
        fraction: 0.98,
        message: "Getting it ready for your displays".into(),
    });
    let onnx = onnx_export::export(net, &project.phrase);
    // Check the exported file against the network on real windows.
    let mut sample: Vec<Vec<f32>> = Vec::new();
    for src in [&val.real.0, &val.synth.0, &val.house] {
        let mut row = vec![0f32; WINDOW_LEN];
        for i in (0..src.rows()).step_by((src.rows() / 20).max(1)).take(20) {
            src.read(i, &mut row);
            sample.push(row.clone());
        }
    }
    let worst = onnx_export::self_test(&onnx, net, &sample)?;
    ensure!(
        worst < 1e-3,
        "the exported model scores differently ({worst})"
    );

    use sha2::{Digest, Sha256};
    let hex = |b: &[u8]| -> String {
        Sha256::digest(b)
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect()
    };
    let version = project.model_version + 1;
    let meta = ModelMeta {
        format: 1,
        id: project.id.clone(),
        phrase: project.phrase.clone(),
        slug: project.slug.clone(),
        version,
        sha256: hex(&onnx),
        bytes: onnx.len(),
        input_shape: [1, features::WINDOW_EMBEDDINGS, features::EMBED_DIM],
        mel_sha256: hex(features::MELSPEC_ONNX),
        emb_sha256: hex(features::EMBEDDING_ONNX),
        threshold: metrics.threshold,
        active_threshold: metrics.active_threshold,
        smoothing_window: 2,
        metrics: metrics.clone(),
        synth_variety: variety,
        trained_with_extra_data: cfg.extra_negatives.is_some(),
        created_ms: crate::clock::now_millis() as u64,
    };
    store.save_model(&meta, &onnx)?;
    // The intermediate features are large and only useful to this run.
    let _ = std::fs::remove_dir_all(&feat);
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wakeword::synth::FakeSynth;

    fn tone(freq: f32, secs: f32, amp: f32) -> Vec<i16> {
        (0..(16_000.0 * secs) as usize)
            .map(|i| ((2.0 * std::f32::consts::PI * freq * i as f32 / 16_000.0).sin() * amp) as i16)
            .collect()
    }

    fn noise(secs: f32, amp: f32, seed: u64) -> Vec<i16> {
        let mut rng = StdRng::seed_from_u64(seed);
        (0..(16_000.0 * secs) as usize)
            .map(|_| rng.gen_range(-amp..amp) as i16)
            .collect()
    }

    #[test]
    fn finds_the_speech_in_a_take() {
        let mut take = augment::to_f32(&noise(0.5, 50.0, 1));
        take.extend(augment::to_f32(&tone(300.0, 0.8, 8000.0)));
        take.extend(augment::to_f32(&noise(0.7, 50.0, 2)));
        let (a, b) = voiced_span(&take).unwrap();
        assert!((7200..=8000).contains(&a), "start {a}");
        assert!((20_800..=21_700).contains(&b), "end {b}");
        assert!(voiced_span(&augment::to_f32(&noise(2.0, 50.0, 3))).is_none());
    }

    /// The whole pipeline on fake audio: tones as the "wake word" and noise as the
    /// room. Small numbers so it runs in seconds; it proves the stages connect,
    /// resume, and produce a model that loads and separates.
    #[tokio::test(flavor = "multi_thread")]
    async fn trains_a_model_end_to_end() {
        let dir = std::env::temp_dir().join(format!(
            "ww-job-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let store = Store::open(&dir).unwrap();
        let p = store.create("Okay Brutus", "okay_brutus", 42).unwrap();
        for person in ["ana", "dad"] {
            for i in 0..6 {
                let mut take = noise(0.4, 40.0, i as u64);
                take.extend(tone(440.0 + i as f32 * 5.0, 0.7, 9000.0));
                take.extend(noise(0.4, 40.0, 100 + i as u64));
                store
                    .put_audio(&p.id, UploadKind::Positive, person, i, 0, &take)
                    .unwrap();
            }
        }
        store
            .put_audio(
                &p.id,
                UploadKind::Background,
                "ana",
                0,
                0,
                &noise(8.0, 300.0, 7),
            )
            .unwrap();
        store
            .put_audio(
                &p.id,
                UploadKind::Speech,
                "ana",
                0,
                0,
                &tone(150.0, 6.0, 4000.0),
            )
            .unwrap();

        let synth = FakeSynth {
            speakers: vec!["a".into(), "bb".into(), "ccc".into()],
        };
        let cfg = JobConfig {
            max_threads: 2,
            synth_positives: 30,
            near_miss_clips: 20,
            generic_sentences: 30,
            real_copies: 3,
            train: TrainConfig {
                steps: 300,
                batch_pos: 32,
                batch_neg: 64,
                ..TrainConfig::default()
            },
            ..JobConfig::default()
        };
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let reporter: Reporter = Arc::new(move |p: Progress| log.lock().unwrap().push(p.state));
        let meta = run(
            &store,
            &p.id,
            &synth,
            &cfg,
            false,
            Arc::new(AtomicBool::new(false)),
            reporter,
        )
        .await
        .unwrap();
        assert_eq!(meta.version, 1);
        assert!(meta.threshold >= 0.2 && meta.threshold <= 0.9);
        let states = seen.lock().unwrap().clone();
        for s in [
            JobState::Synthesizing,
            JobState::Featurizing,
            JobState::Training,
            JobState::Exporting,
        ] {
            assert!(states.contains(&s), "never reported {s:?}");
        }
        let onnx = store.model_bytes(&p.id, 1).unwrap();
        assert_eq!(onnx.len(), meta.bytes);
        // Cached everyday speech is reused by the next project.
        assert!(std::fs::read_dir(store.cache_dir()).unwrap().count() >= 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_run_stops() {
        let dir = std::env::temp_dir().join(format!(
            "ww-job-cancel-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let store = Store::open(&dir).unwrap();
        let p = store.create("Okay Brutus", "okay_brutus", 1).unwrap();
        for i in 0..4 {
            store
                .put_audio(
                    &p.id,
                    UploadKind::Positive,
                    "ana",
                    i,
                    0,
                    &tone(440.0, 1.0, 9000.0),
                )
                .unwrap();
        }
        let synth = FakeSynth { speakers: vec![] };
        let err = run(
            &store,
            &p.id,
            &synth,
            &JobConfig::default(),
            false,
            Arc::new(AtomicBool::new(true)),
            Arc::new(|_| {}),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
    }
}
