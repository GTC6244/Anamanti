//! Engine orchestration: wires capture -> ring buffer -> resample -> wake-word
//! inference on a single low-overhead background thread, and (Phase 3) drives a
//! Wyoming turn when the wake word fires (Plan.MD §3, Phases 2–3;
//! architecture.md §2.1, §4).
//!
//! One dedicated thread owns the `cpal` stream (which is `!Send` on some
//! backends) and runs the inference loop. The real-time audio callback only
//! feeds the ring buffer; all model work happens here, off that hot path.
//!
//! Phase 3 adds the network side without touching that thread's `!Send`
//! constraint: [`net::Network`] owns a small tokio runtime, and the inference
//! loop hands it wake-word triggers and (while a turn is active) resampled PCM
//! over channels. Wake-word scoring keeps running during a turn (full-duplex);
//! the engine just raises the confidence bar while a turn is active to suppress
//! self-triggers (the AEC-interim mitigation, Plan.MD §4).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use ringbuf::traits::{Consumer, Observer};

use crate::frb_generated::StreamSink;

use crate::api::engine::{WakeWordConfig, WakeWordEvent};
use crate::audio::capture::{self, start_capture};
use crate::audio::playback::start_playback;
use crate::audio::resample::Resampler;
use crate::audio::ring_buffer::new_audio_ring;
use crate::audio::TARGET_SAMPLE_RATE;
use crate::wakeword::{WakeWordDetector, WakeWordModelPaths};

pub(crate) mod alarm;
pub(crate) mod dnd;
mod gate;
mod mic_pause;
pub(crate) mod mic_state;
mod net;
pub mod sample_recorder;
pub(crate) mod timer;
pub mod wake_trace;
use gate::DetectionGate;
use mic_pause::{Capture, MicPause, Step, MAX_RESUME_FAILURES};
use mic_state::MicWatch;
use net::{Network, WakeSource};
use wake_trace::TraceWindow;

/// Ring capacity in samples (~2 s at 48 kHz; ≈192 KB of `i16`). Absorbs
/// inference-thread scheduling jitter while staying tiny in the RAM budget.
const RING_CAPACITY_SAMPLES: usize = 96_000;

/// How many samples to drain from the ring per loop iteration.
const DRAIN_CHUNK: usize = 4096;

/// Idle poll interval when the ring is momentarily empty.
const IDLE_POLL: Duration = Duration::from_millis(10);

/// Emit an audio-level event this often (in drained blocks). Kept small so the
/// device's mic-level stream is fine-grained enough to drive the UI meter *and* the
/// Dart-side local end-of-speech cue (which flips to "processing" the instant the
/// user stops talking, without waiting on the Mac's VAD + transcript round trip).
const LEVEL_EVERY_N_BLOCKS: u32 = 2;

/// Emit the `wake-word diag: rms=… peak_score=…` logcat line this often. Coarser
/// than the level-event cadence so the finer level stream doesn't flood logs.
const DIAG_LOG_EVERY_N_BLOCKS: u32 = 10;

/// Default number of consecutive per-block scores smoothed before a detection can
/// fire when the config leaves `smoothing_window` at 0 (VACA-style smoothing,
/// WakeWordDetection.md §4.1). Trades a little latency for fewer single-frame false
/// triggers; the settings screen can lower it (to 1) or raise it for on-device A/B
/// tuning.
const DEFAULT_SMOOTH_WINDOW: usize = 2;

/// Minimum gap between two detections so one utterance fires exactly once
/// (WakeWordDetection.md §4.1).
const DETECTION_COOLDOWN: Duration = Duration::from_millis(1500);

/// Camera proximity capture geometry (Android). A tiny luma frame a few times a
/// second is ample for frame-motion presence sensing and keeps the ISP + JNI cost
/// negligible in the 1 GB budget (Plan.MD §5). The Kotlin shim snaps the width/height
/// to the nearest camera-supported size.
#[cfg(target_os = "android")]
const PROXIMITY_WIDTH: i32 = 176;
#[cfg(target_os = "android")]
const PROXIMITY_HEIGHT: i32 = 144;
#[cfg(target_os = "android")]
const PROXIMITY_FPS: i32 = 5;

/// Scores at or above this are logged for live tuning even when they don't fire.
/// Kept well below any usable threshold so the logcat trace shows the confidence
/// climbing toward the wake word without flooding (one line per drained block).
const SCORE_LOG_FLOOR: f32 = 0.05;

/// Upper bound (dB) on the software capture gain applied to the resampled mic
/// signal. Caps how much a quiet far-field mic can be boosted in-app; beyond this
/// the boosted signal is mostly amplified noise and clipping.
const MAX_CAPTURE_GAIN_DB: f32 = 36.0;

struct EngineHandle {
    running: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    /// This engine run's id (never 0), so a touch request is served only by the engine
    /// it was made to ([`request_touch_turn`]).
    generation: u64,
}

static ENGINE: OnceLock<Mutex<Option<EngineHandle>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<EngineHandle>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

/// Live-tunable capture gain (dB), idle wake-word threshold and active (in-turn)
/// threshold, stored as `f32` bits so Settings / the audio-diagnostics screen can
/// adjust them on the running engine **without a restart** (`update_tuning`, exposed
/// to Dart as `update_diagnostics_tuning`). The run loop re-reads them each audio
/// block and re-seeds them from the [`WakeWordConfig`] every time the engine starts,
/// so a persisted settings value always wins on the next launch.
static TUNE_GAIN_DB: AtomicU32 = AtomicU32::new(0);
static TUNE_THRESHOLD: AtomicU32 = AtomicU32::new(0);
static TUNE_ACTIVE_THRESHOLD: AtomicU32 = AtomicU32::new(0);

fn set_tuning(gain_db: f32, threshold: f32, active_threshold: f32) {
    TUNE_GAIN_DB.store(gain_db.to_bits(), Ordering::Relaxed);
    TUNE_THRESHOLD.store(threshold.to_bits(), Ordering::Relaxed);
    TUNE_ACTIVE_THRESHOLD.store(active_threshold.to_bits(), Ordering::Relaxed);
}

/// `(gain_db, idle_threshold, active_threshold)` as last set.
fn load_tuning() -> (f32, f32, f32) {
    (
        f32::from_bits(TUNE_GAIN_DB.load(Ordering::Relaxed)),
        f32::from_bits(TUNE_THRESHOLD.load(Ordering::Relaxed)),
        f32::from_bits(TUNE_ACTIVE_THRESHOLD.load(Ordering::Relaxed)),
    )
}

/// Live-adjust the capture gain (dB), the idle detection threshold and the active
/// (in-turn) threshold on the running engine without restarting it. Clamped to sane
/// ranges. The values are re-seeded from config on the next engine start.
pub fn update_tuning(gain_db: f32, threshold: f32, active_threshold: f32) {
    set_tuning(
        gain_db.clamp(0.0, MAX_CAPTURE_GAIN_DB),
        threshold.clamp(0.0, 1.0),
        active_threshold.clamp(0.0, 1.0),
    );
}

/// The display context — what the device is currently showing (e.g. the recipe screen's
/// tab + scroll state) — that each turn stamps in the `screen` block of its
/// `audio-start`. A general, per-screen concept: any screen wanting voice control sets
/// its own context here (recipe today; music / weather / photos later), the value being
/// the JSON `screen` block (`{kind, <kind>:{...}}`). The UI layer sets it via a
/// screen-specific FRB call (e.g. `api::engine::set_recipe_context`); a starting turn
/// reads it in `net::run_turn_task`. `None` when the display is idle. Held globally (not
/// on the engine handle) so it survives across turns and engine restarts while a screen
/// stays up.
static DISPLAY_CONTEXT: OnceLock<Mutex<Option<serde_json::Value>>> = OnceLock::new();

fn display_slot() -> &'static Mutex<Option<serde_json::Value>> {
    DISPLAY_CONTEXT.get_or_init(|| Mutex::new(None))
}

/// Set (or clear, with `None`) the display context stamped on subsequent turns'
/// `audio-start` frames. Called from the FRB layer whenever a screen with voice control
/// opens/closes or its state changes.
pub fn set_display_context(screen: Option<serde_json::Value>) {
    *display_slot().lock().unwrap() = screen;
}

/// The current display context to stamp on a starting turn's `audio-start`, or `None`
/// when the display is idle.
pub fn display_context() -> Option<serde_json::Value> {
    display_slot().lock().unwrap().clone()
}

/// This display's stable `device_id` (the id it announces in its `anamanti-hello`
/// frames), stamped on every turn's `audio-start` and every `anamanti-music-control` so the
/// Core knows which display asked — e.g. to show music full screen on the display a play
/// request came from (`plans/MusicDisplayStylePlan.md`). Recorded whenever a persistent
/// push channel starts (they are all handed the id); empty until then.
static DEVICE_ID: OnceLock<Mutex<String>> = OnceLock::new();

fn device_id_slot() -> &'static Mutex<String> {
    DEVICE_ID.get_or_init(|| Mutex::new(String::new()))
}

/// Record this display's `device_id` (blank ids are ignored, keeping the last good one).
pub fn set_device_id(device_id: &str) {
    let id = device_id.trim();
    if !id.is_empty() {
        *device_id_slot().lock().unwrap() = id.to_string();
    }
}

/// This display's `device_id`, or `""` before any push channel has started.
pub fn device_id() -> String {
    device_id_slot().lock().unwrap().clone()
}

/// The font-scaling context — whether a resizable text surface is on screen and the
/// current global font scale — stamped as the `screen.font` sibling of every turn's
/// `audio-start` (orthogonal to the foreground widget, exactly like `screen.timers`).
/// Lets the orchestrator resolve "increase font" / "decrease font" only when there is
/// something to resize, and report when it is already at the max/min. The UI sets it via
/// `api::engine::set_font_context`; held globally so it survives across turns and restarts.
static FONT_CONTEXT: OnceLock<Mutex<Option<serde_json::Value>>> = OnceLock::new();

fn font_slot() -> &'static Mutex<Option<serde_json::Value>> {
    FONT_CONTEXT.get_or_init(|| Mutex::new(None))
}

/// Set (or clear, with `None`) the font context stamped on subsequent turns'
/// `audio-start` frames. Called from the FRB layer whenever the global font scale changes
/// or a resizable surface opens/closes.
pub fn set_font_context(font: Option<serde_json::Value>) {
    *font_slot().lock().unwrap() = font;
}

/// The current font context to stamp on a starting turn's `audio-start`, or `None` when
/// it has never been set.
pub fn font_context() -> Option<serde_json::Value> {
    font_slot().lock().unwrap().clone()
}

/// The running engine's shared speaker [`PlaybackSink`], published so UI actions
/// *other* than a voice turn can play audio through the one existing output path
/// (no second audio stack — the locked decision). Today that's the People screen's
/// "play" button replaying a person's stored voice clips. `None` while the engine
/// isn't running or audio output was unavailable at start; set when playback opens in
/// [`run_loop`] and cleared on teardown so a stale sink is never handed out.
static PLAYBACK: OnceLock<Mutex<Option<Arc<crate::audio::playback::PlaybackSink>>>> =
    OnceLock::new();

fn playback_slot() -> &'static Mutex<Option<Arc<crate::audio::playback::PlaybackSink>>> {
    PLAYBACK.get_or_init(|| Mutex::new(None))
}

fn set_playback_sink(sink: Option<Arc<crate::audio::playback::PlaybackSink>>) {
    *playback_slot().lock().unwrap() = sink;
}

/// The running engine's playback sink, or `None` when no engine / no audio output is
/// available. Callers submit mono `i16` PCM via [`PlaybackSink::submit_pcm`].
pub fn playback_sink() -> Option<Arc<crate::audio::playback::PlaybackSink>> {
    playback_slot().lock().unwrap().clone()
}

/// While set (the wake-word wizard's Test step), a detection starts no turn, so a
/// household can say its new wake word over and over and watch the score.
static WAKE_TEST: AtomicBool = AtomicBool::new(false);

pub fn set_wake_test_mode(on: bool) {
    WAKE_TEST.store(on, Ordering::Relaxed);
}

/// Whether the wake word is listening (issue #206). The display switches it off per its
/// "Wake word" setting (off / during meetings / during sleep hours) or when the mic is
/// muted; while off the engine skips wake-word inference entirely (no `tract` passes,
/// saving CPU on the 1 GB device) but keeps capturing, so a touch-started turn streams
/// at once. Global, so it survives engine restarts; on by default.
static WAKE_LISTEN: AtomicBool = AtomicBool::new(true);

pub fn set_wake_listening(on: bool) {
    WAKE_LISTEN.store(on, Ordering::Relaxed);
}

/// Whether the display has the wake word listening right now ([`WAKE_LISTEN`]). Read
/// when a follow-up would reopen the mic (`net::follow_up_allowed`).
pub(crate) fn wake_listening() -> bool {
    WAKE_LISTEN.load(Ordering::Relaxed)
}

/// Whether the display asks for the microphone to be closed (issue #206 follow-up: "In
/// the dark: turn screen and mic off"). Stronger than [`WAKE_LISTEN`]: capture itself
/// stops. The engine only obeys while idle ([`mic_pause::MicPause`]); a touch-to-talk
/// request reopens the mic before its turn starts. Global, so it survives engine
/// restarts; off by default.
static MIC_PAUSE: AtomicBool = AtomicBool::new(false);

pub fn set_mic_paused(on: bool) {
    MIC_PAUSE.store(on, Ordering::Relaxed);
}

/// A touch-to-talk request (issue #206) waiting for the engine loop, which starts the
/// turn exactly as a wake detection does (barging in if a reply is playing). Holds the
/// [`EngineHandle::generation`] of the engine it was made to (`0` = none), so a request
/// that engine never served (it stopped, or its loop exited on an error, in the same
/// instant) can never start a phantom turn on the *next* engine.
static TOUCH_TURN: AtomicU64 = AtomicU64::new(0);

/// The last engine generation handed out (the first run is `1`).
static ENGINE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Ask the running engine to start a turn as if the wake word had fired, stamped
/// `wake: "touch"`. Returns `false` (and requests nothing) when no engine is running,
/// so the UI can show the offline state at once instead of waiting.
pub fn request_touch_turn() -> bool {
    // Under the slot lock, so the engine checked is the one the request is tagged for.
    let slot = slot().lock().unwrap();
    match slot.as_ref() {
        Some(h) if h.running.load(Ordering::SeqCst) => {
            TOUCH_TURN.store(h.generation, Ordering::SeqCst);
            true
        }
        _ => false,
    }
}

/// The engine loop of run `generation` takes its pending touch request, if any. A
/// request tagged for another (older) run is left alone and never served.
fn take_touch_request(generation: u64) -> bool {
    TOUCH_TURN
        .compare_exchange(generation, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// A touch-to-stop-listening request (issue #206 follow-up) waiting for the engine loop,
/// which ends the turn in progress with no restart and no follow-up
/// ([`net::Network::stop_turn`]). Tagged with the engine generation exactly like
/// [`TOUCH_TURN`], so a stop never lands on the next engine run.
static STOP_LISTENING: AtomicU64 = AtomicU64::new(0);

/// Ask the running engine to end the turn in progress (the user tapped the listening
/// ring away). Returns `false` (and requests nothing) when no engine is running.
pub fn request_stop_listening() -> bool {
    // Under the slot lock, so the engine checked is the one the request is tagged for.
    let slot = slot().lock().unwrap();
    match slot.as_ref() {
        Some(h) if h.running.load(Ordering::SeqCst) => {
            STOP_LISTENING.store(h.generation, Ordering::SeqCst);
            true
        }
        _ => false,
    }
}

/// The engine loop of run `generation` takes its pending stop request, if any. A
/// request tagged for another (older) run is left alone and never served.
fn take_stop_request(generation: u64) -> bool {
    STOP_LISTENING
        .compare_exchange(generation, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// True while a wake-word engine thread is active.
pub fn is_running() -> bool {
    slot()
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|h| h.running.load(Ordering::SeqCst))
}

/// Stop the running engine (if any) and join its thread. Idempotent.
pub fn stop() {
    let handle = slot().lock().unwrap().take();
    // A touch request the stopped engine never served must not start a turn later.
    TOUCH_TURN.store(0, Ordering::SeqCst);
    STOP_LISTENING.store(0, Ordering::SeqCst);
    if let Some(mut h) = handle {
        h.running.store(false, Ordering::SeqCst);
        if let Some(join) = h.join.take() {
            let _ = join.join();
        }
    }
}

/// Start capture + wake-word scoring, streaming events to Dart via `sink`.
/// Replaces any engine already running.
pub fn start(config: WakeWordConfig, sink: StreamSink<WakeWordEvent>) -> Result<()> {
    stop();

    let running = Arc::new(AtomicBool::new(true));
    let loop_running = running.clone();
    let generation = ENGINE_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let join = thread::Builder::new()
        .name("wakeword-engine".to_string())
        .spawn(move || run_loop(config, sink, loop_running, generation))?;

    *slot().lock().unwrap() = Some(EngineHandle {
        running,
        join: Some(join),
        generation,
    });
    Ok(())
}

/// The engine thread body: owns the capture stream and inference state.
fn run_loop(
    config: WakeWordConfig,
    sink: StreamSink<WakeWordEvent>,
    running: Arc<AtomicBool>,
    generation: u64,
) {
    let (producer, mut consumer) = new_audio_ring(RING_CAPACITY_SAMPLES);

    // Capture source. The Kotlin `AudioRecord` bridge (Android, opt-in) reaches the
    // HAL's VOICE_RECOGNITION source + platform effects and reports its true rate;
    // `cpal` is the default and the only path off-Android. `capture_stream` holds the
    // `!Send` cpal stream alive on this thread (None in AudioRecord mode).
    #[cfg(target_os = "android")]
    let use_audiorecord = config.use_audiorecord;
    #[cfg(not(target_os = "android"))]
    let use_audiorecord = false;

    // Both `mut` and the initial assignment are only exercised on one platform each
    // (capture_stream is reassigned on the cpal/host path; precalibrated_rate only in
    // the Android AudioRecord `cfg` block), so the other build sees an unused `mut` /
    // dead initial write. The bindings are correct on both — silence the host-only lints.
    #[allow(unused_mut, unused_assignments)]
    let mut capture_stream: Option<capture::CaptureStream> = None;
    // Set in AudioRecord mode (device reports the true rate → skip cpal calibration).
    #[allow(unused_mut)]
    let mut precalibrated_rate: Option<u32> = None;
    let info: capture::CaptureInfo;

    if use_audiorecord {
        #[cfg(target_os = "android")]
        {
            crate::audio::mic_bridge::install_producer(producer);
            match crate::audio::mic_bridge::start(
                TARGET_SAMPLE_RATE as i32,
                config.mic_source as i32,
                config.platform_aec,
                config.platform_agc,
                config.platform_ns,
            ) {
                Ok(rate) => {
                    precalibrated_rate = Some(rate);
                    info = capture::CaptureInfo {
                        device_name: format!("AudioRecord(source={})", config.mic_source),
                        sample_rate: rate,
                        channels: 1,
                    };
                }
                Err(e) => {
                    crate::audio::mic_bridge::clear_producer();
                    log::error!("AudioRecord capture failed to start: {e:#}");
                    wake_trace::note("engine_error audiorecord_start_failed");
                    let _ = sink.add(WakeWordEvent::error(format!(
                        "failed to start AudioRecord capture: {e}"
                    )));
                    running.store(false, Ordering::SeqCst);
                    return;
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            // Unreachable: `use_audiorecord` is a compile-time `false` off-Android.
            let _ = producer;
            unreachable!("AudioRecord capture is Android-only");
        }
    } else {
        match start_capture(producer) {
            Ok(c) => {
                info = c.info.clone();
                capture_stream = Some(c);
            }
            Err(e) => {
                wake_trace::note("engine_error capture_start_failed");
                let _ = sink.add(WakeWordEvent::error(format!(
                    "failed to start audio capture: {e}"
                )));
                running.store(false, Ordering::SeqCst);
                return;
            }
        }
    }
    log::info!(
        "wake-word capture started on '{}' ({} Hz, {} ch)",
        info.device_name,
        info.sample_rate,
        info.channels
    );
    let _ = sink.add(WakeWordEvent::started(
        info.device_name.clone(),
        info.sample_rate,
        info.channels,
    ));

    // Camera proximity sensor (Android, opt-in): open the front camera and run the
    // frame-motion presence detector, which emits `Presence` events the UI uses to
    // brighten the idle screen on approach and dim it after a quiet spell (Plan.MD
    // §5). It's fully independent of the audio pipeline and degrades silently if the
    // camera can't be opened (permission denied, privacy shutter closed, no camera)
    // — capture, wake-word detection, and the Wyoming turn all run regardless.
    // The same frames also drive the camera-as-lux-sensor (`camera/ambient.rs`),
    // which emits `AmbientLight` events so the UI can dim the screen when the room's
    // lights go off.
    #[cfg(target_os = "android")]
    let camera_proximity = config.camera_proximity;
    #[cfg(target_os = "android")]
    if camera_proximity {
        match crate::camera::bridge::start(
            sink.clone(),
            config.proximity_motion_threshold,
            config.proximity_release_secs,
            config.night_dark_lux,
            PROXIMITY_WIDTH,
            PROXIMITY_HEIGHT,
            PROXIMITY_FPS,
        ) {
            Ok(()) => {
                let _ = sink.add(WakeWordEvent::status(
                    "camera proximity sensor started".to_string(),
                ));
            }
            Err(e) => {
                log::warn!("camera proximity unavailable: {e:#}");
                let _ = sink.add(WakeWordEvent::status(format!(
                    "camera proximity unavailable ({e}); screen brightness stays fixed"
                )));
            }
        }
    }

    // Load the wake-word model chain; on failure, degrade to capture-only so the
    // pipeline (capture -> ring -> resample) is still observable via levels.
    let paths = WakeWordModelPaths {
        melspec: config.melspec_model_path.clone().into(),
        embedding: config.embedding_model_path.clone().into(),
        wakeword: config.wakeword_model_path.clone().into(),
    };
    let mut detector = match WakeWordDetector::load(&paths) {
        Ok(d) => {
            log::info!(
                "wake-word model '{}' loaded from {}",
                config.model_name,
                paths.wakeword.display()
            );
            let _ = sink.add(WakeWordEvent::status(format!(
                "wake-word model '{}' loaded",
                config.model_name
            )));
            Some(d)
        }
        Err(e) => {
            log::warn!(
                "no wake-word model ({e}); running capture-only. paths: mel={} emb={} ww={}",
                paths.melspec.display(),
                paths.embedding.display(),
                paths.wakeword.display()
            );
            let _ = sink.add(WakeWordEvent::status(format!(
                "no wake-word model ({e}); running capture-only"
            )));
            None
        }
    };

    // Phase 5: speaker playback of returned TTS frames. The `!Send` cpal output
    // stream must live on this thread (like capture); the `Send` sink is handed to
    // the network layer. If no output device is available the turn still runs — it
    // just can't play audio — so degrade to `None`.
    // `start_playback()` can *panic* on Android: cpal's output-device query hits
    // the Java `AudioManager` via `ndk_context`, which isn't initialized when the
    // library is `dlopen`'d by Dart. Catch the unwind so a playback failure never
    // takes down the whole engine — wake-word detection and the Wyoming turn still
    // run; only the spoken reply is lost.
    let playback_buffer_secs = config.playback_buffer_secs;
    let playback_init = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        start_playback(playback_buffer_secs)
    }));
    let (playback_stream, playback_sink) = match playback_init {
        Ok(Ok((stream, sink_handle))) => {
            let _ = sink.add(WakeWordEvent::status(format!(
                "playback ready on '{}' ({} Hz, {} ch)",
                stream.info.device_name, stream.info.sample_rate, stream.info.channels
            )));
            let shared = Arc::new(sink_handle);
            // Publish the sink so non-turn UI (the People screen's clip "play" button)
            // can reuse this one output path.
            set_playback_sink(Some(shared.clone()));
            (Some(stream), Some(shared))
        }
        Ok(Err(e)) => {
            let _ = sink.add(WakeWordEvent::status(format!(
                "no audio output ({e}); replies won't be spoken"
            )));
            (None, None)
        }
        Err(_) => {
            let _ = sink.add(WakeWordEvent::status(
                "audio output unavailable (init panicked); replies won't be spoken".to_string(),
            ));
            (None, None)
        }
    };

    // Phase 3: the Wyoming turn bridge. If the runtime can't be built the engine
    // still runs wake-word detection (it just can't open a turn), so degrade to
    // `None` rather than failing the whole engine.
    let network = match Network::new(&config, sink.clone(), playback_sink) {
        Ok(n) => Some(n),
        Err(e) => {
            let _ = sink.add(WakeWordEvent::status(format!(
                "Wyoming networking unavailable ({e}); wake-word only"
            )));
            None
        }
    };

    // Idle detections use `threshold`; once a turn is active, require the higher
    // `active_threshold` (never below `threshold`) to curb self-triggering while
    // the device streams/speaks (AEC-interim mitigation, Plan.MD §4).
    // Both are seeds: the loop re-reads the live values (`load_tuning`) each block.
    let idle_threshold = config.threshold;
    let active_threshold = config.active_threshold.max(config.threshold);

    // Calibrate the *true* input sample rate before resampling. cpal's
    // `default_input_config()` reports the rate it asked AAudio for (48 kHz on the
    // Echo Show), but some Android HALs deliver the mono stream at a different
    // effective rate — here it arrives at half, so trusting cpal's number makes the
    // linear resampler emit audio at 2x speed / an octave high, which is
    // pitch/time-distorted enough that wake-word confidence collapses to ~0 even
    // though the mic is clearly capturing speech. Measuring the real throughput into
    // the ring and resampling from that is self-correcting across HAL quirks.
    // AudioRecord reports its true rate, so skip the cpal rate-calibration workaround.
    let mut input_rate = match precalibrated_rate {
        Some(rate) => rate,
        None => calibrate_input_rate(&mut consumer, info.sample_rate, &running),
    };
    if input_rate != info.sample_rate {
        let _ = sink.add(WakeWordEvent::status(format!(
            "input rate calibrated to {input_rate} Hz (device reported {})",
            info.sample_rate
        )));
    }
    let mut resampler = Resampler::new(input_rate, TARGET_SAMPLE_RATE);
    let mut scratch = vec![0i16; DRAIN_CHUNK];
    let mut in_f32: Vec<f32> = Vec::with_capacity(DRAIN_CHUNK);
    let mut resampled: Vec<f32> = Vec::with_capacity(DRAIN_CHUNK);
    let mut pcm_i16: Vec<i16> = Vec::with_capacity(DRAIN_CHUNK);
    let mut block_counter: u32 = 0;

    // VACA-style detection smoothing + debounce (WakeWordDetection.md §4.1): smooth
    // the last `smoothing_window` block scores rather than trusting a single frame,
    // and enforce a cooldown so one utterance fires exactly once. Both the window
    // size and the fire criterion (average vs peak) come from the config so they can
    // be A/B-tuned on-device for far-field responsiveness. The gating logic is a
    // pure, unit-tested state machine (see `gate`).
    let smoothing_window = if config.smoothing_window == 0 {
        DEFAULT_SMOOTH_WINDOW
    } else {
        config.smoothing_window as usize
    };
    log::info!(
        "wake-word gate: window={smoothing_window} criterion={} idle_thr={idle_threshold:.2} \
         active_thr={active_threshold:.2}",
        if config.fire_on_peak {
            "peak"
        } else {
            "average"
        }
    );
    let mut gate = DetectionGate::new(smoothing_window, DETECTION_COOLDOWN, config.fire_on_peak);
    wake_trace::note(format!(
        "engine_start rate={input_rate} source={} ns={} agc={} aec={} model_loaded={} thr={idle_threshold:.2} \
         active_thr={active_threshold:.2} window={smoothing_window} peak={} gain_db={capture_gain_db_cfg:.1}",
        config.mic_source,
        config.platform_ns,
        config.platform_agc,
        config.platform_aec,
        detector.is_some(),
        config.fire_on_peak,
        capture_gain_db_cfg = config.capture_gain_db,
    ));
    // Rolling peak score between diagnostic log emissions, so the logcat trace shows
    // both that audio is flowing (rms) and how high the model scored (peak) even
    // when nothing crosses the detection threshold.
    let mut diag_peak: f32 = 0.0;

    // Software capture gain (dB → linear multiplier), applied to every resampled
    // block below. The root-free, in-app analogue of the AEC shim's makeup gain
    // (`persist.vendor.amznaec.gain_db`, which the sandboxed app cannot set): boosts
    // a quiet far-field signal so both the wake-word detector and the streamed PCM
    // clear the level the models/VAD expect. `0.0` dB = unity (no-op).
    let capture_gain_db = config.capture_gain_db.clamp(0.0, MAX_CAPTURE_GAIN_DB);
    if capture_gain_db > 0.0 {
        log::info!(
            "capture gain: {capture_gain_db:.1} dB (×{:.2})",
            10f32.powf(capture_gain_db / 20.0)
        );
    }
    // Seed the live-tunable knobs (capture gain + idle threshold) from config so the
    // audio-diagnostics screen can adjust them on the running engine without a restart
    // (`update_tuning`); the loop re-reads them each block below.
    set_tuning(capture_gain_db, idle_threshold, active_threshold);
    let mut trace = TraceWindow::new(Instant::now());
    // Mic muted / Mute button (issue #206), reported to the UI as they change.
    let mut mic_watch = MicWatch::new();
    // Whether the previous block ran wake-word inference, to reset the detector when
    // listening resumes after being off.
    let mut was_listening = true;
    // Mic off in the dark (issue #206 follow-up): whether capture is closed right now.
    let mut mic_pause = MicPause::new();

    while running.load(Ordering::SeqCst) {
        // Ahead of the empty-ring `continue`: a touch must start its turn (and a mute
        // must show) even when the mic is momentarily delivering nothing.
        let mic = mic_watch.poll();
        if let Some(muted) = mic.muted {
            wake_trace::note(format!("mic_muted_state {}", u8::from(muted)));
            if sink.add(WakeWordEvent::mic_muted(muted)).is_err() {
                break;
            }
        }
        for _ in 0..mic.key_presses {
            let _ = sink.add(WakeWordEvent::mute_button());
        }
        // Touch to stop listening: served before a touch taken in the same block (which
        // one the user meant last is unknowable at this grain; a stop then a touch ends
        // the turn and starts a fresh one). No network means no turn to stop.
        if take_stop_request(generation) {
            log::info!("STOP LISTENING (touch)");
            wake_trace::note("stop_listening");
            if let Some(net) = network.as_ref() {
                net.stop_turn();
            }
        }
        let touch = take_touch_request(generation);

        // Mic off in the dark: close or reopen capture as the display asks, but only
        // while idle. A touch request reopens it here, before its turn starts below.
        let busy = touch
            || network.as_ref().is_some_and(Network::is_active)
            || sample_recorder::is_recording()
            || WAKE_TEST.load(Ordering::Relaxed);
        let now = Instant::now();
        let mut loop_capture = LoopCapture {
            use_audiorecord,
            stream: capture_stream.as_ref(),
            config: &config,
        };
        match mic_pause.step(
            MIC_PAUSE.load(Ordering::Relaxed),
            busy,
            now,
            &mut loop_capture,
        ) {
            Step::Keep => {}
            Step::Paused => wake_trace::note("mic_paused 1"),
            Step::PauseFailed(e) => {
                log::warn!("mic pause failed: {e:#}");
                wake_trace::note("engine_error mic_pause_failed");
            }
            Step::Resumed { rate } => {
                wake_trace::note(format!("mic_paused 0 ms={}", now.elapsed().as_millis()));
                if let Some(rate) = rate.filter(|&r| r != input_rate) {
                    input_rate = rate;
                    resampler = Resampler::new(input_rate, TARGET_SAMPLE_RATE);
                }
                // Don't score a window that straddles the gap.
                if let Some(d) = detector.as_mut() {
                    d.reset();
                }
                gate.reset();
            }
            Step::ResumeFailed(e) => {
                log::warn!("mic resume failed: {e:#}");
                wake_trace::note("engine_error mic_resume_failed");
            }
            Step::GaveUp(e) => {
                // Don't run on with a dead mic the display thinks is open: report it and
                // stop, so the display restarts the engine (which reopens the mic).
                log::error!("mic resume failed {MAX_RESUME_FAILURES} times: {e:#}");
                wake_trace::note("engine_error mic_resume_gave_up");
                let _ = sink.add(WakeWordEvent::error(format!(
                    "failed to reopen the microphone: {e}"
                )));
                break;
            }
        }

        if touch {
            log::info!("TOUCH TURN (touch to talk)");
            wake_trace::note("touch_turn");
            if sink.add(WakeWordEvent::touch_turn()).is_err() {
                break;
            }
            match network.as_ref() {
                // Same path as a wake detection, including barge-in over a reply.
                Some(net) => net.on_wake_word(WakeSource::Touch),
                // No networking: report the usual offline state rather than hang.
                None => {
                    let _ = sink.add(WakeWordEvent::disconnected(
                        "Wyoming networking unavailable".to_string(),
                    ));
                }
            }
        }

        // Ahead of the empty-ring `continue`, so a mic that stops delivering still
        // writes a line (`n=0`) instead of a gap.
        if let Some(line) = trace.take_line(
            Instant::now(),
            consumer.occupied_len(),
            network.as_ref().is_some_and(Network::is_active),
        ) {
            wake_trace::note(line);
        }

        let n = consumer.pop_slice(&mut scratch);
        if n == 0 {
            thread::sleep(IDLE_POLL);
            continue;
        }

        trace.on_mic(&scratch[..n]);

        in_f32.clear();
        in_f32.extend(scratch[..n].iter().map(|&s| s as f32));

        resampled.clear();
        resampler.process(&in_f32, &mut resampled);

        if resampled.is_empty() {
            continue;
        }

        // Read the live-tunable capture gain + idle threshold (adjustable from the
        // audio-diagnostics screen without restarting the engine).
        let (gain_db, idle_thr, active_thr) = load_tuning();
        let capture_gain = if gain_db > 0.0 {
            10f32.powf(gain_db / 20.0)
        } else {
            1.0
        };

        // Apply the software capture gain once, before either consumer sees the block,
        // so wake-word scoring and the streamed PCM stay in sync. Clamp back into i16
        // range so a boosted signal never overflows the model input / the i16 stream.
        if capture_gain != 1.0 {
            for s in resampled.iter_mut() {
                *s = (*s * capture_gain).clamp(i16::MIN as f32, i16::MAX as f32);
            }
        }

        // The same block the detector scores goes to the training-sample recorder
        // (a no-op unless the Record training samples screen is recording).
        sample_recorder::push(&resampled);

        // While a turn is active, forward this 16 kHz block to the Wyoming client
        // so it streams up as `audio-chunk`s. Convert once, clamped into range.
        let turn_active = network.as_ref().is_some_and(Network::is_active);
        if turn_active {
            if let Some(net) = network.as_ref() {
                pcm_i16.clear();
                pcm_i16.extend(
                    resampled
                        .iter()
                        .map(|&s| s.clamp(i16::MIN as f32, i16::MAX as f32) as i16),
                );
                net.push_pcm(&pcm_i16);
            }
        }

        // Someone is saying the wake word over and over to record it or test a new one:
        // that needs the detector even when the wake word is switched off.
        let practising = sample_recorder::is_recording() || WAKE_TEST.load(Ordering::Relaxed);
        // Wake word off (setting, meeting, sleep hours or muted mic): skip inference
        // entirely and keep only the level stream; capture and turns carry on.
        let listening = WAKE_LISTEN.load(Ordering::Relaxed) || practising;
        if listening != was_listening {
            wake_trace::note(format!("wake_listen {}", u8::from(listening)));
            if listening {
                // Don't score a window that straddles the gap.
                if let Some(d) = detector.as_mut() {
                    d.reset();
                }
                gate.reset();
            }
            was_listening = listening;
        }

        match detector.as_mut().filter(|_| listening) {
            Some(d) => match timed_push(d, &resampled, &mut trace) {
                Ok(Some(score)) => {
                    // While a turn is active keep the raised active-threshold floor, but
                    // never below the live idle threshold the user may be tuning.
                    let threshold = if turn_active {
                        active_thr.max(idle_thr)
                    } else {
                        idle_thr
                    };

                    // Periodic diagnostic + live mic level. The RMS is emitted as a
                    // `Level` event even while a model is loaded (not just in
                    // capture-only mode) so the UI meter and on-hardware tuning stay
                    // live during detection (WakeWordDetection.md §4.4), and logged
                    // alongside the rolling peak score for logcat debugging.
                    diag_peak = diag_peak.max(score);
                    block_counter = block_counter.wrapping_add(1);
                    if block_counter.is_multiple_of(LEVEL_EVERY_N_BLOCKS) {
                        let rms = capture::rms_level(&resampled);
                        // Enrich the level event with the live wake-word diagnostics
                        // (raw score, the smoothed value the gate tests, the threshold
                        // in effect, and the gain applied) so the audio-diagnostics
                        // screen renders its meters + readouts from this one stream.
                        if sink
                            .add(WakeWordEvent::level_diag(
                                rms,
                                score,
                                gate.avg(),
                                threshold,
                                gain_db,
                            ))
                            .is_err()
                        {
                            break;
                        }
                        // Log the rolling peak on a coarser cadence than the level
                        // stream so the finer mic-level events don't flood logcat.
                        if block_counter.is_multiple_of(DIAG_LOG_EVERY_N_BLOCKS) {
                            log::info!("wake-word diag: rms={rms:.4} peak_score={diag_peak:.4}");
                            diag_peak = 0.0;
                        }
                    }

                    let fired = gate.observe(score, threshold, Instant::now());
                    trace.on_score(score, gate.avg(), threshold);

                    // Live tuning trace: show the confidence climbing toward the
                    // wake word without flooding logcat (one line per drained block,
                    // and only once a score is meaningfully above the noise floor).
                    // `gate.avg()` now includes this block's score.
                    if score >= SCORE_LOG_FLOOR {
                        log::info!(
                            "wake-word score={score:.3} avg={:.3} thr={threshold:.2}",
                            gate.avg()
                        );
                    }

                    if let Some(avg) = fired.filter(|_| practising) {
                        // Someone is saying the wake word over and over, to record it
                        // or to test a new one: log the hit but start no turn. (The
                        // wizard's Test step counts hits from the level stream's
                        // score, so no `Detected` event — that would open a turn on
                        // screen.)
                        trace.on_fire();
                        wake_trace::note(format!(
                            "detected avg={avg:.3} peak={score:.3} thr={threshold:.2} practice=1"
                        ));
                    } else if let Some(avg) = fired {
                        log::info!(
                            "WAKE WORD DETECTED '{}' (avg={avg:.3}, peak={score:.3})",
                            config.model_name
                        );
                        trace.on_fire();
                        wake_trace::note(format!(
                            "detected avg={avg:.3} peak={score:.3} thr={threshold:.2}"
                        ));
                        if sink
                            .add(WakeWordEvent::detected(config.model_name.clone(), avg))
                            .is_err()
                        {
                            break;
                        }
                        // Fire a Wyoming turn. When one is already active this is a
                        // barge-in: the network layer flushes playback, interrupts
                        // the running turn, and restarts a fresh one (Plan.MD §3,
                        // Phase 5).
                        if let Some(net) = network.as_ref() {
                            net.on_wake_word(WakeSource::Word);
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    wake_trace::note("engine_error inference_failed");
                    let _ = sink.add(WakeWordEvent::error(format!(
                        "wake-word inference error: {e}"
                    )));
                    break;
                }
            },
            None => {
                block_counter = block_counter.wrapping_add(1);
                if block_counter.is_multiple_of(LEVEL_EVERY_N_BLOCKS) {
                    let rms = capture::rms_level(&resampled);
                    if sink.add(WakeWordEvent::level(rms)).is_err() {
                        break;
                    }
                }
            }
        }
    }

    // Stop handing out the shared sink before the stream it drains is torn down, so a
    // late clip-playback call can't enqueue into a ring nobody reads.
    set_playback_sink(None);
    // Drop the network first so its runtime stops forwarding (and stops handing
    // audio to the playback sink) before the streams are torn down; then drop the
    // playback and capture streams.
    drop(network);
    drop(playback_stream);
    // Release the camera before the audio streams so no more `Presence` events are
    // emitted on the sink once we're tearing down.
    #[cfg(target_os = "android")]
    if camera_proximity {
        crate::camera::bridge::stop();
    }
    #[cfg(target_os = "android")]
    if use_audiorecord {
        crate::audio::mic_bridge::stop();
        crate::audio::mic_bridge::clear_producer();
    }
    drop(capture_stream);
    running.store(false, Ordering::SeqCst);
    wake_trace::note("engine_stop");
    let _ = sink.add(WakeWordEvent::stopped());
}

/// The engine's live capture, as the mic-off-in-the-dark state machine sees it: the
/// Android `AudioRecord` (released on pause, opened afresh on resume) or the cpal stream
/// (paused and played, kept open so resuming needs no new ring).
struct LoopCapture<'a> {
    use_audiorecord: bool,
    stream: Option<&'a capture::CaptureStream>,
    config: &'a WakeWordConfig,
}

impl Capture for LoopCapture<'_> {
    fn pause(&mut self) -> Result<()> {
        if self.use_audiorecord {
            #[cfg(target_os = "android")]
            crate::audio::mic_bridge::stop();
            return Ok(());
        }
        self.stream.map_or(Ok(()), capture::CaptureStream::pause)
    }

    /// Returns the rate the reopened `AudioRecord` reports (`None` for the cpal stream,
    /// which keeps its rate).
    fn resume(&mut self) -> Result<Option<u32>> {
        if self.use_audiorecord {
            #[cfg(target_os = "android")]
            return crate::audio::mic_bridge::start(
                TARGET_SAMPLE_RATE as i32,
                self.config.mic_source as i32,
                self.config.platform_aec,
                self.config.platform_agc,
                self.config.platform_ns,
            )
            .map(Some);
            #[cfg(not(target_os = "android"))]
            unreachable!("AudioRecord capture is Android-only");
        }
        let _ = self.config;
        self.stream.map_or(Ok(()), capture::CaptureStream::resume)?;
        Ok(None)
    }
}

/// Run one block through the detector, recording how long the pass took.
fn timed_push(
    detector: &mut WakeWordDetector,
    samples: &[f32],
    trace: &mut TraceWindow,
) -> Result<Option<f32>> {
    let started = Instant::now();
    let result = detector.push_audio(samples);
    trace.on_pass(started.elapsed());
    result
}

/// Measure the real rate at which mono samples arrive in the ring and snap it to
/// the nearest standard rate. Guards against Android HALs that deliver audio at a
/// different effective rate than cpal's `default_input_config()` reports (observed
/// on the Echo Show, where the reported 48 kHz is actually delivered at half),
/// which would otherwise time/pitch-distort every block and break detection.
///
/// Drains a short warm-up (to shed the burst that queued during model load) then
/// counts samples over a fixed wall-clock window. Falls back to `reported` if the
/// measurement is too short to trust (e.g. the engine is stopping).
fn calibrate_input_rate(
    consumer: &mut crate::audio::ring_buffer::AudioConsumer,
    reported: u32,
    running: &Arc<AtomicBool>,
) -> u32 {
    const WARMUP: Duration = Duration::from_millis(300);
    const WINDOW: Duration = Duration::from_millis(1500);
    const STD_RATES: [u32; 11] = [
        8000, 11025, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000,
    ];

    let mut scratch = vec![0i16; DRAIN_CHUNK];

    // Warm-up: discard whatever is already buffered so the measurement reflects the
    // steady-state callback cadence, not the model-load backlog.
    let warm_end = Instant::now() + WARMUP;
    while Instant::now() < warm_end && running.load(Ordering::SeqCst) {
        if consumer.pop_slice(&mut scratch) == 0 {
            thread::sleep(IDLE_POLL);
        }
    }

    // Measure sustained throughput over the window.
    let start = Instant::now();
    let mut count: u64 = 0;
    while start.elapsed() < WINDOW && running.load(Ordering::SeqCst) {
        let n = consumer.pop_slice(&mut scratch);
        if n == 0 {
            thread::sleep(IDLE_POLL);
        } else {
            count += n as u64;
        }
    }

    let secs = start.elapsed().as_secs_f64();
    if secs < 0.5 || count < 4000 {
        log::warn!("input-rate calibration inconclusive; using reported {reported} Hz");
        return reported;
    }

    let measured = (count as f64 / secs).round() as u32;
    let snapped = *STD_RATES
        .iter()
        .min_by_key(|&&r| (r as i64 - measured as i64).unsigned_abs())
        .unwrap_or(&reported);
    log::info!(
        "input-rate calibration: measured {measured} Hz over {secs:.2}s -> {snapped} Hz \
         (cpal reported {reported} Hz)"
    );
    snapped
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test: the touch and stop requests are process-global (and `stop` clears
    // both), so separate tests would race.
    #[test]
    fn a_touch_or_stop_request_reaches_only_the_engine_it_was_made_to() {
        // No engine running: refused at once (the UI shows offline), nothing pending.
        assert!(!is_running());
        assert!(!request_touch_turn());
        assert!(!take_touch_request(1));
        assert!(!request_stop_listening());
        assert!(!take_stop_request(1));

        // A request tagged for an engine run that stopped before serving it (or whose
        // loop exited on an error) is never served by the next run.
        TOUCH_TURN.store(7, Ordering::SeqCst);
        STOP_LISTENING.store(7, Ordering::SeqCst);
        assert!(!take_touch_request(8));
        assert!(!take_stop_request(8));
        // The run it was made to takes it exactly once.
        assert!(take_touch_request(7));
        assert!(!take_touch_request(7));
        assert!(take_stop_request(7));
        assert!(!take_stop_request(7));

        // `stop` drops a pending request.
        TOUCH_TURN.store(9, Ordering::SeqCst);
        STOP_LISTENING.store(9, Ordering::SeqCst);
        stop();
        assert!(!take_touch_request(9));
        assert!(!take_stop_request(9));
    }
}
