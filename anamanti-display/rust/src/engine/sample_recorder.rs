//! Wake-word training-sample recorder.
//!
//! Records the mic to a 16 kHz mono 16-bit WAV so a household can capture takes of
//! a custom wake word ("Okay Brutus"), background noise, and other speech for
//! training (`plans/WakeWordTrainingPlan.md`). It is a tap on the existing capture
//! path, not a second one: the engine loop hands it the same resampled block the
//! wake-word detector scores, after the capture gain.
//!
//! One long recording per session; the takes are split apart on the Mac at the
//! silences between them (`tools/wakeword/split_takes.py`).
//!
//! Like the wake trace, the engine loop only ever `try_send`s a block to a dedicated
//! writer thread, so a slow disk drops audio (counted in the summary) rather than
//! stalling wake-word scoring. Nothing is held in memory beyond a few seconds of
//! queued blocks; a recording stops itself at [`MAX_SECONDS`].

use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Mutex;
use std::thread::JoinHandle;

use anyhow::{bail, ensure, Context, Result};

use crate::audio::TARGET_SAMPLE_RATE;

/// A recording stops taking audio after this long (~29 MB), so a forgotten session
/// can't fill the disk.
pub const MAX_SECONDS: u64 = 15 * 60;

/// Blocks queued for the writer before new ones are dropped (~10 s of audio).
const CHANNEL_DEPTH: usize = 128;

const WAV_HEADER_BYTES: u64 = 44;

/// What a finished recording holds.
pub struct RecordingSummary {
    pub path: String,
    pub seconds: f32,
    /// Samples lost because the writer fell behind; non-zero means gaps in the file.
    pub dropped_samples: u64,
}

struct Active {
    tx: SyncSender<Vec<i16>>,
    join: JoinHandle<io::Result<u64>>,
    path: PathBuf,
}

static RECORDING: AtomicBool = AtomicBool::new(false);
static QUEUED: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

/// True while a recording is taking audio.
pub fn is_recording() -> bool {
    RECORDING.load(Ordering::Relaxed)
}

/// Start recording to `<dir>/<file_stem>.wav`. Fails if one is already running or
/// the file can't be created. Returns the file's path.
pub fn start(dir: &str, file_stem: &str) -> Result<String> {
    let mut slot = ACTIVE.lock().unwrap();
    if slot.is_some() {
        bail!("a recording is already running");
    }
    let stem = sanitize_stem(file_stem);
    if stem.is_empty() {
        bail!("empty recording name");
    }
    let dir = PathBuf::from(dir);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{stem}.wav"));
    let mut wav = WavFile::create(&path)?;

    let (tx, rx) = mpsc::sync_channel::<Vec<i16>>(CHANNEL_DEPTH);
    let join = std::thread::Builder::new()
        .name("sample-recorder".to_string())
        .spawn(move || {
            for block in rx {
                wav.write(&block)?;
            }
            wav.finish()
        })?;

    QUEUED.store(0, Ordering::Relaxed);
    DROPPED.store(0, Ordering::Relaxed);
    *slot = Some(Active {
        tx,
        join,
        path: path.clone(),
    });
    RECORDING.store(true, Ordering::Relaxed);
    super::wake_trace::note("sample_recording_start");
    Ok(path.display().to_string())
}

/// Hand one resampled 16 kHz block to the recorder. A single relaxed load when no
/// recording is running; never blocks.
pub fn push(samples: &[f32]) {
    if !is_recording() {
        return;
    }
    let max_samples = MAX_SECONDS * u64::from(TARGET_SAMPLE_RATE);
    if QUEUED.load(Ordering::Relaxed) >= max_samples {
        RECORDING.store(false, Ordering::Relaxed);
        return;
    }
    let Ok(slot) = ACTIVE.try_lock() else {
        DROPPED.fetch_add(samples.len() as u64, Ordering::Relaxed);
        return;
    };
    let Some(active) = slot.as_ref() else {
        return;
    };
    let block: Vec<i16> = samples
        .iter()
        .map(|&s| s.clamp(i16::MIN as f32, i16::MAX as f32) as i16)
        .collect();
    let n = block.len() as u64;
    match active.tx.try_send(block) {
        Ok(()) => {
            QUEUED.fetch_add(n, Ordering::Relaxed);
        }
        Err(_) => {
            DROPPED.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// Stop the running recording, finish the WAV header, and report what was written.
pub fn stop() -> Result<RecordingSummary> {
    RECORDING.store(false, Ordering::Relaxed);
    let Some(active) = ACTIVE.lock().unwrap().take() else {
        bail!("no recording is running");
    };
    drop(active.tx);
    let samples = active
        .join
        .join()
        .map_err(|_| anyhow::anyhow!("recorder thread panicked"))?
        .with_context(|| format!("writing {}", active.path.display()))?;
    let dropped_samples = DROPPED.swap(0, Ordering::Relaxed);
    let seconds = samples as f32 / TARGET_SAMPLE_RATE as f32;
    super::wake_trace::note(format!(
        "sample_recording_stop secs={seconds:.1} dropped={dropped_samples}"
    ));
    Ok(RecordingSummary {
        path: active.path.display().to_string(),
        seconds,
        dropped_samples,
    })
}

/// How a recorded take sounds, checked right after recording so the screen can ask
/// for a redo before anything is uploaded.
#[derive(Debug, Clone, PartialEq)]
pub struct TakeQuality {
    pub ok: bool,
    /// `""` when fine, else one of `no_speech`, `too_quiet`, `too_early`, `cut_off`,
    /// `clipped`, `too_long`.
    pub reason: String,
    pub voiced_ms: u32,
    pub peak_dbfs: f32,
}

/// Check one take: is there speech in it, loud enough, not clipped, and not touching
/// either end of the recording window (started before the prompt, or cut off)?
pub fn analyze(pcm: &[i16]) -> TakeQuality {
    const FRAME: usize = 160; // 10 ms
    let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    let peak_dbfs = if peak == 0 {
        -100.0
    } else {
        20.0 * (f32::from(peak) / 32768.0).log10()
    };
    let clipped = pcm.iter().filter(|s| s.unsigned_abs() >= 32_000).count();
    let levels: Vec<f32> = pcm
        .chunks(FRAME)
        .map(|c| {
            let rms =
                (c.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / c.len() as f64).sqrt();
            if rms > 0.3 {
                20.0 * (rms / 32768.0).log10() as f32
            } else {
                -100.0
            }
        })
        .collect();
    let verdict = |reason: &str, voiced_ms: u32| TakeQuality {
        ok: reason.is_empty(),
        reason: reason.to_string(),
        voiced_ms,
        peak_dbfs,
    };
    if levels.len() < 20 {
        return verdict("no_speech", 0);
    }
    let mut sorted = levels.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    // The room's level: low enough to stay out of the speech even when speech fills
    // most of the window.
    let floor = sorted[sorted.len() / 20];
    let gate = (floor + 12.0)
        .max(sorted[sorted.len() - 1] - 30.0)
        .max(-55.0);
    let voiced: Vec<usize> = (0..levels.len()).filter(|&i| levels[i] > gate).collect();
    let voiced_ms = (voiced.len() * 10) as u32;
    let (Some(&first), Some(&last)) = (voiced.first(), voiced.last()) else {
        return verdict("no_speech", 0);
    };
    if voiced_ms < 250 {
        return verdict("no_speech", voiced_ms);
    }
    if peak_dbfs < -38.0 {
        return verdict("too_quiet", voiced_ms);
    }
    if clipped * 1000 > pcm.len() {
        return verdict("clipped", voiced_ms);
    }
    if first < 8 {
        return verdict("too_early", voiced_ms);
    }
    if last + 8 >= levels.len() {
        return verdict("cut_off", voiced_ms);
    }
    if (last - first) * 10 > 2600 {
        return verdict("too_long", voiced_ms);
    }
    verdict("", voiced_ms)
}

/// Read a recorder WAV back as samples.
pub fn read_wav(path: &Path) -> Result<Vec<i16>> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        bytes.len() >= WAV_HEADER_BYTES as usize,
        "{} is not a recording",
        path.display()
    );
    Ok(bytes[WAV_HEADER_BYTES as usize..]
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect())
}

/// Keep a file name to `[A-Za-z0-9_-]`, so a typed speaker name can't escape the
/// samples folder or trip up the Mac-side tools.
fn sanitize_stem(stem: &str) -> String {
    stem.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

/// A canonical 44-byte PCM WAV header for `data_bytes` of 16 kHz mono 16-bit audio.
fn wav_header(data_bytes: u32) -> [u8; WAV_HEADER_BYTES as usize] {
    let rate = TARGET_SAMPLE_RATE;
    let mut h = [0u8; WAV_HEADER_BYTES as usize];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * 2).to_le_bytes()); // byte rate
    h[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

/// A WAV file written as it goes: a placeholder header, then samples, then the real
/// sizes patched in by [`finish`](WavFile::finish).
struct WavFile {
    file: BufWriter<File>,
    samples: u64,
}

impl WavFile {
    fn create(path: &Path) -> io::Result<Self> {
        let mut file = BufWriter::new(File::create(path)?);
        file.write_all(&wav_header(0))?;
        Ok(Self { file, samples: 0 })
    }

    fn write(&mut self, block: &[i16]) -> io::Result<()> {
        for s in block {
            self.file.write_all(&s.to_le_bytes())?;
        }
        self.samples += block.len() as u64;
        Ok(())
    }

    /// Patch the header sizes and flush; returns the samples written.
    fn finish(mut self) -> io::Result<u64> {
        let data_bytes = u32::try_from(self.samples * 2).unwrap_or(u32::MAX);
        self.file.flush()?;
        let file = self.file.get_mut();
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&wav_header(data_bytes))?;
        file.sync_all()?;
        Ok(self.samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sample-recorder-{name}-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn header_describes_16k_mono_16bit_pcm() {
        let h = wav_header(32_000);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 36 + 32_000);
        assert_eq!(u16::from_le_bytes(h[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(h[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(h[34..36].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 32_000);
    }

    #[test]
    fn finished_file_has_patched_sizes_and_the_samples() {
        let path = temp_dir("wav").join("take.wav");
        let mut wav = WavFile::create(&path).unwrap();
        wav.write(&[1, -2, 300]).unwrap();
        wav.write(&[i16::MAX]).unwrap();
        assert_eq!(wav.finish().unwrap(), 4);

        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 44 + 8);
        assert_eq!(&bytes[..44], &wav_header(8));
        let samples: Vec<i16> = bytes[44..]
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(samples, vec![1, -2, 300, i16::MAX]);
    }

    #[test]
    fn stems_stay_inside_the_folder() {
        assert_eq!(
            sanitize_stem("okay_brutus__Ana__20261129"),
            "okay_brutus__Ana__20261129"
        );
        assert_eq!(sanitize_stem("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_stem("Zoë M."), "Zo__M");
        assert_eq!(sanitize_stem("///"), "");
    }

    fn take(lead_ms: usize, speech_ms: usize, tail_ms: usize, amp: f32) -> Vec<i16> {
        let mut seed = 7u32;
        let mut noise = |n: usize| -> Vec<i16> {
            (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    ((seed >> 16) as i32 % 60 - 30) as i16
                })
                .collect()
        };
        let mut x = noise(lead_ms * 16);
        x.extend((0..speech_ms * 16).map(|i| ((i as f32 * 0.12).sin() * amp) as i16));
        x.extend(noise(tail_ms * 16));
        x
    }

    #[test]
    fn a_good_take_passes_and_bad_ones_say_why() {
        assert_eq!(analyze(&take(500, 900, 600, 8000.0)).reason, "");
        assert!(analyze(&take(500, 900, 600, 8000.0)).ok);
        assert_eq!(analyze(&take(1000, 0, 1000, 0.0)).reason, "no_speech");
        assert_eq!(analyze(&take(500, 900, 600, 300.0)).reason, "too_quiet");
        assert_eq!(analyze(&take(0, 1200, 600, 8000.0)).reason, "too_early");
        assert_eq!(analyze(&take(600, 1300, 0, 8000.0)).reason, "cut_off");
        assert_eq!(analyze(&take(400, 900, 400, 40_000.0)).reason, "clipped");
        assert_eq!(analyze(&take(300, 3000, 300, 8000.0)).reason, "too_long");
    }

    /// The whole start → push → stop cycle. One test, because the recorder is a
    /// process-wide singleton.
    #[test]
    fn records_pushed_blocks_and_refuses_overlap() {
        let dir = temp_dir("cycle");
        push(&[5.0; 10]); // Not recording yet: ignored.

        let path = start(dir.to_str().unwrap(), "okay_brutus__test").unwrap();
        assert!(path.ends_with("okay_brutus__test.wav"));
        assert!(is_recording());
        assert!(start(dir.to_str().unwrap(), "second").is_err());

        push(&[100.0, -100.0, 40_000.0]);
        push(&[-40_000.0]);
        let summary = stop().unwrap();
        assert!(!is_recording());
        assert_eq!(summary.dropped_samples, 0);
        assert!((summary.seconds - 4.0 / 16_000.0).abs() < 1e-6);

        let bytes = fs::read(&summary.path).unwrap();
        let samples: Vec<i16> = bytes[44..]
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(samples, vec![100, -100, i16::MAX, i16::MIN]);

        push(&[5.0; 10]); // Stopped: ignored, and stopping again is an error.
        assert!(stop().is_err());
    }
}
