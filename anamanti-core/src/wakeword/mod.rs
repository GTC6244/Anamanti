//! Custom wake words: a household records takes of its own phrase on a display, and
//! the Core trains an openWakeWord classifier for it and serves it back to every
//! display (`plans/WakeWordTrainingPlan.md`).
//!
//! [`Studio`] is the service: it answers the displays' `anamanti-wakeword` control
//! requests, runs one training job at a time on a background worker (resuming an
//! interrupted one after a restart), and pushes progress and the household's
//! chosen wake word over the persistent `role="wakeword"` channel.

pub mod augment;
pub mod eval;
pub mod features;
pub mod job;
pub mod negatives_download;
pub mod onnx_export;
pub mod phrase;
pub mod store;
pub mod synth;
pub mod train;
pub mod windows;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::notify::{ChannelRegistry, Notification, NotificationService};
use crate::wyoming::protocol::{types, WyomingEvent};
use job::{JobConfig, Progress, Reporter};
use store::{ActiveModel, JobState, Store, UploadKind};
use synth::{PiperSynth, Synth};

/// How the studio is set up (`wakeword` block of `anamanti.json`).
#[derive(Debug, Clone)]
pub struct StudioConfig {
    pub data_dir: PathBuf,
    /// The training Piper: address and multi-speaker voice.
    pub studio_tts: Option<(SocketAddr, String)>,
    /// The live Piper, used for previews and as the fallback voice.
    pub live_tts: SocketAddr,
    pub job: JobConfig,
}

/// Biggest upload accepted in one frame (a take is ~80 KB; recordings come in 1 MiB
/// chunks).
const MAX_UPLOAD_BYTES: usize = 2 * 1024 * 1024;

/// Progress pushes are at most this frequent.
const PROGRESS_EVERY: Duration = Duration::from_secs(2);

struct Running {
    id: String,
    cancel: Arc<AtomicBool>,
}

/// The optional download's live status, for the admin console.
#[derive(Default)]
struct ExtraStatus {
    running: bool,
    progress: f32,
    error: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
}

pub struct Studio {
    store: Store,
    cfg: StudioConfig,
    channels: ChannelRegistry<()>,
    /// Serializes every read-modify-write of a project or the studio state.
    edit: Mutex<()>,
    running: Mutex<Option<Running>>,
    queue: mpsc::UnboundedSender<(String, bool)>,
    notify: Option<Arc<NotificationService>>,
    extra: negatives_download::ExtraData,
    extra_status: Arc<Mutex<ExtraStatus>>,
}

impl Studio {
    /// Open the store, requeue any job a restart interrupted, and start the worker.
    pub fn start(cfg: StudioConfig, notify: Option<Arc<NotificationService>>) -> Result<Arc<Self>> {
        let store = Store::open(&cfg.data_dir).context("opening the wake-word studio")?;
        let (tx, rx) = mpsc::unbounded_channel();
        let extra = negatives_download::ExtraData::new(&store.cache_dir());
        let studio = Arc::new(Self {
            extra,
            extra_status: Arc::default(),
            store,
            cfg,
            channels: ChannelRegistry::default(),
            edit: Mutex::new(()),
            running: Mutex::new(None),
            queue: tx,
            notify,
        });
        for p in studio.store.list()? {
            if p.state.is_active() {
                log::info!("wake-word studio: resuming training of {:?}", p.phrase);
                let _ = studio.queue.send((p.id, true));
            }
        }
        tokio::spawn(Self::worker(studio.clone(), rx));
        Ok(studio)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    // ------------------------------------------------------------ push channel

    /// Register a display's wake-word channel; it is told the current wake word now.
    pub fn register(&self) -> (u64, mpsc::UnboundedReceiver<WyomingEvent>) {
        self.channels.register((), Some(self.active_frame()))
    }

    pub fn deregister(&self, conn_id: u64) {
        self.channels.deregister(conn_id);
    }

    /// The household's wake word as a push frame.
    pub fn active_frame(&self) -> WyomingEvent {
        let active = self.store.studio().active;
        let data = match active.and_then(|a| self.store.model_meta(&a.id, a.version).ok()) {
            Some(m) => json!({
                "id": m.id, "phrase": m.phrase, "version": m.version, "sha256": m.sha256,
                "threshold": m.threshold, "active_threshold": m.active_threshold, "bytes": m.bytes,
            }),
            None => json!({ "id": null }),
        };
        WyomingEvent::with_data(types::WAKEWORD_ACTIVE, data)
    }

    fn push_progress(&self, p: &store::Project) {
        self.channels.broadcast(&WyomingEvent::with_data(
            types::WAKEWORD_PROGRESS,
            json!({
                "project_id": p.id, "state": p.state, "stage": p.stage,
                "progress": p.progress, "message": p.error.clone().unwrap_or_default(),
            }),
        ));
    }

    // ------------------------------------------------------------ worker

    async fn worker(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<(String, bool)>) {
        while let Some((id, resume)) = rx.recv().await {
            // Skip a job cancelled (or deleted) while it waited.
            match self.store.load(&id) {
                Ok(p) if resume || p.state == JobState::Queued => {}
                _ => continue,
            }
            let cancel = Arc::new(AtomicBool::new(false));
            *self.running.lock().unwrap() = Some(Running {
                id: id.clone(),
                cancel: cancel.clone(),
            });
            let result = self.run_one(&id, resume, cancel).await;
            *self.running.lock().unwrap() = None;
            let _g = self.edit.lock().unwrap();
            let Ok(mut p) = self.store.load(&id) else {
                continue; // deleted while training
            };
            match result {
                Ok(meta) => {
                    p.state = JobState::Ready;
                    p.stage = "Ready".into();
                    p.progress = 1.0;
                    p.error = None;
                    p.model_version = meta.version;
                    p.metrics = Some(meta.metrics.clone());
                    // The household's word follows its latest training.
                    let mut studio = self.store.studio();
                    if studio.active.as_ref().is_some_and(|a| a.id == id) {
                        studio.active = Some(ActiveModel {
                            id: id.clone(),
                            version: meta.version,
                        });
                        let _ = self.store.save_studio(&studio);
                    }
                    if let Some(n) = &self.notify {
                        n.notify(&Notification {
                            id: format!("wakeword-{}-v{}", meta.id, meta.version),
                            priority: "info".into(),
                            title: "Your wake word is ready".into(),
                            body: format!(
                                "\"{}\" is trained. Open Settings to test it.",
                                meta.phrase
                            ),
                        });
                    }
                    log::info!(
                        "wake-word studio: {:?} v{} ready (threshold {:.2}, quality {:?})",
                        meta.phrase,
                        meta.version,
                        meta.threshold,
                        meta.metrics.quality
                    );
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("cancelled") {
                        p.state = JobState::Cancelled;
                        p.error = None;
                    } else {
                        log::warn!("wake-word studio: training {:?} failed: {msg}", p.phrase);
                        p.state = JobState::Failed;
                        p.error = Some(msg);
                    }
                    p.progress = 0.0;
                }
            }
            let _ = self.store.save(&p);
            self.push_progress(&p);
            if p.state == JobState::Ready {
                self.channels.broadcast(&self.active_frame());
            }
        }
    }

    async fn run_one(
        self: &Arc<Self>,
        id: &str,
        resume: bool,
        cancel: Arc<AtomicBool>,
    ) -> Result<store::ModelMeta> {
        let synth = PiperSynth::pick(self.cfg.studio_tts.clone(), self.cfg.live_tts).await;
        let me = self.clone();
        let id_owned = id.to_string();
        let last = Mutex::new(Instant::now() - PROGRESS_EVERY);
        let reporter: Reporter = Arc::new(move |pr: Progress| {
            let mut l = last.lock().unwrap();
            if l.elapsed() < PROGRESS_EVERY {
                return;
            }
            *l = Instant::now();
            let _g = me.edit.lock().unwrap();
            if let Ok(mut p) = me.store.load(&id_owned) {
                p.state = pr.state;
                p.stage = pr.message;
                p.progress = pr.fraction;
                let _ = me.store.save(&p);
                me.push_progress(&p);
            }
        });
        let mut cfg = self.cfg.job.clone();
        cfg.train.seed = self.store.load(id)?.seed;
        if self.extra.ready() {
            cfg.extra_negatives = Some(self.extra.slice_path());
            cfg.validation_negatives = Some(self.extra.validation_path());
        }
        job::run(&self.store, id, &synth, &cfg, resume, cancel, reporter).await
    }

    // ------------------------------------------------------------ actions

    /// Answer one `anamanti-wakeword` request.
    pub async fn handle(&self, req: &WyomingEvent) -> WyomingEvent {
        let action = req.wakeword_action().unwrap_or("").to_string();
        match self.dispatch(&action, req).await {
            Ok((fields, payload)) => {
                WyomingEvent::wakeword_result(&action, true, "", fields, payload)
            }
            Err(e) => {
                WyomingEvent::wakeword_result(&action, false, format!("{e:#}"), json!({}), None)
            }
        }
    }

    async fn dispatch(&self, action: &str, req: &WyomingEvent) -> Result<(Value, Option<Vec<u8>>)> {
        let d = &req.data;
        let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let n = |k: &str| d.get(k).and_then(Value::as_u64).unwrap_or(0) as usize;
        Ok(match action {
            "check_phrase" => (
                serde_json::to_value(phrase::check_phrase(&s("phrase")))?,
                None,
            ),
            "preview" => {
                let text = format!("{}.", phrase::normalize(&s("phrase")));
                ensure!(text.len() > 1, "Type a wake word first.");
                let synth = PiperSynth {
                    addr: self.cfg.live_tts,
                    voice: None,
                    variety: synth::Variety::Low,
                };
                let pcm = synth.say(&text, None).await?;
                let bytes: Vec<u8> = pcm
                    .iter()
                    .flat_map(|v| (v.clamp(-32768.0, 32767.0) as i16).to_le_bytes())
                    .collect();
                (json!({ "rate": 16_000, "samples": pcm.len() }), Some(bytes))
            }
            "create" => {
                let check = phrase::check_phrase(&s("phrase"));
                ensure!(check.ok, "{}", check.warnings.join(" "));
                let seed = crate::clock::now_millis() as u64 ^ rand::random::<u64>();
                let _g = self.edit.lock().unwrap();
                let p = self.store.create(&check.phrase, &check.slug, seed)?;
                (project_json(&p), None)
            }
            "upload" => {
                let payload = req.payload.as_deref().unwrap_or_default();
                ensure!(!payload.is_empty(), "That recording was empty.");
                ensure!(
                    payload.len() <= MAX_UPLOAD_BYTES,
                    "That recording is too big to send at once."
                );
                let kind = UploadKind::parse(&s("kind"))?;
                let pcm = store::pcm_from_bytes(payload);
                let _g = self.edit.lock().unwrap();
                let p = self.store.put_audio(
                    &s("project_id"),
                    kind,
                    &s("person"),
                    n("index"),
                    n("seq"),
                    &pcm,
                )?;
                (project_json(&p), None)
            }
            "delete_take" => {
                let _g = self.edit.lock().unwrap();
                let p = self
                    .store
                    .delete_take(&s("project_id"), &s("person"), n("index"))?;
                (project_json(&p), None)
            }
            "train" => (project_json(&self.train(&s("project_id"))?), None),
            "cancel" => (project_json(&self.cancel(&s("project_id"))?), None),
            "status" => {
                let id = s("project_id");
                let projects: Vec<Value> = if id.is_empty() {
                    self.store.list()?.iter().map(project_json).collect()
                } else {
                    vec![project_json(&self.store.load(&id)?)]
                };
                (json!({ "projects": projects }), None)
            }
            "list_models" => {
                let models = self.store.models()?;
                (
                    json!({ "active": self.store.studio().active, "models": models }),
                    None,
                )
            }
            "get_model" => {
                let id = s("id");
                let version = n("version") as u32;
                let meta = self.store.model_meta(&id, version)?;
                let bytes = self.store.model_bytes(&id, version)?;
                (serde_json::to_value(meta)?, Some(bytes))
            }
            "activate" => {
                let id = d.get("id").and_then(Value::as_str).map(str::to_string);
                self.activate(id.as_deref())?;
                (json!({ "active": self.store.studio().active }), None)
            }
            "delete" => {
                self.delete(&s("project_id"))?;
                (json!({}), None)
            }
            other => bail!("unknown wake-word action {other:?}"),
        })
    }

    /// Queue a project for (re)training.
    pub fn train(&self, id: &str) -> Result<store::Project> {
        let _g = self.edit.lock().unwrap();
        let mut p = self.store.load(id)?;
        ensure!(!p.state.is_active(), "This wake word is already training.");
        ensure!(
            p.counts.total_takes() >= 3,
            "Record at least a few takes of the wake word first."
        );
        p.state = JobState::Queued;
        p.stage = "Waiting to start".into();
        p.progress = 0.0;
        p.error = None;
        self.store.save(&p)?;
        self.queue
            .send((p.id.clone(), false))
            .context("the training worker stopped")?;
        self.push_progress(&p);
        Ok(p)
    }

    /// Stop a queued or running job.
    pub fn cancel(&self, id: &str) -> Result<store::Project> {
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            if r.id == id {
                r.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let _g = self.edit.lock().unwrap();
        let mut p = self.store.load(id)?;
        if p.state == JobState::Queued {
            // The worker skips it when it comes up.
            p.state = JobState::Cancelled;
            self.store.save(&p)?;
        }
        Ok(p)
    }

    /// Make `id`'s newest model the household's wake word (`None` = built-in).
    pub fn activate(&self, id: Option<&str>) -> Result<()> {
        let _g = self.edit.lock().unwrap();
        let mut studio = self.store.studio();
        studio.active = match id {
            None => None,
            Some(id) => {
                let p = self.store.load(id)?;
                ensure!(
                    p.model_version > 0,
                    "That wake word hasn't finished training yet."
                );
                Some(ActiveModel {
                    id: p.id,
                    version: p.model_version,
                })
            }
        };
        self.store.save_studio(&studio)?;
        drop(_g);
        self.channels.broadcast(&self.active_frame());
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let was_active = self.store.studio().active.is_some_and(|a| a.id == id);
        let _ = self.cancel(id);
        {
            let _g = self.edit.lock().unwrap();
            self.store.delete(id)?;
        }
        if was_active {
            self.channels.broadcast(&self.active_frame());
        }
        Ok(())
    }

    /// Start (or resume) the optional download. `accepted` confirms the household
    /// agreed to its non-commercial licence; it is remembered.
    pub fn start_extra_download(self: &Arc<Self>, accepted: bool) -> Result<()> {
        {
            let _g = self.edit.lock().unwrap();
            let mut studio = self.store.studio();
            ensure!(
                accepted || studio.extra_data_accepted,
                "Accept the licence ({}) first.",
                negatives_download::LICENSE
            );
            studio.extra_data_accepted = true;
            self.store.save_studio(&studio)?;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut st = self.extra_status.lock().unwrap();
            ensure!(!st.running, "The download is already running.");
            *st = ExtraStatus {
                running: true,
                progress: 0.0,
                error: None,
                cancel: Some(cancel.clone()),
            };
        }
        let me = self.clone();
        tokio::spawn(async move {
            let status = me.extra_status.clone();
            let report = move |p: f32| status.lock().unwrap().progress = p;
            let result = me.extra.download(&cancel, &report).await;
            let mut st = me.extra_status.lock().unwrap();
            st.running = false;
            st.cancel = None;
            if let Err(e) = result {
                let msg = format!("{e:#}");
                if !msg.contains("cancelled") {
                    log::warn!("wake-word extra data download failed: {msg}");
                    st.error = Some(msg);
                }
            }
        });
        Ok(())
    }

    pub fn cancel_extra_download(&self) {
        if let Some(c) = self.extra_status.lock().unwrap().cancel.as_ref() {
            c.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn delete_extra_data(&self) -> Result<()> {
        ensure!(
            !self.extra_status.lock().unwrap().running,
            "Stop the download first."
        );
        self.extra.delete()
    }

    /// The admin console's view: every project and the active choice.
    pub fn status_json(&self) -> Value {
        let projects: Vec<Value> = self
            .store
            .list()
            .unwrap_or_default()
            .iter()
            .map(project_json)
            .collect();
        let extra = {
            let st = self.extra_status.lock().unwrap();
            json!({
                "ready": self.extra.ready(),
                "running": st.running,
                "progress": st.progress,
                "error": st.error,
                "accepted": self.store.studio().extra_data_accepted,
                "bytes_on_disk": self.extra.bytes_on_disk(),
                "total_bytes": negatives_download::ExtraData::total_bytes(),
                "license": negatives_download::LICENSE,
            })
        };
        json!({
            "projects": projects,
            "active": self.store.studio().active,
            "displays": self.channels.len(),
            "studio_voice": self.cfg.studio_tts.as_ref().map(|(a, v)| json!({ "addr": a.to_string(), "voice": v })),
            "extra_data": extra,
        })
    }
}

/// A project as sent to displays and the admin page.
fn project_json(p: &store::Project) -> Value {
    json!({
        "id": p.id, "phrase": p.phrase, "state": p.state, "stage": p.stage,
        "progress": p.progress, "error": p.error, "counts": p.counts,
        "model_version": p.model_version, "metrics": p.metrics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn studio(name: &str) -> Arc<Studio> {
        let dir = std::env::temp_dir().join(format!(
            "ww-studio-{name}-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        Studio::start(
            StudioConfig {
                data_dir: dir,
                studio_tts: None,
                live_tts: "127.0.0.1:9".parse().unwrap(),
                job: JobConfig::default(),
            },
            None,
        )
        .unwrap()
    }

    fn req(action: &str, fields: Value, payload: Option<Vec<u8>>) -> WyomingEvent {
        WyomingEvent::wakeword_request(action, fields, payload)
    }

    #[tokio::test]
    async fn a_display_creates_a_project_and_uploads_takes() {
        let s = studio("flow");
        let check = s
            .handle(&req(
                "check_phrase",
                json!({ "phrase": "okay brutus" }),
                None,
            ))
            .await;
        assert_eq!(check.data["ok"], true);
        assert_eq!(check.data["phrase"], "Okay Brutus");

        let created = s
            .handle(&req("create", json!({ "phrase": "okay brutus" }), None))
            .await;
        let id = created.data["id"].as_str().unwrap().to_string();
        let take: Vec<u8> = vec![0u8; 16_000 * 2];
        let up = s
            .handle(&req(
                "upload",
                json!({ "project_id": id, "kind": "positive", "person": "Ana", "index": 0 }),
                Some(take),
            ))
            .await;
        assert_eq!(up.data["ok"], true, "{}", up.data);
        assert_eq!(up.data["counts"]["takes"]["ana"], 1);

        // Too few takes to train.
        let t = s
            .handle(&req("train", json!({ "project_id": id }), None))
            .await;
        assert_eq!(t.data["ok"], false);
        assert!(t.data["message"].as_str().unwrap().contains("takes"));

        let status = s.handle(&req("status", json!({}), None)).await;
        assert_eq!(status.data["projects"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn bad_requests_get_a_plain_answer() {
        let s = studio("bad");
        let r = s
            .handle(&req(
                "upload",
                json!({ "project_id": "../x", "kind": "positive" }),
                Some(vec![0, 0]),
            ))
            .await;
        assert_eq!(r.data["ok"], false);
        let r = s.handle(&req("nope", json!({}), None)).await;
        assert_eq!(r.data["ok"], false);
        let r = s
            .handle(&req("activate", json!({ "id": "missing-000000" }), None))
            .await;
        assert_eq!(r.data["ok"], false);
    }

    #[tokio::test]
    async fn a_new_display_channel_hears_the_current_wake_word() {
        let s = studio("push");
        let (_, mut rx) = s.register();
        let first = rx.recv().await.unwrap();
        assert_eq!(first.event_type, types::WAKEWORD_ACTIVE);
        assert!(first.data["id"].is_null());
        // Back to built-in is announced too.
        s.activate(None).unwrap();
        assert_eq!(rx.recv().await.unwrap().event_type, types::WAKEWORD_ACTIVE);
    }
}
