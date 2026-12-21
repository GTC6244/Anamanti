//! Core-side slideshow photo content filter (issue #237).
//!
//! The idle Google-Drive slideshow on the display asks the Core to score each
//! downloaded photo before showing it, so receipts, paper documents,
//! screenshots/labels and blurry photos are hidden while landscapes, people, pets,
//! cities and events are kept. The vision model + onnxruntime live here on the Mac
//! (the device Rust has neither `ort` nor `image`), which is why the filter runs on
//! the Core; the device sends the photo bytes up (`anamanti-score-photo`) and gets back
//! a keep/reject verdict (`anamanti-photo-score`).
//!
//! The pipeline is three stages:
//!   1. **Blur gate** ([`blur`]): variance of the discrete Laplacian; below a threshold
//!      ⇒ reject without running the model.
//!   2. **Preprocess** ([`preprocess`]): CLIP resize + center-crop + normalize into the
//!      `[1,3,256,256]` f32 tensor the MobileCLIP2-S0 vision encoder wants.
//!   3. **Score** ([`score`]): run the vision encoder, L2-normalize, cosine-vs-prompt
//!      softmax, and accept when the summed positive-prompt probability clears the keep
//!      threshold.
//!
//! A single dedicated worker thread owns the `ort::Session` (no mutex), runs at a
//! lowered priority (`nice +10`) so slideshow scoring never starves live turns, and is
//! fed one photo at a time. **Fail-open:** a decode or inference error accepts the photo
//! (shows it unfiltered), matching the device's fail-open behaviour when the Core is
//! unreachable; only the blur gate and a low keep-probability produce a real reject.

pub mod blur;
pub mod embeddings;
mod imageops;
pub mod preprocess;
pub mod score;

use std::sync::{Arc, RwLock};

use crate::settings::PhotoFilterConfig;
use crate::wyoming::protocol::PhotoScore;

/// A photo the device sent unfiltered (fail open): shown as-is. Used when the filter is
/// off/unconfigured, and inside the worker when a photo can't be decoded or scored.
fn accept_open() -> PhotoScore {
    PhotoScore {
        accepted: true,
        laplacian_variance: 0.0,
        keep_probability: 1.0,
    }
}

/// Resolved scoring knobs handed to the worker (defaults come from
/// [`PhotoFilterConfig`]).
#[derive(Debug, Clone, Copy)]
struct Params {
    blur_threshold: f64,
    keep_threshold: f64,
    logit_scale: f64,
}

/// The Core's photo-filter service: a handle to the dedicated scoring worker thread.
pub struct PhotoFilter {
    /// The scoring thresholds, read live by the worker so a config-page edit of
    /// `blur_threshold` / `keep_threshold` / `logit_scale` takes effect without a
    /// restart (via [`PhotoFilter::update_params`]). Enabling/disabling the filter or
    /// changing the model/embeddings path still needs a restart — the worker owns the
    /// ONNX session.
    params: Arc<RwLock<Params>>,
    #[cfg(feature = "photo-filter")]
    tx: tokio::sync::mpsc::UnboundedSender<Job>,
}

#[cfg(feature = "photo-filter")]
struct Job {
    file_id: String,
    bytes: Vec<u8>,
    reply: tokio::sync::oneshot::Sender<PhotoScore>,
}

impl PhotoFilter {
    /// Start the filter from the live config. Returns:
    /// * `Ok(None)` when the filter is disabled, not configured (no model/embeddings
    ///   path), or this build has no onnxruntime (the `photo-filter` feature is off) —
    ///   the caller then fails open and shows every photo.
    /// * `Ok(Some(_))` with a running worker when enabled + configured + loaded.
    /// * `Err(_)` only when enabled + configured but the model or embeddings fail to
    ///   load (fail-loud at boot, like the Silero VAD).
    pub fn try_start(cfg: &PhotoFilterConfig) -> anyhow::Result<Option<Arc<PhotoFilter>>> {
        if !cfg.enabled {
            return Ok(None);
        }
        let (Some(model_path), Some(embeddings_path)) =
            (cfg.model_path(), cfg.embeddings_path())
        else {
            log::warn!(
                "photo filter enabled but model_path/embeddings_path not set; \
                 showing the slideshow unfiltered"
            );
            return Ok(None);
        };
        let params = Params {
            blur_threshold: cfg.blur_threshold,
            keep_threshold: cfg.keep_threshold,
            logit_scale: cfg.logit_scale,
        };
        #[cfg(not(feature = "photo-filter"))]
        {
            let _ = (model_path, embeddings_path, params);
            log::warn!(
                "photo filter enabled but this Core was built without the `photo-filter` \
                 feature (no onnxruntime); showing the slideshow unfiltered"
            );
            Ok(None)
        }
        #[cfg(feature = "photo-filter")]
        {
            let filter = Self::start_worker(&model_path, &embeddings_path, params)?;
            log::info!(
                "photo filter started (model={}, blur_threshold={:.1}, keep_threshold={:.2}, \
                 logit_scale={:.1})",
                model_path.display(),
                params.blur_threshold,
                params.keep_threshold,
                params.logit_scale,
            );
            Ok(Some(filter))
        }
    }

    /// Score one downloaded photo. Never fails: any internal error (worker gone,
    /// disabled build) accepts the photo so the slideshow keeps running (fail open).
    pub async fn score(&self, file_id: &str, bytes: Vec<u8>) -> PhotoScore {
        #[cfg(not(feature = "photo-filter"))]
        {
            let _ = (file_id, bytes);
            accept_open()
        }
        #[cfg(feature = "photo-filter")]
        {
            let (reply, rx) = tokio::sync::oneshot::channel();
            let job = Job {
                file_id: file_id.to_string(),
                bytes,
                reply,
            };
            if self.tx.send(job).is_err() {
                log::warn!("photo filter worker gone; showing {file_id} unfiltered");
                return accept_open();
            }
            match rx.await {
                Ok(score) => score,
                Err(_) => {
                    log::warn!("photo filter worker dropped reply; showing {file_id} unfiltered");
                    accept_open()
                }
            }
        }
    }

    /// Update the live scoring thresholds (config page). Takes effect on the next photo
    /// without a restart; see the [`PhotoFilter::params`] note for what still needs one.
    pub fn update_params(&self, cfg: &PhotoFilterConfig) {
        if let Ok(mut p) = self.params.write() {
            p.blur_threshold = cfg.blur_threshold;
            p.keep_threshold = cfg.keep_threshold;
            p.logit_scale = cfg.logit_scale;
        }
    }

    #[cfg(feature = "photo-filter")]
    fn start_worker(
        model_path: &std::path::Path,
        embeddings_path: &std::path::Path,
        params: Params,
    ) -> anyhow::Result<Arc<PhotoFilter>> {
        use anyhow::Context;

        // Load the prompt embeddings up front so a bad/missing file is a boot error.
        let prompts = embeddings::PromptEmbeddings::load(embeddings_path)?;
        let model_path = model_path.to_path_buf();
        let model_label = model_path.display().to_string();
        let params = Arc::new(RwLock::new(params));
        let worker_params = params.clone();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        std::thread::Builder::new()
            .name("photo-filter".into())
            .spawn(move || {
                // Lowered priority: slideshow scoring must never starve a live voice turn.
                #[cfg(unix)]
                unsafe {
                    if libc::setpriority(libc::PRIO_PROCESS, 0, 10) != 0 {
                        log::warn!(
                            "photo filter: could not lower worker priority: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                }
                let mut session = match worker::build_session(&model_path) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("{e:#}")));
                        return;
                    }
                };
                if ready_tx.send(Ok(())).is_err() {
                    return;
                }
                while let Some(job) = rx.blocking_recv() {
                    let params = *worker_params.read().expect("photo-filter params poisoned");
                    let verdict =
                        worker::score_one(&mut session, &prompts, params, &job.file_id, &job.bytes);
                    let _ = job.reply.send(verdict);
                }
            })
            .context("spawning photo-filter worker thread")?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Arc::new(PhotoFilter { params, tx })),
            Ok(Err(e)) => Err(anyhow::anyhow!("loading photo-filter model {model_label}: {e}")),
            Err(_) => Err(anyhow::anyhow!(
                "photo-filter worker exited before loading {model_label}"
            )),
        }
    }
}

#[cfg(feature = "photo-filter")]
mod worker {
    use super::{accept_open, blur, embeddings::PromptEmbeddings, imageops, preprocess, score, Params};
    use crate::wyoming::protocol::PhotoScore;
    use anyhow::{Context, Result};
    use ort::session::Session;
    use ort::value::Tensor;

    /// Build the vision-encoder session on the worker thread: intra-op threads = 2,
    /// inter-op = 1 (small, latency-tolerant background work).
    pub(super) fn build_session(path: &std::path::Path) -> Result<Session> {
        let mut builder = Session::builder()
            .context("creating photo-filter ort session builder")?
            .with_intra_threads(2)
            .map_err(|e| anyhow::anyhow!("setting photo-filter intra-op threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| anyhow::anyhow!("setting photo-filter inter-op threads: {e}"))?;
        builder
            .commit_from_file(path)
            .with_context(|| format!("loading photo-filter vision model {}", path.display()))
    }

    /// Run the full three-stage pipeline for one photo. Fail-open on any decode /
    /// inference error (returns an `accepted` verdict). Logs the structured per-photo
    /// debug line the issue asks for.
    pub(super) fn score_one(
        session: &mut Session,
        prompts: &PromptEmbeddings,
        params: Params,
        file_id: &str,
        bytes: &[u8],
    ) -> PhotoScore {
        let (rgb, w, h) = match decode_rgb(bytes) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("photo filter {file_id}: decode failed, showing unfiltered: {e:#}");
                return accept_open();
            }
        };

        // Stage 1 — blur gate on a bounded-resolution grayscale copy.
        let (gw, gh) = imageops::fit_within(w, h, 640);
        let gray = if (gw, gh) == (w, h) {
            imageops::rgb_to_gray(&rgb, w, h)
        } else {
            let small = imageops::resize_rgb_bilinear(&rgb, w, h, gw, gh);
            imageops::rgb_to_gray(&small, gw, gh)
        };
        let variance = blur::laplacian_variance(&gray, gw, gh);
        if variance < params.blur_threshold {
            log::debug!(
                "photo filter {file_id}: laplacian_variance={variance:.1} \
                 keep_probability=0.000 accepted=false (blur gate)"
            );
            return PhotoScore {
                accepted: false,
                laplacian_variance: variance,
                keep_probability: 0.0,
            };
        }

        // Stage 2 — CLIP preprocess; drop the decoded image before inference.
        let tensor = preprocess::preprocess_rgb(&rgb, w, h);
        drop(rgb);

        // Stage 3 — vision encoder + prompt scoring.
        let embedding = match infer(session, &tensor) {
            Ok(e) => e,
            Err(e) => {
                log::warn!("photo filter {file_id}: inference failed, showing unfiltered: {e:#}");
                return accept_open();
            }
        };
        let keep = score::keep_probability(&embedding, prompts, params.logit_scale);
        let accepted = keep >= params.keep_threshold;
        log::debug!(
            "photo filter {file_id}: laplacian_variance={variance:.1} \
             keep_probability={keep:.3} accepted={accepted}"
        );
        PhotoScore {
            accepted,
            laplacian_variance: variance,
            keep_probability: keep,
        }
    }

    fn decode_rgb(bytes: &[u8]) -> Result<(Vec<u8>, usize, usize)> {
        let img = image::load_from_memory(bytes).context("decoding photo bytes")?;
        let rgb = img.to_rgb8();
        let (w, h) = (rgb.width() as usize, rgb.height() as usize);
        Ok((rgb.into_raw(), w, h))
    }

    /// Run the vision encoder and return its (not-yet-normalized) embedding vector. The
    /// input/output tensor names are read from the model rather than hard-coded, so the
    /// exact MobileCLIP2-S0 export names don't need to be known here.
    fn infer(session: &mut Session, tensor: &[f32]) -> Result<Vec<f32>> {
        let size = preprocess::INPUT_SIZE;
        let input = Tensor::from_array(([1_usize, 3, size, size], tensor.to_vec()))
            .context("building vision input tensor")?;
        let input_name = session
            .inputs()
            .first()
            .context("vision model has no inputs")?
            .name()
            .to_string();
        let output_name = session
            .outputs()
            .first()
            .context("vision model has no outputs")?
            .name()
            .to_string();
        let outputs = session
            .run(ort::inputs![input_name => input])
            .context("running vision encoder")?;
        let (_shape, data) = outputs[output_name.as_str()].try_extract_tensor::<f32>()?;
        Ok(data.to_vec())
    }
}
