//! openWakeWord inference pipeline on `tract-onnx` (Plan.MD §3, Phase 2).
//!
//! openWakeWord runs three ONNX models in series, exactly the chain used by the
//! upstream project (github.com/dscripka/openWakeWord):
//!
//! 1. **Melspectrogram** (`melspectrogram.onnx`): raw 16 kHz audio -> mel frames
//!    with 32 mel bins. openWakeWord then applies the affine transform
//!    `mel/10 + 2` before the next stage.
//! 2. **Embedding / feature** (`embedding_model.onnx`): a sliding window of 76
//!    mel frames (32 bins) -> a 96-dim embedding. Windows advance 8 frames at a
//!    time (~80 ms hop), matching openWakeWord's streaming stride.
//! 3. **Wake word** (`<model>.onnx`, e.g. `alexa_v0.1.onnx`): the last 16
//!    embeddings -> a single confidence score in [0, 1].
//!
//! Framing follows upstream's streaming `AudioFeatures` exactly: each 1280-sample
//! (80 ms) chunk goes to the melspectrogram model together with the 480 samples
//! before it, which yields 8 mel frames (10 ms apart), and each chunk then produces
//! one embedding from the newest 76 frames. The pretrained classifiers were trained
//! on features made this way. (Until 2026-11-29 the chunk went in alone, giving 5
//! frames and dropping 30 ms of audio between chunks; stock `hey_jarvis` scored a
//! mean 0.70 on synthetic takes that way versus 0.999 with upstream framing.)
//!
//! Every model gets a concrete input shape so `tract` can fully optimize the graph.
//! State (partial audio chunk, the previous chunk's tail, rolling mel frames,
//! rolling embeddings) is carried across calls so scoring is continuous over the
//! live audio stream. `anamanti-core`'s `wakeword/features.rs` runs the same chain
//! to train custom classifiers; a shared fixture keeps the two identical.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use tract_onnx::prelude::*;

/// New samples consumed per step (80 ms @ 16 kHz).
const MELSPEC_CHUNK_SAMPLES: usize = 1280;
/// Samples of the previous audio fed ahead of each chunk (upstream's `160*3`).
const MELSPEC_CONTEXT_SAMPLES: usize = 480;
/// The melspectrogram model's input length per step.
const MELSPEC_INPUT_SAMPLES: usize = MELSPEC_CHUNK_SAMPLES + MELSPEC_CONTEXT_SAMPLES;
/// Mel bins produced per frame by the melspectrogram model.
const MEL_BINS: usize = 32;
/// Mel frames per embedding window (feature model input).
const EMBED_WINDOW_FRAMES: usize = 76;
/// Embedding dimensionality produced by the feature model.
const EMBED_DIM: usize = 96;
/// Embeddings fed to the wake-word classifier per score.
const WAKEWORD_WINDOW_EMBEDDINGS: usize = 16;
/// openWakeWord's mel normalization applied before the feature model.
const MEL_SCALE: f32 = 10.0;
const MEL_BIAS: f32 = 2.0;

/// Filesystem locations of the three ONNX models that make up a detector.
#[derive(Debug, Clone)]
pub struct WakeWordModelPaths {
    pub melspec: PathBuf,
    pub embedding: PathBuf,
    pub wakeword: PathBuf,
}

type Plan = std::sync::Arc<TypedRunnableModel>;

/// A loaded, stateful openWakeWord detector. Not `Send`-hostile — it lives
/// entirely on the engine's inference thread.
pub struct WakeWordDetector {
    melspec: Plan,
    embedding: Plan,
    wakeword: Plan,

    /// Raw 16 kHz samples awaiting a full melspectrogram chunk.
    audio_accum: Vec<f32>,
    /// The last [`MELSPEC_CONTEXT_SAMPLES`] samples already consumed.
    context: Vec<f32>,
    /// The newest [`EMBED_WINDOW_FRAMES`] mel frames (flattened, `MEL_BINS` each).
    mel: VecDeque<f32>,
    /// Rolling embeddings (flattened, `EMBED_DIM` each); at most the last 16.
    embeddings: VecDeque<f32>,
    /// Embeddings produced since load. Lets a test pick out each new one; the Core's
    /// training features are checked against them (`anamanti-core` `features.rs`).
    produced: u64,
}

impl WakeWordDetector {
    /// Load and optimize the three-model chain. Fails if any model file is
    /// missing so the engine can fall back to a capture-only status mode.
    pub fn load(paths: &WakeWordModelPaths) -> Result<Self> {
        let melspec = load_model(&paths.melspec, &[1, MELSPEC_INPUT_SAMPLES])?;
        let embedding = load_model(&paths.embedding, &[1, EMBED_WINDOW_FRAMES, MEL_BINS, 1])?;
        let wakeword = load_model(&paths.wakeword, &[1, WAKEWORD_WINDOW_EMBEDDINGS, EMBED_DIM])?;

        Ok(Self {
            melspec,
            embedding,
            wakeword,
            audio_accum: Vec::with_capacity(MELSPEC_CHUNK_SAMPLES * 2),
            context: vec![0.0; MELSPEC_CONTEXT_SAMPLES],
            // Upstream starts its mel buffer as 76 frames of ones.
            mel: std::iter::repeat_n(1.0, EMBED_WINDOW_FRAMES * MEL_BINS).collect(),
            embeddings: VecDeque::with_capacity(WAKEWORD_WINDOW_EMBEDDINGS * EMBED_DIM),
            produced: 0,
        })
    }

    /// Forget all streaming state, as if freshly loaded. Used when wake-word listening
    /// resumes after being switched off (issue #206), so the first scores aren't built
    /// from audio buffered before the gap.
    pub fn reset(&mut self) {
        self.audio_accum.clear();
        self.context.clear();
        self.context.resize(MELSPEC_CONTEXT_SAMPLES, 0.0);
        self.mel.clear();
        self.mel
            .extend(std::iter::repeat_n(1.0, EMBED_WINDOW_FRAMES * MEL_BINS));
        self.embeddings.clear();
    }

    /// Feed 16 kHz mono audio (samples in `i16` range as `f32`). Returns the
    /// highest wake-word confidence produced while consuming this block, if any
    /// score was computed.
    pub fn push_audio(&mut self, samples: &[f32]) -> Result<Option<f32>> {
        self.audio_accum.extend_from_slice(samples);
        let mut best: Option<f32> = None;

        while self.audio_accum.len() >= MELSPEC_CHUNK_SAMPLES {
            let chunk: Vec<f32> = self.audio_accum.drain(0..MELSPEC_CHUNK_SAMPLES).collect();
            if let Some(score) = self.process_chunk(&chunk)? {
                best = Some(best.map_or(score, |b| b.max(score)));
            }
        }
        Ok(best)
    }

    /// Run one 1280-sample chunk through the full mel -> embedding -> classifier
    /// chain, advancing all rolling state.
    fn process_chunk(&mut self, chunk: &[f32]) -> Result<Option<f32>> {
        // 1) Melspectrogram over the previous 480 samples + this chunk: 8 frames.
        let mut input = Vec::with_capacity(MELSPEC_INPUT_SAMPLES);
        input.extend_from_slice(&self.context);
        input.extend_from_slice(chunk);
        self.context.clear();
        self.context
            .extend_from_slice(&chunk[MELSPEC_CHUNK_SAMPLES - MELSPEC_CONTEXT_SAMPLES..]);
        let input = tract_ndarray::Array2::from_shape_vec((1, MELSPEC_INPUT_SAMPLES), input)
            .context("shaping melspec input")?;
        let mel_out = self.melspec.run(tvec!(input.into_tensor().into()))?;
        let mel_view = mel_out[0].to_plain_array_view::<f32>()?;
        for &v in mel_view.iter() {
            self.mel.push_back(v / MEL_SCALE + MEL_BIAS);
        }
        while self.mel.len() > EMBED_WINDOW_FRAMES * MEL_BINS {
            self.mel.pop_front();
        }

        // 2) Embedding of the newest 76 frames.
        let window: Vec<f32> = self.mel.iter().copied().collect();
        let emb_in =
            tract_ndarray::Array4::from_shape_vec((1, EMBED_WINDOW_FRAMES, MEL_BINS, 1), window)
                .context("shaping embedding input")?;
        let emb_out = self.embedding.run(tvec!(emb_in.into_tensor().into()))?;
        let emb_view = emb_out[0].to_plain_array_view::<f32>()?;
        let emb: Vec<f32> = emb_view.iter().copied().take(EMBED_DIM).collect();
        if emb.len() != EMBED_DIM {
            return Err(anyhow!(
                "embedding model produced {} values, expected {EMBED_DIM}",
                emb.len()
            ));
        }
        self.embeddings.extend(emb);
        self.produced += 1;
        while self.embeddings.len() > WAKEWORD_WINDOW_EMBEDDINGS * EMBED_DIM {
            self.embeddings.pop_front();
        }

        // 3) Wake word: score once we have a full 16-embedding window.
        if self.embeddings.len() == WAKEWORD_WINDOW_EMBEDDINGS * EMBED_DIM {
            return self.score_embeddings().map(Some);
        }
        Ok(None)
    }

    /// Run the wake-word classifier over the current 16-embedding window.
    fn score_embeddings(&self) -> Result<f32> {
        let flat: Vec<f32> = self.embeddings.iter().copied().collect();
        let ww_in =
            tract_ndarray::Array3::from_shape_vec((1, WAKEWORD_WINDOW_EMBEDDINGS, EMBED_DIM), flat)
                .context("shaping wake-word input")?;
        let ww_out = self.wakeword.run(tvec!(ww_in.into_tensor().into()))?;
        let ww_view = ww_out[0].to_plain_array_view::<f32>()?;
        // The classifier emits a single sigmoid confidence; be tolerant of shape.
        let score = ww_view.iter().copied().fold(f32::MIN, f32::max);
        if score == f32::MIN {
            return Err(anyhow!("wake-word model produced no output"));
        }
        Ok(score)
    }
}

/// Load an ONNX model, pin its input shape so the graph is fully typed, and
/// optimize it into a runnable plan.
fn load_model(path: &Path, input_shape: &[usize]) -> Result<Plan> {
    if !path.exists() {
        return Err(anyhow!("model file not found: {}", path.display()));
    }
    let model = tract_onnx::onnx()
        .model_for_path(path)
        .with_context(|| format!("loading ONNX model {}", path.display()))?
        .with_input_fact(
            0,
            InferenceFact::dt_shape(f32::datum_type(), input_shape.to_vec()),
        )
        .with_context(|| format!("setting input shape for {}", path.display()))?
        .into_optimized()
        .with_context(|| format!("optimizing {}", path.display()))?
        .into_runnable()
        .with_context(|| format!("making {} runnable", path.display()))?;
    Ok(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bundled openWakeWord models shipped in `assets/models/` (see
    /// `pubspec.yaml` + `lib/src/engine/model_assets.dart`). Resolved relative to
    /// this crate so the test runs from `cargo test` in `/rust`.
    fn bundled_models() -> WakeWordModelPaths {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/models");
        WakeWordModelPaths {
            melspec: root.join("melspectrogram.onnx"),
            embedding: root.join("embedding_model.onnx"),
            wakeword: root.join("hey_jarvis.onnx"),
        }
    }

    /// Isolation harness for on-hardware debugging: feed a real mono PCM16 clip of
    /// the wake word through the detector and assert it scores a clear detection.
    /// This is how the Echo Show capture bug was pinned down — a clip pulled off the
    /// device scored ~0 until it was resampled to correct the HAL's 2x rate error,
    /// isolating the fault to sample-rate handling rather than the model or mic.
    ///
    /// Runs only when `HEY_JARVIS_WAV` points at a file; ignored in normal CI.
    /// Optional env knobs:
    /// - `HEADER`   bytes to skip (44 for a canonical WAV, 0 for a raw PCM dump).
    /// - `SRC_RATE` treat the input as this rate and run it through the engine
    ///   `Resampler` down to 16 kHz first, reproducing the device path.
    #[test]
    fn scores_real_wake_word_clip() {
        let Ok(wav) = std::env::var("HEY_JARVIS_WAV") else {
            eprintln!("skipping: set HEY_JARVIS_WAV=/path/to/mono_pcm16.wav to run");
            return;
        };
        let paths = bundled_models();
        let mut detector = WakeWordDetector::load(&paths).expect("bundled models load");

        let bytes = std::fs::read(&wav).expect("read wav");
        let header: usize = std::env::var("HEADER")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(44);
        let mut samples: Vec<f32> = bytes[header..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32)
            .collect();

        if let Some(src) = std::env::var("SRC_RATE")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
        {
            let mut r = crate::audio::resample::Resampler::new(src, 16_000);
            let mut out = Vec::new();
            r.process(&samples, &mut out);
            eprintln!(
                "resampled {src}Hz->16kHz: {} -> {} samples",
                samples.len(),
                out.len()
            );
            samples = out;
        }
        let maxabs = samples.iter().fold(0f32, |m, &s| m.max(s.abs()));
        eprintln!("loaded {} samples (max |amp| = {maxabs:.0})", samples.len());

        let mut peak = 0.0f32;
        for chunk in samples.chunks(1280) {
            if let Some(score) = detector.push_audio(chunk).expect("inference runs") {
                peak = peak.max(score);
            }
        }
        eprintln!("peak wake-word score for clip = {peak:.4}");
        assert!(peak > 0.3, "expected a clear detection, got peak {peak:.4}");
    }

    /// Diagnostic harness: score every 16 kHz mono WAV in `WAKE_CLIPS_DIR` with the
    /// classifier at `WAKEWORD_MODEL` (default the bundled `hey_jarvis.onnx`) and
    /// print each clip's peak, e.g. to check a Core-trained custom wake word against
    /// held-out recordings. Ignored unless `WAKE_CLIPS_DIR` is set.
    #[test]
    fn scores_a_folder_of_clips() {
        let Ok(dir) = std::env::var("WAKE_CLIPS_DIR") else {
            return;
        };
        let mut paths = bundled_models();
        if let Ok(m) = std::env::var("WAKEWORD_MODEL") {
            paths.wakeword = m.into();
        }
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "wav"))
            .collect();
        files.sort();
        for f in files {
            let mut detector = WakeWordDetector::load(&paths).expect("models load");
            let bytes = std::fs::read(&f).unwrap();
            let samples: Vec<f32> = bytes[44..]
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32)
                .collect();
            let mut peak = 0f32;
            for chunk in samples.chunks(1280) {
                if let Some(s) = detector.push_audio(chunk).unwrap() {
                    peak = peak.max(s);
                }
            }
            println!("{peak:.4} {}", f.file_name().unwrap().to_string_lossy());
        }
    }

    /// The deterministic signal the Core's feature parity test also generates
    /// (`anamanti-core/src/wakeword/features.rs::parity_signal`).
    fn parity_signal() -> Vec<f32> {
        let n = 16_000 * 3;
        let mut seed: u32 = 12345;
        (0..n)
            .map(|i| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let noise = ((seed >> 16) as f32 / 32_768.0 - 1.0) * 600.0;
                let t = i as f32 / 16_000.0;
                let f = 200.0 + 300.0 * t;
                (2.0 * std::f32::consts::PI * f * t).sin() * 6000.0 + noise
            })
            .collect()
    }

    /// Every embedding the detector produces for the parity signal. The Core trains
    /// wake-word classifiers on its own copy of this feature chain, so the two must
    /// agree; this test checks the display against the shared fixture, and with
    /// `WRITE_WAKEWORD_FIXTURE=1` rewrites it.
    #[test]
    fn core_feature_parity_fixture() {
        let paths = bundled_models();
        let mut detector = WakeWordDetector::load(&paths).expect("bundled models load");
        let mut all: Vec<Vec<f32>> = Vec::new();
        for chunk in parity_signal().chunks(MELSPEC_CHUNK_SAMPLES) {
            let before = detector.produced;
            detector.push_audio(chunk).expect("inference runs");
            let new = (detector.produced - before) as usize;
            let flat: Vec<f32> = detector.embeddings.iter().copied().collect();
            let have = flat.len() / EMBED_DIM;
            for k in have - new..have {
                all.push(flat[k * EMBED_DIM..(k + 1) * EMBED_DIM].to_vec());
            }
        }
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../anamanti-core/tests/fixtures/wakeword/display_embeddings.json");
        if std::env::var("WRITE_WAKEWORD_FIXTURE").is_ok() {
            std::fs::create_dir_all(fixture.parent().unwrap()).unwrap();
            std::fs::write(&fixture, serde_json::to_string(&all).unwrap()).unwrap();
        }
        let expected: Vec<Vec<f32>> =
            serde_json::from_str(&std::fs::read_to_string(&fixture).unwrap()).unwrap();
        assert_eq!(all.len(), expected.len());
        let worst = all
            .iter()
            .flatten()
            .zip(expected.iter().flatten())
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        assert!(
            worst < 1e-3,
            "embeddings drifted from the fixture by {worst}"
        );
    }

    /// A classifier the Core trained and exported (`anamanti-core` `onnx_export.rs`)
    /// loads with this crate's tract and scores the same windows the same way, so a
    /// custom wake word runs on the device exactly as it did in training.
    #[test]
    fn loads_a_core_exported_classifier() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../anamanti-core/tests/fixtures/wakeword");
        let model = load_model(
            &dir.join("tiny_ww.onnx"),
            &[1, WAKEWORD_WINDOW_EMBEDDINGS, EMBED_DIM],
        )
        .expect("Core-exported classifier loads");
        let cases: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("tiny_ww_cases.json")).unwrap())
                .unwrap();
        let windows = cases["windows"].as_array().unwrap();
        let scores = cases["scores"].as_array().unwrap();
        for (w, want) in windows.iter().zip(scores) {
            let flat: Vec<f32> = w
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap() as f32)
                .collect();
            let input = tract_ndarray::Array3::from_shape_vec(
                (1, WAKEWORD_WINDOW_EMBEDDINGS, EMBED_DIM),
                flat,
            )
            .unwrap();
            let out = model.run(tvec!(input.into_tensor().into())).unwrap();
            let got = out[0].to_plain_array_view::<f32>().unwrap()[[0, 0]];
            let want = want.as_f64().unwrap() as f32;
            assert!(
                (got - want).abs() < 1e-4,
                "device scored {got}, Core {want}"
            );
        }
    }

    /// The real bundled model chain loads on `tract` and scores a live stream.
    /// This is the guardrail that the shipped `.onnx` files parse and their shapes
    /// line up with the pipeline (melspec → embedding → classifier). Skipped if the
    /// assets aren't present (e.g. a checkout without the model download).
    #[test]
    fn bundled_openwakeword_models_load_and_score() {
        let paths = bundled_models();
        if !paths.melspec.exists() || !paths.embedding.exists() || !paths.wakeword.exists() {
            eprintln!("skipping: bundled models not present at {:?}", paths);
            return;
        }

        let mut detector = WakeWordDetector::load(&paths).expect("bundled models load");

        // Feed ~6 s of 16 kHz audio (a quiet 220 Hz tone) — comfortably more than
        // the ~200 mel frames the chain needs before its first 16-embedding score.
        // We don't assert a detection, only that inference runs end-to-end and
        // yields an in-range confidence once enough context has accumulated.
        let mut produced_score = false;
        for block in 0..120 {
            let mut samples = [0f32; 800]; // 50 ms blocks
            for (i, s) in samples.iter_mut().enumerate() {
                let t = (block * 800 + i) as f32 / 16_000.0;
                *s = (2.0 * std::f32::consts::PI * 220.0 * t).sin() * 1000.0;
            }
            if let Some(score) = detector.push_audio(&samples).expect("inference runs") {
                assert!(
                    (0.0..=1.0).contains(&score),
                    "confidence {score} out of range"
                );
                produced_score = true;
            }
        }
        assert!(
            produced_score,
            "detector should produce at least one score over ~2 s of audio"
        );
    }
}
