//! openWakeWord features on the Core: the frozen melspectrogram + embedding models,
//! run exactly as the display's detector runs them
//! (`anamanti-display/rust/src/wakeword/detector.rs`) and as upstream's streaming
//! `AudioFeatures` does, so a classifier trained on these features scores the same
//! way on the device, and upstream's precomputed feature sets can train it too.
//!
//! The two models are the display's bundled copies, compiled into the Core so a
//! fresh install needs no download. A parity test pins the embeddings to a fixture
//! the display's own detector produces.

use anyhow::{anyhow, Context, Result};
use tract_onnx::prelude::*;

/// New samples per step (80 ms @ 16 kHz); one embedding each.
pub const CHUNK_SAMPLES: usize = 1280;
/// Previous samples fed ahead of each chunk (upstream's `160*3`).
const CONTEXT_SAMPLES: usize = 480;
const MEL_INPUT_SAMPLES: usize = CHUNK_SAMPLES + CONTEXT_SAMPLES;
const MEL_BINS: usize = 32;
const EMBED_WINDOW_FRAMES: usize = 76;
/// Embedding dimensionality produced by the feature model.
pub const EMBED_DIM: usize = 96;
/// Embeddings per classifier window.
pub const WINDOW_EMBEDDINGS: usize = 16;
/// Values in one classifier input window (`[16, 96]` flattened).
pub const WINDOW_LEN: usize = WINDOW_EMBEDDINGS * EMBED_DIM;
/// Mel frames the melspectrogram model yields per step.
const MEL_FRAMES_PER_CHUNK: usize = 8;
/// Embeddings at the start of a clip still shaped by the initial mel buffer
/// (upstream starts it as ones); [`windows`] and [`last_window`] skip them.
const WARMUP_EMBEDDINGS: usize = EMBED_WINDOW_FRAMES.div_ceil(MEL_FRAMES_PER_CHUNK);
const MEL_SCALE: f32 = 10.0;
const MEL_BIAS: f32 = 2.0;

/// The display's bundled frozen models.
pub const MELSPEC_ONNX: &[u8] =
    include_bytes!("../../../anamanti-display/assets/models/melspectrogram.onnx");
pub const EMBEDDING_ONNX: &[u8] =
    include_bytes!("../../../anamanti-display/assets/models/embedding_model.onnx");

type Plan = TypedRunnableModel<TypedModel>;

/// One 96-value embedding (80 ms hop).
pub type Embedding = [f32; EMBED_DIM];

/// Runs PCM through the frozen feature models. Stateless between calls, so one
/// extractor can serve any number of clips (one per worker thread).
pub struct FeatureExtractor {
    melspec: Plan,
    embedding: Plan,
}

impl FeatureExtractor {
    pub fn new() -> Result<Self> {
        Ok(Self {
            melspec: load(MELSPEC_ONNX, &[1, MEL_INPUT_SAMPLES]).context("melspectrogram model")?,
            embedding: load(EMBEDDING_ONNX, &[1, EMBED_WINDOW_FRAMES, MEL_BINS, 1])
                .context("embedding model")?,
        })
    }

    /// Every embedding the display's detector would produce for `pcm` (16 kHz,
    /// samples in `i16` range) from a fresh start, one per 1280 samples. A trailing
    /// partial chunk is dropped, as on the device.
    pub fn embeddings(&self, pcm: &[f32]) -> Result<Vec<Embedding>> {
        let mut mel: std::collections::VecDeque<f32> =
            std::iter::repeat_n(1.0, EMBED_WINDOW_FRAMES * MEL_BINS).collect();
        let mut context = vec![0f32; CONTEXT_SAMPLES];
        let mut out = Vec::with_capacity(pcm.len() / CHUNK_SAMPLES);
        let mut input = Vec::with_capacity(MEL_INPUT_SAMPLES);
        for chunk in pcm.chunks_exact(CHUNK_SAMPLES) {
            input.clear();
            input.extend_from_slice(&context);
            input.extend_from_slice(chunk);
            context.clear();
            context.extend_from_slice(&chunk[CHUNK_SAMPLES - CONTEXT_SAMPLES..]);
            let t = tract_ndarray::Array2::from_shape_vec((1, MEL_INPUT_SAMPLES), input.clone())?;
            let mel_out = self.melspec.run(tvec!(t.into_tensor().into()))?;
            mel.extend(
                mel_out[0]
                    .to_array_view::<f32>()?
                    .iter()
                    .map(|v| v / MEL_SCALE + MEL_BIAS),
            );
            while mel.len() > EMBED_WINDOW_FRAMES * MEL_BINS {
                mel.pop_front();
            }
            let window: Vec<f32> = mel.iter().copied().collect();
            let emb_in = tract_ndarray::Array4::from_shape_vec(
                (1, EMBED_WINDOW_FRAMES, MEL_BINS, 1),
                window,
            )?;
            let emb_out = self.embedding.run(tvec!(emb_in.into_tensor().into()))?;
            let view = emb_out[0].to_array_view::<f32>()?;
            let mut e = [0f32; EMBED_DIM];
            let mut n = 0;
            for (dst, &v) in e.iter_mut().zip(view.iter()) {
                *dst = v;
                n += 1;
            }
            if n != EMBED_DIM {
                return Err(anyhow!(
                    "embedding model produced {n} values, expected {EMBED_DIM}"
                ));
            }
            out.push(e);
        }
        Ok(out)
    }

    /// Embeddings for `i16` PCM.
    pub fn embeddings_i16(&self, pcm: &[i16]) -> Result<Vec<Embedding>> {
        let f: Vec<f32> = pcm.iter().map(|&s| f32::from(s)).collect();
        self.embeddings(&f)
    }
}

/// Classifier windows (16 consecutive embeddings, flattened) every `stride`
/// embeddings, skipping the start-up embeddings.
pub fn windows(embs: &[Embedding], stride: usize) -> Vec<[f32; WINDOW_LEN]> {
    if embs.len() < WARMUP_EMBEDDINGS + WINDOW_EMBEDDINGS {
        return Vec::new();
    }
    (WARMUP_EMBEDDINGS..=embs.len() - WINDOW_EMBEDDINGS)
        .step_by(stride.max(1))
        .map(|i| window_at(embs, i))
        .collect()
}

/// The window ending at the last embedding: what the device scores the moment a
/// clip's audio has been heard. `None` when the clip is too short to fill one past
/// the start-up embeddings.
pub fn last_window(embs: &[Embedding]) -> Option<[f32; WINDOW_LEN]> {
    (embs.len() >= WARMUP_EMBEDDINGS + WINDOW_EMBEDDINGS)
        .then(|| window_at(embs, embs.len() - WINDOW_EMBEDDINGS))
}

fn window_at(embs: &[Embedding], start: usize) -> [f32; WINDOW_LEN] {
    let mut w = [0f32; WINDOW_LEN];
    for (k, e) in embs[start..start + WINDOW_EMBEDDINGS].iter().enumerate() {
        w[k * EMBED_DIM..(k + 1) * EMBED_DIM].copy_from_slice(e);
    }
    w
}

/// Samples of audio a clip needs for one clean window: the start-up embeddings plus
/// the 16 the classifier reads (about 2 s).
pub fn min_clip_samples() -> usize {
    (WARMUP_EMBEDDINGS + WINDOW_EMBEDDINGS) * CHUNK_SAMPLES
}

/// Seconds between consecutive embeddings (and so between windows at stride 1).
pub const EMBEDDING_HOP_SECS: f32 = CHUNK_SAMPLES as f32 / 16_000.0;

fn load(bytes: &[u8], shape: &[usize]) -> Result<Plan> {
    let model = tract_onnx::onnx()
        .model_for_read(&mut std::io::Cursor::new(bytes))?
        .with_input_fact(
            0,
            InferenceFact::dt_shape(f32::datum_type(), shape.to_vec()),
        )?
        .into_optimized()?
        .into_runnable()?;
    Ok(model)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The deterministic test signal shared with the display's parity test
    /// (`detector.rs::writes_core_parity_fixture`): a gliding tone plus seeded noise.
    pub(crate) fn parity_signal() -> Vec<f32> {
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

    #[test]
    fn embedded_models_are_the_display_copies() {
        use sha2::{Digest, Sha256};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../anamanti-display/assets/models");
        for (name, bytes) in [
            ("melspectrogram.onnx", MELSPEC_ONNX),
            ("embedding_model.onnx", EMBEDDING_ONNX),
        ] {
            let on_disk = std::fs::read(root.join(name)).unwrap();
            assert_eq!(Sha256::digest(&on_disk), Sha256::digest(bytes), "{name}");
        }
    }

    #[test]
    fn matches_the_display_detector() {
        let fixture: Vec<Vec<f32>> = serde_json::from_str(include_str!(
            "../../tests/fixtures/wakeword/display_embeddings.json"
        ))
        .unwrap();
        let fx = FeatureExtractor::new().unwrap();
        let embs = fx.embeddings(&parity_signal()).unwrap();
        assert_eq!(embs.len(), fixture.len());
        let worst = embs
            .iter()
            .flatten()
            .zip(fixture.iter().flatten())
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        assert!(
            worst < 1e-3,
            "embeddings differ from the display by {worst}"
        );
    }

    #[test]
    fn windows_step_through_the_embeddings() {
        let n = WARMUP_EMBEDDINGS + 20;
        let embs: Vec<Embedding> = (0..n).map(|i| [i as f32; EMBED_DIM]).collect();
        let w = windows(&embs, 2);
        assert_eq!(w.len(), 3); // starts warm-up + 0, 2, 4
        assert_eq!(w[1][0], (WARMUP_EMBEDDINGS + 2) as f32);
        assert_eq!(w[1][WINDOW_LEN - 1], (WARMUP_EMBEDDINGS + 17) as f32);
        assert_eq!(last_window(&embs).unwrap()[0], (n - 16) as f32);
        assert!(last_window(&embs[..WARMUP_EMBEDDINGS + 15]).is_none());
    }

    #[test]
    fn mel_frames_per_chunk() {
        let fx = FeatureExtractor::new().unwrap();
        let input = tract_ndarray::Array2::<f32>::zeros((1, MEL_INPUT_SAMPLES));
        let out = fx.melspec.run(tvec!(input.into_tensor().into())).unwrap();
        assert_eq!(
            out[0].len() / MEL_BINS,
            MEL_FRAMES_PER_CHUNK,
            "shape {:?}",
            out[0].shape()
        );
    }

    #[test]
    fn min_clip_is_enough_for_one_window() {
        let fx = FeatureExtractor::new().unwrap();
        let pcm = vec![0f32; min_clip_samples()];
        assert!(last_window(&fx.embeddings(&pcm).unwrap()).is_some());
        let short = vec![0f32; min_clip_samples() - CHUNK_SAMPLES];
        assert!(last_window(&fx.embeddings(&short).unwrap()).is_none());
    }
}
