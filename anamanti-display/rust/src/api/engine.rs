//! Phase 1 hello-world surface for the Rust system engine.
//!
//! These functions exist only to prove the `flutter_rust_bridge` v2 boundary and
//! the `aarch64-linux-android` cross-compile end-to-end (Plan.MD §3, Phase 1).
//! The real capture / wake-word / Wyoming client work lands in later phases; this
//! module is the smallest thing that lets the Flutter UI call into the native
//! `.so` and get an answer back.

/// A friendly greeting from the native Rust engine.
///
/// The Flutter UI calls this on startup to confirm the cross-compiled shared
/// library loaded and the FRB bridge is live on the device.
#[flutter_rust_bridge::frb(sync)]
pub fn engine_greeting(name: String) -> String {
    format!("Hello {name}, the anamanti-display Rust engine is alive 👋")
}

/// A stable per-device hardware id derived from the primary network interface's MAC
/// address, formatted `anamanti-<12 lowercase hex>` (colons stripped) — e.g.
/// `anamanti-140ac5942aca`. Reading the MAC from `/sys/class/net/<iface>/address`
/// guarantees uniqueness across devices without any build-time configuration.
///
/// Returns an empty string if no usable MAC is found (an unreadable file, or an
/// all-zero / locked-down `02:00:00:00:00:00` placeholder); the Dart layer then
/// falls back to a persisted random id so the device still has a stable identity.
#[flutter_rust_bridge::frb(sync)]
pub fn device_hardware_id() -> String {
    for iface in ["wlan0", "eth0"] {
        let path = format!("/sys/class/net/{iface}/address");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let hex: String = raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        // A valid MAC is 12 hex digits and not an all-zero / randomized placeholder.
        if hex.len() == 12 && hex != "000000000000" && hex != "020000000000" {
            return format!("anamanti-{hex}");
        }
    }
    String::new()
}

/// Reports the native engine's version and build target so the device can show
/// exactly which cross-compiled binary it is running.
#[flutter_rust_bridge::frb(sync)]
pub fn engine_version() -> String {
    format!(
        "anamanti-display engine v{} ({})",
        env!("CARGO_PKG_VERSION"),
        engine_target(),
    )
}

/// The build target of the running engine, used to distinguish an on-device
/// build from a host build (and which ABI) during development. Reports the real
/// OS + arch, e.g. `android/arm` on the 32-bit Echo Show, `android/aarch64` on a
/// 64-bit device, or `macos/aarch64` on the host.
fn engine_target() -> String {
    format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
}

#[flutter_rust_bridge::frb(init)]
pub fn init_app() {
    // Default utilities - feel free to customize
    flutter_rust_bridge::setup_default_user_utils();
    // `setup_default_user_utils()` installs a logcat logger at the *Trace* max
    // level, so every `log` record is formatted and written synchronously. On the
    // 32-bit device that firehose — especially `tract`'s per-node graph tracing at
    // model-load time and per-frame inference logging — starves the real-time
    // audio thread, stalling wake-word detection and tripping the engine's
    // error/reconnect loop. Cap it at Info so lifecycle logs survive but the
    // Debug/Trace flood is dropped before any string formatting happens.
    log::set_max_level(log::LevelFilter::Info);

    // Surface panics through the `log` crate. The engine runs its capture/inference
    // loop on a background thread; without this a panic there dies silently (the
    // default hook writes to stderr, which Android discards), so the only symptom
    // is the FRB event stream ending and the UI looping on "reconnecting". Logging
    // the panic makes such crashes visible in logcat.
    std::panic::set_hook(Box::new(|info| {
        log::error!("rust panic: {info}");
        crate::engine::wake_trace::note("rust_panic");
    }));
}

// ---------------------------------------------------------------------------
// Phase 2 — Native audio capture + on-device wake-word detection.
// Phase 3 — Wyoming client: on detection, the engine discovers the Mac's
//           Wyoming host over mDNS, opens a TCP turn, streams PCM up, and reads
//           `transcript` events back (Plan.MD §3, Phase 3; architecture.md §4).
//
// Flutter starts the engine and consumes a single stream of events; Rust owns
// capture, the ring buffer, resampling, `tract-onnx` wake-word scoring, and the
// Wyoming turn state machine. The events below are the device -> Dart contract;
// the dedicated transcript/reply UI streams are built on top in Phase 5.
// ---------------------------------------------------------------------------

use crate::frb_generated::StreamSink;
use flutter_rust_bridge::frb;

/// Paths and tuning for the openWakeWord three-model chain plus the Phase-3
/// Wyoming turn. The Flutter layer resolves the model paths from bundled assets
/// or the settings screen (Phase 6) and hands them to the engine. The Wyoming
/// host itself is discovered over mDNS at turn time, so no address is configured
/// here (architecture.md §5).
#[frb]
pub struct WakeWordConfig {
    /// Path to the melspectrogram ONNX model (`melspectrogram.onnx`).
    pub melspec_model_path: String,
    /// Path to the shared feature/embedding ONNX model (`embedding_model.onnx`).
    pub embedding_model_path: String,
    /// Path to the wake-word classifier ONNX model (e.g. `alexa_v0.1.onnx`).
    pub wakeword_model_path: String,
    /// Human-readable wake-word name, echoed back on detection events.
    pub model_name: String,
    /// Confidence in [0, 1] above which a detection is reported while idle.
    pub threshold: f32,
    /// Higher confidence required to fire *while a turn is already active*
    /// (streaming/speaking). This is the AEC-interim mitigation from the locked
    /// decisions: raise the bar during playback so the device's own speaker is
    /// less likely to self-trigger (Plan.MD §4). Set equal to `threshold` to
    /// disable. Clamped to at least `threshold` at runtime.
    pub active_threshold: f32,
    /// Seconds to browse `_wyoming._tcp` before falling back to the cached host
    /// (0 = use the built-in default).
    pub discovery_timeout_secs: u64,
    /// Stable selection key (`instance_id` TXT) of the orchestrator this display
    /// is pinned to. Empty = "Auto" (connect to the first available orchestrator).
    /// When set, discovery resolves *only* this orchestrator and stays offline if
    /// it is unreachable, rather than silently connecting to a different one.
    pub orchestrator_key: String,
    /// Seconds of server silence before a turn is defensively abandoned
    /// (0 = use the built-in default).
    pub turn_timeout_secs: u64,
    /// Number of consecutive per-block scores smoothed before a detection can fire
    /// (0 = engine default). Lower = snappier / more sensitive to brief or faint
    /// wake words; higher = fewer single-frame false triggers. A/B-tunable from the
    /// settings screen to dial in far-field responsiveness on hardware.
    pub smoothing_window: u32,
    /// Detection-gate criterion. `false` (default) fires on the *average* of the
    /// smoothing window clearing `threshold`; `true` fires as soon as the *peak*
    /// score in the window clears it — far more responsive to short/quiet "hey
    /// jarvis" utterances (whose confidence peaks for a single block and is
    /// otherwise diluted by the surrounding low blocks) at the cost of a slightly
    /// higher false-trigger rate.
    pub fire_on_peak: bool,
    /// Speaker playback buffer depth in seconds (0 = engine default). Sized to hold
    /// a whole spoken reply so long TTS answers are not truncated when the network
    /// delivers audio faster than real-time playback drains it. A/B-tunable.
    pub playback_buffer_secs: u32,
    /// Software capture gain in **decibels**, applied to the 16 kHz mono audio right
    /// after resampling — i.e. to both the wake-word detector input *and* the PCM
    /// streamed to the Core. `0.0` (default) is unity/no-op. Positive values boost a
    /// quiet far-field signal; it is the in-app, root-free analogue of the AEC shim's
    /// `persist.vendor.amznaec.gain_db` makeup gain (which the sandboxed app cannot
    /// set). Clamped to `[0, 36]` dB and the boosted signal is clamped back into i16
    /// range so it never overflows the model input. A/B-tunable from the settings
    /// screen. Applies on both the `cpal` and `AudioRecord` capture paths.
    pub capture_gain_db: f32,
    /// **Android only.** Use the Kotlin `AudioRecord` capture layer instead of
    /// `cpal`, to reach the HAL's far-field `VOICE_RECOGNITION` source (array
    /// beamforming) + platform audio effects. `false` (default) keeps the `cpal`
    /// path; ignored entirely off-Android. A/B-tunable from the settings screen.
    pub use_audiorecord: bool,
    /// `android.media.MediaRecorder.AudioSource` for the AudioRecord path
    /// (6 = `VOICE_RECOGNITION`, 7 = `VOICE_COMMUNICATION`, 1 = `MIC`). Only used
    /// when `use_audiorecord` is set.
    pub mic_source: u32,
    /// Attach the platform `AcousticEchoCanceler` to the AudioRecord session (if the
    /// device offers it). Default off — the host-side WebRTC APM does AEC, and prior
    /// on-hardware testing found this device's platform AEC did not actually cancel.
    pub platform_aec: bool,
    /// Attach the platform `AutomaticGainControl` to the AudioRecord session (if
    /// available). Helps the Echo Show's quiet far-field pickup.
    pub platform_agc: bool,
    /// Attach the platform `NoiseSuppressor` to the AudioRecord session (if available).
    pub platform_ns: bool,
    /// **Android only.** Use the front camera as a proximity sensor: a cheap
    /// frame-motion detector runs on low-res luma frames and, when someone
    /// approaches, the UI brightens the idle screen (dimming again after a quiet
    /// period). `false` (default off-Android) disables the camera entirely — no
    /// frames are ever captured. See `camera/presence.rs` and Plan.MD §5.
    pub camera_proximity: bool,
    /// Mean absolute per-pixel luma delta (0..255) above which a frame counts as
    /// motion. `0` uses the engine default (`presence::DEFAULT_MOTION_THRESHOLD`).
    /// Lower = more sensitive (brightens on fainter/farther movement) at the cost of
    /// more false wakes from noise/lighting; A/B-tunable.
    pub proximity_motion_threshold: f32,
    /// Seconds of no motion before the screen is allowed to dim again. `0` uses the
    /// engine default (`presence::DEFAULT_RELEASE`).
    pub proximity_release_secs: u32,
    /// Camera-as-lux-sensor darkness threshold (estimated lux): the room counts as
    /// "lights off" once it stays below this, and lit again above 3× it (hysteresis).
    /// `0` uses the engine default (`ambient::DEFAULT_DARK_LUX`). Only meaningful with
    /// `camera_proximity` — the lux sensor shares its frames. See `camera/ambient.rs`.
    #[frb(default = 0.0)]
    pub night_dark_lux: f32,
}

/// Discriminates the kind of [`WakeWordEvent`]. A unit-only enum so FRB maps it
/// to a plain Dart `enum` (no `freezed` codegen dependency needed).
#[derive(Clone)]
pub enum WakeWordEventKind {
    /// Capture started; `device`/`device_sample_rate`/`channels` are populated.
    Started,
    /// Informational status in `message` (e.g. model loaded, capture-only).
    Status,
    /// Periodic input level in `rms` (~0.0..1.0) — proves capture is live even
    /// before a wake-word model is present. When a model is loaded it also carries
    /// the live wake-word diagnostics (`score`, `avg_score`, `threshold`, `gain_db`)
    /// that drive the audio-diagnostics screen.
    Level,
    /// The wake word fired; `model` and `score` are populated.
    Detected,
    /// Touch to talk (issue #206): the user started a turn by touch (long-press, the
    /// on-screen mic button, or a touch during a reply). The UI treats it like
    /// `Detected` — a fresh turn, listening ring up — but it is not a wake detection
    /// (diagnostics don't count it). The turn's `audio-start` carries `wake: "touch"`.
    TouchTurn,
    /// The microphone was cut or restored by Android (issue #206): the system mic mute
    /// (the hardware Mute button on stock Android) or this app's recording being
    /// silenced. `recipe_action` (the generic string carrier) is `"muted"` or `"live"`.
    /// While muted the UI shows a mic-off state and the wake word stays off.
    MicMuted,
    /// The app received a press of the hardware Mute key (`KEYCODE_MUTE`) itself,
    /// rather than Android muting the mic. The UI toggles the wake word off/on.
    MuteButton,
    /// Phase 3: a turn began — discovering/dialing the Wyoming host. `message`
    /// describes the resolved endpoint when known.
    Connecting,
    /// Phase 3: connected to the Wyoming host; PCM is now streaming up.
    Streaming,
    /// Phase 3: a transcript arrived from the STT server; `transcript` carries
    /// the recognized text.
    Transcript,
    /// Phase 5: one streamed LLM reply-token fragment; `reply` carries the text.
    /// The UI appends these to render the reply token-by-token.
    ReplyToken,
    /// Phase 5: the reply's TTS audio has started and is now playing back through
    /// the speakers.
    Speaking,
    /// Phase 5: the reply's TTS audio has finished playing out of the speaker — the
    /// playback ring drained naturally, or was flushed by a barge-in. UI-only: it
    /// signals that the on-screen reply text may be removed now that the audio has
    /// stopped. Fires *after* the turn has already returned to idle, because the
    /// device relays audio faster than real-time (see `engine/net.rs`).
    SpeakingDone,
    /// Follow-up listening: the assistant's reply was a question, so the device
    /// reopened the mic and is listening for the answer **without a wake word** (a
    /// fresh turn is starting). UI-only cue so the screen can show a "listening for
    /// your reply" affordance. Followed by the usual `Streaming`/`Transcript`/… of
    /// the follow-up turn. See `plans/Plan.MD` (Follow-up listening).
    ListeningFollowup,
    /// Phase 3: the turn ended / the socket dropped; `message` gives the reason.
    /// The engine returns to idle wake-word listening.
    Disconnected,
    /// The engine loop has stopped and capture has been torn down.
    Stopped,
    /// A fatal error in `message`; the engine has stopped.
    Error,
    /// Phase 2: a countdown timer started on the device. `timer_id`,
    /// `timer_label`, and `timer_remaining_secs` (the full duration) are populated;
    /// the UI shows a countdown from that deadline.
    TimerStarted,
    /// Phase 2: a countdown timer reached zero (the alarm is sounding). `timer_id`
    /// and `timer_label` identify it.
    TimerFinished,
    /// Phase 2: a running timer was cancelled. `timer_id` identifies it.
    TimerCancelled,
    /// The alarm clock (issue #212): the household alarm list changed, or one of this
    /// display's alarms started/stopped ringing or was snoozed. `alarms_json` carries
    /// the whole list (each alarm's fields plus `status` and `next_ms`; `own` marks the
    /// ones that ring here).
    Alarms,
    /// Recipe mode: the orchestrator pushed a parsed recipe to show on the display's
    /// 3-tab recipe screen. `recipe_json` carries the recipe as a JSON string (title,
    /// summary, source_url, image_url, servings, total_time, ingredients[], steps[])
    /// which the UI parses into the Overview / Ingredients / Steps tabs.
    ShowRecipe,
    /// Recipe mode: dismiss the recipe screen and return to the idle/ambient display.
    DismissRecipe,
    /// Weather mode: the orchestrator pushed a forecast to show full-screen on the
    /// weather screen. `weather_json` carries the report as a JSON string
    /// (location_label, units, current{…}, daily[]) which the UI parses into the big
    /// today panel + the 7-day row.
    ShowWeather,
    /// Weather mode: an ambient current-conditions refresh (from the persistent
    /// channel, or riding a `show`). `weather_json` carries the report; the UI updates
    /// the small icon + temperature beside the clock but does not open the full screen.
    WeatherCurrent,
    /// Weather mode: dismiss the full-screen weather view and return to idle/ambient.
    DismissWeather,
    /// Place mode: the orchestrator pushed a place to show full-screen on the place
    /// card. `place_json` carries the report as a JSON string (name, address, hours[],
    /// open_now, rating, phone, website, photo_uri, …) which the UI parses into the card.
    ShowPlace,
    /// Place mode: dismiss the full-screen place card and return to idle/ambient.
    DismissPlace,
    /// Camera mode (`plans/CameraPlan.md`): the orchestrator asked to open the live
    /// camera view. The camera's display name (e.g. `"Front Door"`) rides the generic
    /// `recipe_action` string carrier (as `FontAdjust` does). The frame never carries
    /// the stream URL — the UI fetches it with `get_camera_stream`.
    ShowCamera,
    /// Camera mode: close the live camera view and return to idle/ambient.
    DismissCamera,
    /// Recipe mode: switch tab by voice. `recipe_action` is the target tab
    /// (`"overview"` / `"ingredients"` / `"steps"`).
    RecipeNavigate,
    /// Recipe mode: scroll the active pane by voice. `recipe_action` is the direction
    /// (`"up"` / `"down"` a page, or `"top"` / `"bottom"`).
    RecipeScroll,
    /// Recipe mode: jump to a step by voice — switch to the Steps tab, scroll that step
    /// into view and highlight it. `recipe_action` is the 1-based step number as a
    /// decimal string (the generic string carrier, as `RecipeScroll`).
    RecipeStep,
    /// Font scaling: the orchestrator resolved a voice "increase font" / "decrease font"
    /// command. The direction (`"increase"` / `"decrease"`) rides the generic
    /// `recipe_action` field (the same string carrier as `RecipeScroll`). The UI bumps the
    /// global font scale and persists it.
    FontAdjust,
    /// Music mode: a voice `music_screen` command. The target screen (`"now_playing"` /
    /// `"up_next"` / `"hidden"`) rides the generic `recipe_action` string carrier (as
    /// `FontAdjust` does). Only acts when music is playing.
    MusicScreen,
    /// Do not disturb by voice (issue #213): "do not disturb for two hours", "I'm in a
    /// meeting". `recipe_action` (the generic string carrier) is a JSON object `{"set":
    /// "dnd" | "meeting", "on": bool, "until_ms"?: epoch ms}`; the UI applies it to this
    /// display's manual setting or meeting toggle.
    DoNotDisturb,
    /// Phase 5: the camera proximity sensor's present/absent state changed. `present`
    /// is `true` when someone has approached the display (brighten) and `false` when
    /// the room has been quiet long enough to dim again (Plan.MD §5). Emitted only on
    /// transitions, never per frame.
    Presence,
    /// The camera-as-lux-sensor's reading (`camera/ambient.rs`): `dark` is whether
    /// the room's lights are judged off, `lux` the smoothed illuminance estimate.
    /// Emitted when `dark` flips and every few seconds otherwise (a live readout for
    /// Settings); the UI dims the screen to its night levels while `dark`. `covered`
    /// reports a covered lens (privacy shutter / tape), which the UI resolves per the
    /// user's "when the camera is covered" setting.
    AmbientLight,
    /// Voice enrollment (SpeakerEnrollmentPlan.md Phase 2): the orchestrator's reply to a
    /// guided capture (a training sample or the verify check). `enroll_json` carries the
    /// raw `anamanti-enroll-result` data block (phase / accepted / samples / consistency /
    /// confidence / speaker_id / name / message); the enroll screen parses it to advance.
    EnrollResult,
}

/// A single event streamed from the Rust engine to the Flutter UI. Modeled as a
/// flat struct with a `kind` tag (rather than a data-carrying enum) so the FRB
/// boundary stays dependency-free; fields not relevant to a given `kind` carry
/// neutral defaults. `Clone` lets the engine fan the sink out to the Phase-3
/// Wyoming turn task (which emits on the same stream).
#[frb]
#[derive(Clone)]
pub struct WakeWordEvent {
    pub kind: WakeWordEventKind,
    /// Status / error text (`Status`, `Error`).
    pub message: String,
    /// Capture device name (`Started`).
    pub device: String,
    /// Device-native capture rate in Hz (`Started`).
    pub device_sample_rate: u32,
    /// Device channel count before mono downmix (`Started`).
    pub channels: u16,
    /// Input RMS level (`Level`).
    pub rms: f32,
    /// Wake-word confidence in [0, 1] — the raw current-block score (`Level`,
    /// diagnostics) or the smoothed score that fired (`Detected`).
    pub score: f32,
    /// The smoothed score the detection gate actually tests (average, or peak in
    /// peak mode) in [0, 1]. Carried on `Level` events so the audio-diagnostics
    /// screen can show the value being compared against the threshold; 0 otherwise.
    pub avg_score: f32,
    /// The wake-word detection threshold currently in effect in [0, 1] (the idle
    /// threshold, or the raised active threshold during a turn). Carried on `Level`
    /// events so the diagnostics meter can draw the firing line; 0 otherwise.
    pub threshold: f32,
    /// The software capture gain in dB currently applied to the mic signal. Carried
    /// on `Level` events so the diagnostics screen reflects live gain changes; 0
    /// otherwise.
    pub gain_db: f32,
    /// Wake-word name that fired (`Detected`).
    pub model: String,
    /// Recognized speech (`Transcript`).
    pub transcript: String,
    /// One streamed reply-token fragment (`ReplyToken`).
    pub reply: String,
    /// Timer id (`TimerStarted` / `TimerFinished` / `TimerCancelled`). Stable for
    /// the life of one timer so the UI can add/remove the right chip.
    pub timer_id: u32,
    /// Timer's spoken label, empty when unlabeled (`TimerStarted`/`TimerFinished`).
    pub timer_label: String,
    /// Full timer duration in seconds at start (`TimerStarted`); the UI counts down
    /// from `now + timer_remaining_secs`. Zero for finished/cancelled.
    pub timer_remaining_secs: u32,
    /// Camera proximity state (`Presence`): `true` = someone approached (brighten),
    /// `false` = quiet long enough to dim. Neutral `false` for every other kind.
    pub present: bool,
    /// Lux sensor (`AmbientLight`): whether the room's lights are off. Neutral
    /// `false` for every other kind.
    #[frb(default = false)]
    pub dark: bool,
    /// Lux sensor (`AmbientLight`): smoothed estimated illuminance in lux. `0` for
    /// every other kind.
    #[frb(default = 0.0)]
    pub lux: f32,
    /// Lux sensor (`AmbientLight`): whether the lens looks covered (near-black and
    /// near-uniform frames — privacy shutter or tape). `false` for every other kind.
    #[frb(default = false)]
    pub covered: bool,
    /// The parsed recipe as a JSON string (`ShowRecipe`); empty for every other kind.
    /// The UI decodes it into the recipe-mode tabs.
    pub recipe_json: String,
    /// The weather report as a JSON string (`ShowWeather` / `WeatherCurrent`); empty
    /// for every other kind. The UI decodes it into the weather screen + the ambient
    /// clock indicator.
    pub weather_json: String,
    /// The place report as a JSON string (`ShowPlace`); empty for every other kind. The
    /// UI decodes it into the place card.
    pub place_json: String,
    /// The recipe navigation/scroll argument: the target tab (`RecipeNavigate`) or the
    /// scroll direction (`RecipeScroll`). Empty for every other kind.
    pub recipe_action: String,
    /// The enrollment-step result as a JSON string (`EnrollResult`); empty for every
    /// other kind. The enroll screen decodes it to show progress / the verify outcome.
    pub enroll_json: String,
    /// The household alarm list as a JSON array (`Alarms`); empty for every other kind.
    pub alarms_json: String,
}

impl WakeWordEvent {
    fn base(kind: WakeWordEventKind) -> Self {
        Self {
            kind,
            message: String::new(),
            device: String::new(),
            device_sample_rate: 0,
            channels: 0,
            rms: 0.0,
            score: 0.0,
            avg_score: 0.0,
            threshold: 0.0,
            gain_db: 0.0,
            model: String::new(),
            transcript: String::new(),
            reply: String::new(),
            timer_id: 0,
            timer_label: String::new(),
            timer_remaining_secs: 0,
            present: false,
            dark: false,
            lux: 0.0,
            covered: false,
            recipe_json: String::new(),
            weather_json: String::new(),
            place_json: String::new(),
            recipe_action: String::new(),
            enroll_json: String::new(),
            alarms_json: String::new(),
        }
    }

    pub(crate) fn started(device: String, device_sample_rate: u32, channels: u16) -> Self {
        Self {
            device,
            device_sample_rate,
            channels,
            ..Self::base(WakeWordEventKind::Started)
        }
    }

    pub(crate) fn status(message: String) -> Self {
        Self {
            message,
            ..Self::base(WakeWordEventKind::Status)
        }
    }

    pub(crate) fn level(rms: f32) -> Self {
        Self {
            rms,
            ..Self::base(WakeWordEventKind::Level)
        }
    }

    /// A `Level` event enriched with the live wake-word diagnostics — the raw
    /// current-block `score`, the smoothed `avg_score` the gate tests, the
    /// `threshold` in effect, and the `gain_db` applied — so the audio-diagnostics
    /// screen can render the mic meter, the score-vs-threshold meter, and the
    /// numeric readouts from one stream. Emitted (in place of [`Self::level`]) while
    /// a wake-word model is loaded.
    pub(crate) fn level_diag(
        rms: f32,
        score: f32,
        avg_score: f32,
        threshold: f32,
        gain_db: f32,
    ) -> Self {
        Self {
            rms,
            score,
            avg_score,
            threshold,
            gain_db,
            ..Self::base(WakeWordEventKind::Level)
        }
    }

    pub(crate) fn detected(model: String, score: f32) -> Self {
        Self {
            model,
            score,
            ..Self::base(WakeWordEventKind::Detected)
        }
    }

    pub(crate) fn touch_turn() -> Self {
        Self::base(WakeWordEventKind::TouchTurn)
    }

    pub(crate) fn mic_muted(muted: bool) -> Self {
        Self {
            recipe_action: if muted { "muted" } else { "live" }.to_string(),
            ..Self::base(WakeWordEventKind::MicMuted)
        }
    }

    pub(crate) fn mute_button() -> Self {
        Self::base(WakeWordEventKind::MuteButton)
    }

    pub(crate) fn connecting(message: String) -> Self {
        Self {
            message,
            ..Self::base(WakeWordEventKind::Connecting)
        }
    }

    pub(crate) fn streaming() -> Self {
        Self::base(WakeWordEventKind::Streaming)
    }

    pub(crate) fn transcript(text: String) -> Self {
        Self {
            transcript: text,
            ..Self::base(WakeWordEventKind::Transcript)
        }
    }

    pub(crate) fn reply_token(text: String) -> Self {
        Self {
            reply: text,
            ..Self::base(WakeWordEventKind::ReplyToken)
        }
    }

    pub(crate) fn speaking() -> Self {
        Self::base(WakeWordEventKind::Speaking)
    }

    pub(crate) fn speaking_done() -> Self {
        Self::base(WakeWordEventKind::SpeakingDone)
    }

    pub(crate) fn listening_followup() -> Self {
        Self::base(WakeWordEventKind::ListeningFollowup)
    }

    pub(crate) fn disconnected(message: String) -> Self {
        Self {
            message,
            ..Self::base(WakeWordEventKind::Disconnected)
        }
    }

    pub(crate) fn stopped() -> Self {
        Self::base(WakeWordEventKind::Stopped)
    }

    pub(crate) fn error(message: String) -> Self {
        Self {
            message,
            ..Self::base(WakeWordEventKind::Error)
        }
    }

    pub(crate) fn timer_started(id: u32, label: &str, remaining_secs: u32) -> Self {
        Self {
            timer_id: id,
            timer_label: label.to_string(),
            timer_remaining_secs: remaining_secs,
            ..Self::base(WakeWordEventKind::TimerStarted)
        }
    }

    pub(crate) fn timer_finished(id: u32, label: &str) -> Self {
        Self {
            timer_id: id,
            timer_label: label.to_string(),
            ..Self::base(WakeWordEventKind::TimerFinished)
        }
    }

    pub(crate) fn timer_cancelled(id: u32) -> Self {
        Self {
            timer_id: id,
            ..Self::base(WakeWordEventKind::TimerCancelled)
        }
    }

    pub(crate) fn alarms(alarms_json: String) -> Self {
        Self {
            alarms_json,
            ..Self::base(WakeWordEventKind::Alarms)
        }
    }

    pub(crate) fn show_recipe(recipe_json: String) -> Self {
        Self {
            recipe_json,
            ..Self::base(WakeWordEventKind::ShowRecipe)
        }
    }

    pub(crate) fn dismiss_recipe() -> Self {
        Self::base(WakeWordEventKind::DismissRecipe)
    }

    pub(crate) fn show_weather(weather_json: String) -> Self {
        Self {
            weather_json,
            ..Self::base(WakeWordEventKind::ShowWeather)
        }
    }

    pub(crate) fn weather_current(weather_json: String) -> Self {
        Self {
            weather_json,
            ..Self::base(WakeWordEventKind::WeatherCurrent)
        }
    }

    pub(crate) fn dismiss_weather() -> Self {
        Self::base(WakeWordEventKind::DismissWeather)
    }

    pub(crate) fn show_place(place_json: String) -> Self {
        Self {
            place_json,
            ..Self::base(WakeWordEventKind::ShowPlace)
        }
    }

    pub(crate) fn dismiss_place() -> Self {
        Self::base(WakeWordEventKind::DismissPlace)
    }

    /// Open the live camera view of `camera` (its display name, carried on the
    /// `recipe_action` string field).
    pub(crate) fn show_camera(camera: String) -> Self {
        Self {
            recipe_action: camera,
            ..Self::base(WakeWordEventKind::ShowCamera)
        }
    }

    pub(crate) fn dismiss_camera() -> Self {
        Self::base(WakeWordEventKind::DismissCamera)
    }

    pub(crate) fn enroll_result(enroll_json: String) -> Self {
        Self {
            enroll_json,
            ..Self::base(WakeWordEventKind::EnrollResult)
        }
    }

    pub(crate) fn recipe_navigate(target: String) -> Self {
        Self {
            recipe_action: target,
            ..Self::base(WakeWordEventKind::RecipeNavigate)
        }
    }

    pub(crate) fn recipe_scroll(direction: String) -> Self {
        Self {
            recipe_action: direction,
            ..Self::base(WakeWordEventKind::RecipeScroll)
        }
    }

    pub(crate) fn recipe_step(step: u32) -> Self {
        Self {
            recipe_action: step.to_string(),
            ..Self::base(WakeWordEventKind::RecipeStep)
        }
    }

    pub(crate) fn music_screen(screen: String) -> Self {
        Self {
            recipe_action: screen,
            ..Self::base(WakeWordEventKind::MusicScreen)
        }
    }

    pub(crate) fn do_not_disturb(command_json: String) -> Self {
        Self {
            recipe_action: command_json,
            ..Self::base(WakeWordEventKind::DoNotDisturb)
        }
    }

    pub(crate) fn font_adjust(direction: String) -> Self {
        Self {
            recipe_action: direction,
            ..Self::base(WakeWordEventKind::FontAdjust)
        }
    }

    // Constructed only by the Android camera bridge; on host builds it's unused.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn presence(present: bool) -> Self {
        Self {
            present,
            ..Self::base(WakeWordEventKind::Presence)
        }
    }

    // Constructed only by the Android camera bridge; on host builds it's unused.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn ambient_light(dark: bool, lux: f32, covered: bool) -> Self {
        Self {
            dark,
            lux,
            covered,
            ..Self::base(WakeWordEventKind::AmbientLight)
        }
    }
}

/// Start microphone capture and continuous on-device wake-word scoring, pushing
/// [`WakeWordEvent`]s to Dart. Replaces any engine already running.
pub fn start_wake_word_engine(
    config: WakeWordConfig,
    sink: StreamSink<WakeWordEvent>,
) -> anyhow::Result<()> {
    crate::engine::start(config, sink)
}

/// Stop the wake-word engine and release the microphone. Idempotent.
pub fn stop_wake_word_engine() {
    crate::engine::stop();
}

/// Whether the wake-word engine is currently running.
#[frb(sync)]
pub fn is_wake_word_engine_running() -> bool {
    crate::engine::is_running()
}

/// Live-adjust the capture gain (dB), the idle wake-word detection threshold and the
/// active (in-turn, "sensitivity while speaking") threshold on the **running** engine
/// without restarting it, so Settings and the audio-diagnostics screen take effect
/// instantly. The engine re-reads the values each audio block. They are re-seeded from
/// [`WakeWordConfig`] on the next engine start, so persist the chosen values to
/// settings to keep them across restarts. A harmless no-op when no engine is running.
/// `gain_db` is clamped to `[0, 36]`; both thresholds to `[0, 1]`. While a turn is
/// active the effective threshold is `max(active_threshold, threshold)`.
#[frb(sync)]
pub fn update_diagnostics_tuning(gain_db: f32, threshold: f32, active_threshold: f32) {
    crate::engine::update_tuning(gain_db, threshold, active_threshold);
}

/// Turn off on-device timer `id` — the display's "Cancel timer" button. Silences a
/// ringing alarm (which otherwise repeats every 5 s until turned off) or cancels a
/// running countdown; the engine then emits `TimerCancelled` for it. A harmless no-op
/// for an unknown id or when no engine is running.
#[frb(sync)]
pub fn dismiss_timer(id: u32) {
    crate::engine::timer::dismiss_timer(id);
}

/// Keep this display's alarm list in `dir` and load the saved copy (issue #212). Call
/// once at boot, before the engine starts: the alarms then ring from the saved list even
/// if the Core never answers.
#[frb(sync)]
pub fn set_alarm_store_dir(dir: String) {
    crate::engine::alarm::set_store_dir(&dir);
}

/// The household alarm list as JSON (each alarm plus `status` and `next_ms`), as of now
/// — the same shape as the `Alarms` event, for the UI to read before the first event.
#[frb(sync)]
pub fn alarms_snapshot() -> String {
    crate::engine::alarm::snapshot_json()
}

/// Snooze ringing alarm `id` — the ringing screen's big Snooze button. `minutes` 0 =
/// the alarm's own snooze length. Works with the Core offline (it hears about it on the
/// next connection). Returns whether the alarm was ringing (or snoozed).
#[frb(sync)]
pub fn snooze_alarm(id: u32, minutes: u32) -> bool {
    crate::engine::alarm::act(id, crate::wyoming::protocol::AlarmAction::Snooze, minutes)
}

/// Stop ringing (or snoozed) alarm `id` — the ringing screen's Stop (hold or swipe). A
/// repeating alarm keeps its next occurrence; a one-off turns off. Works offline.
#[frb(sync)]
pub fn stop_alarm(id: u32) -> bool {
    crate::engine::alarm::act(id, crate::wyoming::protocol::AlarmAction::Stop, 0)
}

/// Touch to talk (issue #206): start a turn exactly as if the wake word had fired —
/// the same Wyoming turn, listening ring and Core VAD, and a barge-in (playback
/// flushed, `anamanti-interrupt`) when a reply is in progress. The turn's `audio-start`
/// is stamped `wake: "touch"`. Returns `false` when no engine is running, so the UI
/// shows the offline state at once; otherwise the engine emits `TouchTurn` and then the
/// usual turn events (or `Disconnected` when no Core is reachable).
#[frb(sync)]
pub fn start_touch_turn() -> bool {
    crate::engine::request_touch_turn()
}

/// Touch to stop listening (issue #206 follow-up): a tap while the listening ring is up
/// (connecting, or streaming the user's speech) ends the turn in progress — the engine
/// sends `anamanti-interrupt` and closes the turn socket. The Core drops the turn when
/// the stop arrives before it acts on the transcript (it waits briefly for the device's
/// `audio-stop` before running any fast path or the LLM). Unlike a touch barge-in there
/// is no restart and no follow-up listen; playback is flushed. Returns `false` when no
/// engine is running; otherwise a turn in progress emits its normal end
/// (`Disconnected("turn complete")`) and the device goes back to idle.
#[frb(sync)]
pub fn stop_listening() -> bool {
    crate::engine::request_stop_listening()
}

/// Switch wake-word listening on or off (issue #206). Off skips wake-word inference
/// entirely (no `tract` passes) while the mic keeps capturing, so touch to talk starts
/// instantly. The display resolves it from its "Wake word" setting, meetings, sleep
/// hours and the muted mic. Survives engine restarts; on by default.
#[frb(sync)]
pub fn set_wake_word_listening(enabled: bool) {
    crate::engine::set_wake_listening(enabled);
}

/// Close (`true`) or reopen (`false`) the microphone (issue #206 follow-up). The display
/// closes it while its screen is dark for the night in a dark room ("In the dark: turn
/// screen and mic off") and reopens it on a touch. Stronger than
/// [`set_wake_word_listening`]: capture stops, not just inference. The engine only
/// closes the mic while idle (no turn, no wake-word practice) and always reopens it
/// before serving [`start_touch_turn`]. Survives engine restarts; open by default.
#[frb(sync)]
pub fn set_mic_paused(paused: bool) {
    crate::engine::set_mic_paused(paused);
}

/// This display's do-not-disturb state (issue #213), worked out by Flutter from its
/// manual setting, sleep hours, a meeting and the household quiet time. The notify
/// channel reports it to the Core (which then holds banners), and a ringing timer skips
/// its spoken "Time's up" while it is on. `reason` is `"manual"` / `"quiet_time"` /
/// `"meeting"` / `"sleep_hours"`; `until_ms` is when it ends (epoch ms), 0 if unknown.
/// Survives engine restarts.
#[frb(sync)]
pub fn set_do_not_disturb(active: bool, reason: String, until_ms: i64) {
    crate::engine::dnd::set(crate::wyoming::protocol::DndState {
        active,
        reason: if active { reason } else { String::new() },
        until_ms: (active && until_ms > 0).then_some(until_ms),
    });
}

/// Register user activity that isn't camera motion — a voice turn or a screen touch
/// — so it resets the screen-dim countdown (and brightens the screen if it had
/// already dimmed). Flutter calls this on each voice-turn transition and on screen
/// touches. Safe to call any time: it's a no-op when camera proximity isn't running,
/// and a harmless no-op off Android (host tests, no camera).
#[frb(sync)]
pub fn note_user_activity() {
    #[cfg(target_os = "android")]
    crate::camera::bridge::note_activity();
}

/// Set the volume of the assistant's **spoken replies** (`gain` in `[0, 1]`, `1.0` =
/// normal). The display lowers it during sleep hours (issue #211) so a late-night
/// answer is quiet; timer bells and alarms are unaffected. Applies to replies queued
/// from now on; a harmless no-op when no engine is running.
#[frb(sync)]
pub fn set_reply_gain(gain: f32) {
    crate::audio::playback::set_reply_gain(gain);
}

/// Start the always-on wake-word trace, writing to `dir` (`engine/wake_trace.rs`).
/// Call once at boot, before the engine starts. Later calls do nothing.
#[frb(sync)]
pub fn start_wake_trace(dir: String, utc_offset_mins: i32) -> anyhow::Result<()> {
    crate::engine::wake_trace::start(&dir, utc_offset_mins)
}

/// Add a line to the wake-word trace from the UI layer. `utc_offset_mins` keeps the
/// trace's local timestamps right across a daylight-saving change.
#[frb(sync)]
pub fn note_wake_trace(message: String, utc_offset_mins: i32) {
    crate::engine::wake_trace::set_utc_offset_mins(utc_offset_mins);
    crate::engine::wake_trace::note(message);
}

/// The newest `max_lines` lines of the wake-word trace, oldest first. Not `sync`: it
/// flushes and reads files, so it must stay off the UI thread.
pub fn wake_trace_tail(max_lines: u32) -> String {
    crate::engine::wake_trace::tail(max_lines as usize)
}

/// A finished wake-word training recording (`engine/sample_recorder.rs`).
pub struct SampleRecording {
    pub path: String,
    pub seconds: f32,
    /// Samples lost because the writer fell behind; non-zero means gaps in the file.
    pub dropped_samples: u32,
}

/// Start recording the mic to `<dir>/<file_stem>.wav` (16 kHz mono 16-bit) for
/// wake-word training. While it runs, wake-word detections are logged but start no
/// turn. Fails if a recording is already running. Returns the file path.
pub fn start_sample_recording(dir: String, file_stem: String) -> anyhow::Result<String> {
    crate::engine::sample_recorder::start(&dir, &file_stem)
}

/// Stop the running training recording and finish its WAV file.
pub fn stop_sample_recording() -> anyhow::Result<SampleRecording> {
    let s = crate::engine::sample_recorder::stop()?;
    Ok(SampleRecording {
        path: s.path,
        seconds: s.seconds,
        dropped_samples: u32::try_from(s.dropped_samples).unwrap_or(u32::MAX),
    })
}

/// Report the recipe screen's state as the device's **display context** so the next
/// voice turn's `audio-start` carries it to the orchestrator, letting the LLM know a
/// recipe is up (and which tab / scroll position / highlighted step) so it can drive the
/// screen by voice (switch tabs, scroll, go to a step, close) — plus the recipe's
/// ingredient lines and steps, so recipe questions ("how many tomatoes?") are answered
/// from what is on screen (the Core's System-1 lookup or its System-2 prompt).
///
/// This is the recipe screen's setter for the general display-context mechanism (see
/// [`crate::engine::set_display_context`]); other voice-controllable screens — music,
/// weather, photos — would add their own `set_<screen>_context` entry that builds the
/// matching `screen` block (`{kind, <kind>:{...}}`).
///
/// Flutter calls this when recipe mode opens or closes and whenever the active tab or a
/// pane's scroll position changes. `active == false` clears the context (idle screen);
/// the other fields are ignored. `tab` is `"overview"` / `"ingredients"` / `"steps"`;
/// `highlighted_step` is 1-based (`0` = none).
#[allow(clippy::too_many_arguments)]
#[frb(sync)]
pub fn set_recipe_context(
    active: bool,
    title: String,
    tab: String,
    at_top: bool,
    at_bottom: bool,
    ingredient_count: u32,
    step_count: u32,
    highlighted_step: u32,
    ingredients: Vec<String>,
    steps: Vec<String>,
) {
    let screen = if active {
        Some(serde_json::json!({
            "kind": "recipe",
            "recipe": {
                "title": title,
                "tab": tab,
                "at_top": at_top,
                "at_bottom": at_bottom,
                "ingredient_count": ingredient_count,
                "step_count": step_count,
                "highlighted_step": highlighted_step,
                "ingredients": ingredients,
                "steps": steps,
            },
        }))
    } else {
        None
    };
    crate::engine::set_display_context(screen);
}

/// Report the weather screen's state as the device's **display context** so the next
/// voice turn's `audio-start` carries it to the orchestrator, letting the LLM know the
/// forecast is up (and what it shows) so it can answer follow-ups in context or close it
/// on request. The weather screen's setter for the general display-context mechanism (see
/// [`set_recipe_context`] / [`crate::engine::set_display_context`]).
///
/// Flutter calls this when the full-screen weather view opens or closes. `active == false`
/// clears the context (idle screen); the other fields are ignored. The small clock chip
/// (the ambient indicator) is **not** a screen and never sets display context.
#[frb(sync)]
pub fn set_weather_context(
    active: bool,
    location: String,
    units: String,
    temp: i32,
    description: String,
) {
    let screen = if active {
        Some(serde_json::json!({
            "kind": "weather",
            "weather": {
                "location": location,
                "units": units,
                "temp": temp,
                "description": description,
            },
        }))
    } else {
        None
    };
    crate::engine::set_display_context(screen);
}

/// Report the place card's state as the device's **display context** so the next voice
/// turn's `audio-start` carries it to the orchestrator, letting the LLM know a place card
/// is up (and which place) so it can answer follow-ups in context or close it on request.
/// The place card's setter for the general display-context mechanism (see
/// [`set_weather_context`] / [`crate::engine::set_display_context`]).
///
/// Flutter calls this when the place card opens or closes. `active == false` clears the
/// context (idle screen); the other fields are ignored.
#[frb(sync)]
pub fn set_place_context(active: bool, name: String, address: String) {
    let screen = if active {
        Some(serde_json::json!({
            "kind": "place",
            "place": { "name": name, "address": address },
        }))
    } else {
        None
    };
    crate::engine::set_display_context(screen);
}

/// The `screen` block for the live camera view's display context, or `None` when the
/// view is closed (`plans/CameraPlan.md`). Split out of [`set_camera_context`] so the
/// shape is unit-testable without the engine.
fn camera_context(active: bool, name: &str) -> Option<serde_json::Value> {
    active.then(|| {
        serde_json::json!({
            "kind": "camera",
            "camera": { "name": name },
        })
    })
}

/// Report the live camera view's state as the device's **display context** so the next
/// voice turn's `audio-start` tells the orchestrator a camera view is up (and which
/// camera), letting a bare "stop" / "close it" close it. The camera view's setter for the
/// general display-context mechanism (see [`set_place_context`] /
/// [`crate::engine::set_display_context`]). Carries only the camera's display name —
/// never the stream URL.
///
/// Flutter calls this when the camera view opens or closes. `active == false` clears the
/// context (idle screen); `name` is ignored then.
#[frb(sync)]
pub fn set_camera_context(active: bool, name: String) {
    crate::engine::set_display_context(camera_context(active, &name));
}

/// Push the music player's current state as this turn's display context (see
/// [`set_place_context`]), so the next turn's `audio-start` tells the orchestrator a music
/// screen is up (what's playing + which view) and the LLM can drive it with `music_screen`
/// (show now-playing / up-next / close) and answer "what's this song?".
///
/// Flutter calls this when a full music screen opens/closes or the track changes while one
/// is open. `active == false` clears the context (so another screen or the idle state wins);
/// the other fields are ignored then. `screen` ∈ `"now_playing"` / `"up_next"`.
#[frb(sync)]
pub fn set_music_context(
    active: bool,
    playing: bool,
    title: String,
    artist: String,
    screen: String,
) {
    let context = if active {
        Some(serde_json::json!({
            "kind": "music",
            "music": {
                "playing": playing,
                "title": title,
                "artist": artist,
                "screen": screen,
            },
        }))
    } else {
        None
    };
    crate::engine::set_display_context(context);
}

/// Report that the **audio-diagnostics** screen is (or is no longer) foreground as the
/// device's display context. Unlike the recipe/weather/place screens — which enrich the
/// LLM turn — this context makes the next voice turn **transcription-only**: the
/// orchestrator echoes the STT transcript to the device for on-screen display and then
/// stops, never running the LLM/TTS. It carries no state (the bare `kind` is the signal).
///
/// The diagnostics screen's setter for the general display-context mechanism (see
/// [`set_recipe_context`] / [`crate::engine::set_display_context`]). Flutter calls it with
/// `active == true` when the Audio Diagnostics screen opens and `active == false` when it
/// closes (clearing the context back to an idle screen).
#[frb(sync)]
pub fn set_diagnostics_context(active: bool) {
    let screen = if active {
        Some(serde_json::json!({ "kind": "diagnostics" }))
    } else {
        None
    };
    crate::engine::set_display_context(screen);
}

/// Report that the **voice-enrollment** screen is foreground (SpeakerEnrollmentPlan.md
/// Phase 2) as the device's display context, so the next voice turn's `audio-start`
/// routes the captured speech to the orchestrator's enrollment accumulator instead of
/// the assistant. Like diagnostics, this is a **suppressing** context — no LLM/TTS — but
/// it carries the session grouping the captures, the name being enrolled, the sample
/// index (progress), and the `phase` (`"sample"` to train, `"verify"` for the read-only
/// recognition check after commit).
///
/// Flutter sets it (`active == true`) just before each phrase capture and clears it
/// (`active == false`) when the enroll screen closes. The enroll screen reuses the
/// ordinary wake-word turn for capture, so there is no second audio path.
#[frb(sync)]
pub fn set_enroll_context(
    active: bool,
    session: String,
    name: String,
    sample_index: u32,
    phase: String,
) {
    let screen = if active {
        Some(serde_json::json!({
            "kind": "enroll",
            "enroll": {
                "session": session,
                "name": name,
                "sample_index": sample_index,
                "phase": phase,
            },
        }))
    } else {
        None
    };
    crate::engine::set_display_context(screen);
}

/// Report the device's **font-scaling context** so the next voice turn's `audio-start`
/// carries it to the orchestrator as the `screen.font` sibling (orthogonal to the
/// foreground widget, like `screen.timers`). Lets "increase font" / "decrease font"
/// resolve only when a resizable surface is on screen (`scalable`), and lets the assistant
/// say when the text is already at the maximum/minimum. `scale` is the current global
/// multiplier (1.0 = unscaled). Flutter calls this at startup and after each adjustment.
#[frb(sync)]
pub fn set_font_context(scalable: bool, scale: f32, at_min: bool, at_max: bool) {
    crate::engine::set_font_context(Some(serde_json::json!({
        "scalable": scalable,
        "scale": scale,
        "at_min": at_min,
        "at_max": at_max,
    })));
}

// ---------------------------------------------------------------------------
// Proactive notifications (Approach A, visual-only). A persistent channel the
// device dials to the orchestrator and holds open, receiving pushed
// `anamanti-notify` frames *without* a voice turn (architecture.md §4). Rust owns
// the socket + reconnect/backoff; Flutter consumes `NotifyEvent`s and renders a
// banner on the idle screen. This runs alongside — and independently of — the
// wake-word engine, on its own thread + runtime.
// ---------------------------------------------------------------------------

/// Config for the persistent notify channel. The orchestrator is discovered over
/// mDNS at connect time (same as the voice path), so only the pin, the browse
/// timeout, and this display's id are configured here.
pub struct NotifyConfig {
    /// Stable selection key (`instance_id` TXT) of the pinned orchestrator; empty =
    /// "Auto" (first available). Mirrors [`WakeWordConfig::orchestrator_key`] so the
    /// notify channel targets the same Mac the voice path does.
    pub orchestrator_key: String,
    /// Seconds to browse `_wyoming._tcp` before falling back to the cached host
    /// (0 = built-in default).
    pub discovery_timeout_secs: u64,
    /// A stable identifier for this display, sent in the `anamanti-hello` frame so the
    /// orchestrator can key notifications per device (may be empty).
    pub device_id: String,
    /// A human-friendly label for this display (e.g. "Kitchen"), sent alongside
    /// `device_id` in the `anamanti-hello` frame so the Core can name it (may be empty).
    pub device_name: String,
    /// This display's room mode (`"kitchen"` / `"office"` / `"bedroom"`), sent as the
    /// optional `room_mode` of the notify `anamanti-hello` so the Core can find a room's
    /// display (empty = not sent).
    pub room_mode: String,
}

/// One push on the notify channel, streamed to Flutter. Modeled as a flat struct (like
/// [`WakeWordEvent`]) so the FRB boundary stays dependency-free. `kind` is
/// `"notification"` (a banner: `id`/`priority`/`title`/`body`, plus `items_json` when it
/// is a "While you were busy" summary) or `"quiet_time"` (the household quiet time:
/// `quiet_until_ms`, 0 = none; issue #213).
#[derive(Clone)]
pub struct NotifyEvent {
    /// `"notification"` or `"quiet_time"`.
    pub kind: String,
    /// Stable notification id (for dedup / dismiss on the UI side).
    pub id: String,
    /// `"info"` | `"reminder"` | `"alert"` — drives the banner styling.
    pub priority: String,
    /// Short headline.
    pub title: String,
    /// Body text.
    pub body: String,
    /// The held notifications of a summary, as a JSON array of `{id, priority, title,
    /// body, at_ms}`; empty for an ordinary notification.
    pub items_json: String,
    /// When the household quiet time ends (epoch ms), 0 for none (`kind ==
    /// "quiet_time"`).
    pub quiet_until_ms: i64,
}

/// A running persistent push channel (notify / weather / music): its stop flag and
/// worker thread.
struct ChannelHandle {
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// Where a channel's [`ChannelHandle`] lives between `start_*` and `stop_*`.
type ChannelSlot = std::sync::OnceLock<std::sync::Mutex<Option<ChannelHandle>>>;

static NOTIFY: ChannelSlot = std::sync::OnceLock::new();
static WEATHER: ChannelSlot = std::sync::OnceLock::new();
static MUSIC: ChannelSlot = std::sync::OnceLock::new();
static WAKEWORD: ChannelSlot = std::sync::OnceLock::new();
static TIMERS: ChannelSlot = std::sync::OnceLock::new();

/// Start a persistent push channel on its own thread + current-thread runtime, replacing
/// any channel already in `slot` (so it can be restarted when the pinned orchestrator
/// changes). `run` gets the endpoint cache, the resolved discovery timeout, the pin
/// (`None` = Auto) and the stop flag, and drives the channel until stopped.
fn start_channel<F, Fut>(
    slot: &'static ChannelSlot,
    label: &'static str,
    orchestrator_key: &str,
    discovery_timeout_secs: u64,
    run: F,
) -> anyhow::Result<()>
where
    F: FnOnce(
            crate::wyoming::EndpointCache,
            std::time::Duration,
            Option<String>,
            std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = ()>,
{
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    stop_channel(slot);

    let timeout = if discovery_timeout_secs == 0 {
        crate::wyoming::DEFAULT_DISCOVERY_TIMEOUT
    } else {
        std::time::Duration::from_secs(discovery_timeout_secs)
    };
    let key = Some(orchestrator_key.trim().to_string()).filter(|k| !k.is_empty());
    let running = Arc::new(AtomicBool::new(true));
    let loop_running = running.clone();
    let join = std::thread::Builder::new()
        .name(format!("{label}-channel"))
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("{label} channel: could not build runtime: {e:#}");
                    return;
                }
            };
            rt.block_on(run(
                crate::wyoming::EndpointCache::new(),
                timeout,
                key,
                loop_running,
            ));
        })?;

    *slot.get_or_init(Default::default).lock().unwrap() = Some(ChannelHandle {
        running,
        join: Some(join),
    });
    Ok(())
}

/// Stop the channel in `slot` (if any) and join its thread. Idempotent.
fn stop_channel(slot: &ChannelSlot) {
    use std::sync::atomic::Ordering;
    let handle = slot.get().and_then(|m| m.lock().unwrap().take());
    if let Some(mut h) = handle {
        h.running.store(false, Ordering::SeqCst);
        if let Some(join) = h.join.take() {
            let _ = join.join();
        }
    }
}

/// Open the persistent proactive-notification channel and stream pushed
/// notifications to Dart. Replaces any channel already running (so it can be
/// restarted when the pinned orchestrator changes). The channel dials the pinned
/// orchestrator and reconnects with backoff for the life of the subscription. It also
/// opens the household timers channel (`role=timers`) beside it.
pub fn start_notify_channel(
    config: NotifyConfig,
    sink: StreamSink<NotifyEvent>,
) -> anyhow::Result<()> {
    let NotifyConfig {
        orchestrator_key,
        discovery_timeout_secs,
        device_id,
        device_name,
        room_mode,
    } = config;
    // Remember this display's id for the per-turn `audio-start` + music-control stamps.
    crate::engine::set_device_id(&device_id);
    // The household timers ride their own channel, opened and closed with this one so
    // the Dart API is unchanged (plans/TimersPlan.md).
    {
        let device_id = device_id.clone();
        let device_name = device_name.clone();
        start_channel(
            &TIMERS,
            "timers",
            &orchestrator_key,
            discovery_timeout_secs,
            move |cache, timeout, key, running| async move {
                crate::wyoming::timers_channel::run(
                    &cache,
                    timeout,
                    key,
                    device_id,
                    device_name,
                    running,
                    // This display's "Cancel timer" dismissals and alarm snoozes/stops,
                    // up to the Core.
                    vec![
                        crate::engine::timer::dismiss_outbound(),
                        crate::engine::alarm::actions_outbound(),
                    ],
                    // The household lists: run this display's timers and alarms from them.
                    |push| {
                        match push {
                            crate::wyoming::timers_channel::TimersPush::Timers(t) => {
                                crate::engine::timer::apply_core_timers(t)
                            }
                            crate::wyoming::timers_channel::TimersPush::Alarms(a) => {
                                crate::engine::alarm::apply_core_alarms(a)
                            }
                        }
                        true
                    },
                )
                .await
            },
        )?;
    }
    start_channel(
        &NOTIFY,
        "notify",
        &orchestrator_key,
        discovery_timeout_secs,
        move |cache, timeout, key, running| async move {
            crate::wyoming::notify::run(
                &cache,
                timeout,
                key,
                device_id,
                device_name,
                room_mode,
                running,
                move |push| {
                    let event = match push {
                        crate::wyoming::notify::NotifyPush::Note(note) => NotifyEvent {
                            kind: "notification".into(),
                            items_json: if note.items.is_empty() {
                                String::new()
                            } else {
                                serde_json::to_string(&note.items).unwrap_or_default()
                            },
                            id: note.id,
                            priority: note.priority,
                            title: note.title,
                            body: note.body,
                            quiet_until_ms: 0,
                        },
                        crate::wyoming::notify::NotifyPush::QuietTime(until) => NotifyEvent {
                            kind: "quiet_time".into(),
                            id: String::new(),
                            priority: String::new(),
                            title: String::new(),
                            body: String::new(),
                            items_json: String::new(),
                            quiet_until_ms: until.unwrap_or(0),
                        },
                    };
                    sink.add(event).is_ok()
                },
            )
            .await
        },
    )
}

/// Stop the proactive-notification channel (if any) and join its thread. Idempotent.
pub fn stop_notify_channel() {
    stop_channel(&NOTIFY);
    stop_channel(&TIMERS);
}

// ---------------------------------------------------------------------------
// Ambient weather channel. A persistent channel the device dials to the
// orchestrator (twin of the notify channel), receiving periodic
// `anamanti-weather` current-conditions pushes *without* a voice turn, so the
// small icon + temperature beside the idle clock stay fresh. Rust owns the
// socket + reconnect/backoff; Flutter consumes `WeatherPush`es. Runs on its own
// thread + runtime, alongside the wake-word engine and notify channel.
// ---------------------------------------------------------------------------

/// Config for the persistent weather channel. Mirrors [`NotifyConfig`]; the
/// orchestrator is discovered over mDNS at connect time.
pub struct WeatherConfig {
    /// Stable selection key (`instance_id` TXT) of the pinned orchestrator; empty =
    /// "Auto". Mirrors [`WakeWordConfig::orchestrator_key`].
    pub orchestrator_key: String,
    /// Seconds to browse `_wyoming._tcp` before falling back to the cached host
    /// (0 = built-in default).
    pub discovery_timeout_secs: u64,
    /// A stable identifier for this display, sent in the `anamanti-hello` frame.
    pub device_id: String,
    /// A human-friendly label for this display (e.g. "Kitchen"), sent alongside
    /// `device_id` in the `anamanti-hello` frame (may be empty).
    pub device_name: String,
}

/// One ambient push from the orchestrator, streamed to Flutter. For `kind ==
/// "weather"`, `report_json` is the serialized weather report (location_label, units,
/// current{…}, daily[]); the UI decodes it for the clock indicator (and refreshes the
/// full screen if it's open). For `kind == "agenda"` it is the household's next
/// calendar event as `{"title","start_ms"}` JSON, or empty for "nothing coming up" (the
/// clock face's next-event slot). Flat struct so the FRB boundary stays dependency-free.
#[derive(Clone)]
pub struct WeatherPush {
    pub kind: String,
    pub report_json: String,
}

/// Open the persistent ambient-weather channel and stream pushed reports to Dart.
/// Replaces any channel already running (so it can be restarted when the pinned
/// orchestrator changes). Dials the pinned orchestrator and reconnects with backoff
/// for the life of the subscription.
pub fn start_weather_channel(
    config: WeatherConfig,
    sink: StreamSink<WeatherPush>,
) -> anyhow::Result<()> {
    let WeatherConfig {
        orchestrator_key,
        discovery_timeout_secs,
        device_id,
        device_name,
    } = config;
    // Remember this display's id for the per-turn `audio-start` + music-control stamps.
    crate::engine::set_device_id(&device_id);
    start_channel(
        &WEATHER,
        "weather",
        &orchestrator_key,
        discovery_timeout_secs,
        move |cache, timeout, key, running| async move {
            crate::wyoming::weather::run(
                &cache,
                timeout,
                key,
                device_id,
                device_name,
                running,
                move |push| {
                    let (kind, report_json) = match push {
                        crate::wyoming::weather::AmbientPush::Weather(j) => ("weather", j),
                        crate::wyoming::weather::AmbientPush::Agenda(j) => ("agenda", j),
                    };
                    sink.add(WeatherPush {
                        kind: kind.to_string(),
                        report_json,
                    })
                    .is_ok()
                },
            )
            .await
        },
    )
}

/// Stop the ambient-weather channel (if any) and join its thread. Idempotent.
pub fn stop_weather_channel() {
    stop_channel(&WEATHER);
}

// ---------------------------------------------------------------------------
// Music now-playing channel. A persistent channel the device dials to the
// orchestrator (twin of the weather channel), receiving `anamanti-music` pushes
// *without* a voice turn, so the music screen reflects the current track + up-next
// queue live. Rust owns the socket + reconnect/backoff; Flutter consumes
// `MusicPush`es. Transport/volume button taps go back the other way via
// [`music_control`] (a short-lived control round-trip, not this channel).
// ---------------------------------------------------------------------------

/// Config for the persistent music channel. Mirrors [`WeatherConfig`]; the orchestrator
/// is discovered over mDNS at connect time.
pub struct MusicConfig {
    /// Stable selection key (`instance_id` TXT) of the pinned orchestrator; empty =
    /// "Auto". Mirrors [`WakeWordConfig::orchestrator_key`].
    pub orchestrator_key: String,
    /// Seconds to browse `_wyoming._tcp` before falling back to the cached host
    /// (0 = built-in default).
    pub discovery_timeout_secs: u64,
    /// A stable identifier for this display, sent in the `anamanti-hello` frame.
    pub device_id: String,
    /// A human-friendly label for this display (e.g. "Kitchen"), sent alongside
    /// `device_id` in the `anamanti-hello` frame (may be empty).
    pub device_name: String,
}

/// One now-playing push from the orchestrator, streamed to Flutter. `now_playing_json`
/// is the serialized snapshot (track_title, artist, album, artwork_uri, position_secs,
/// duration_secs, volume_percent, next_up[]); an **empty string** means "dismiss"
/// (nothing is playing — close the music screen). Flat struct so the FRB boundary stays
/// dependency-free.
#[derive(Clone)]
pub struct MusicPush {
    pub now_playing_json: String,
}

/// Open the persistent music now-playing channel and stream pushed snapshots to Dart.
/// Replaces any channel already running (so it can be restarted when the pinned
/// orchestrator changes). Dials the pinned orchestrator and reconnects with backoff for
/// the life of the subscription.
pub fn start_music_channel(config: MusicConfig, sink: StreamSink<MusicPush>) -> anyhow::Result<()> {
    let MusicConfig {
        orchestrator_key,
        discovery_timeout_secs,
        device_id,
        device_name,
    } = config;
    // Remember this display's id for the per-turn `audio-start` + music-control stamps.
    crate::engine::set_device_id(&device_id);
    start_channel(
        &MUSIC,
        "music",
        &orchestrator_key,
        discovery_timeout_secs,
        move |cache, timeout, key, running| async move {
            crate::wyoming::music::run(
                &cache,
                timeout,
                key,
                device_id,
                device_name,
                running,
                move |now_playing_json| sink.add(MusicPush { now_playing_json }).is_ok(),
            )
            .await
        },
    )
}

/// Stop the music now-playing channel (if any) and join its thread. Idempotent.
pub fn stop_music_channel() {
    stop_channel(&MUSIC);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_context_carries_only_the_camera_name() {
        let screen = camera_context(true, "Front Door").expect("active => Some");
        assert_eq!(screen["kind"], "camera");
        assert_eq!(screen["camera"]["name"], "Front Door");
        // The context never carries the stream URL (it embeds NVR credentials).
        assert_eq!(screen["camera"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn camera_context_clears_when_inactive() {
        assert!(camera_context(false, "Front Door").is_none());
    }

    #[test]
    fn camera_events_ride_the_recipe_action_carrier() {
        let show = WakeWordEvent::show_camera("Front Door".to_string());
        assert!(matches!(show.kind, WakeWordEventKind::ShowCamera));
        assert_eq!(show.recipe_action, "Front Door");
        let dismiss = WakeWordEvent::dismiss_camera();
        assert!(matches!(dismiss.kind, WakeWordEventKind::DismissCamera));
        assert!(dismiss.recipe_action.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Custom wake-word channel. A persistent channel the device dials to the Core
// (twin of the weather channel), receiving the household's chosen wake word on
// connect and whenever it changes, plus training progress
// (`plans/WakeWordTrainingPlan.md`). Rust owns the socket + reconnect; Flutter
// consumes `WakeWordPush`es and downloads/switches models itself.
// ---------------------------------------------------------------------------

/// Config for the persistent wake-word channel. Mirrors [`WeatherConfig`].
pub struct WakeWordChannelConfig {
    pub orchestrator_key: String,
    pub discovery_timeout_secs: u64,
    pub device_id: String,
    pub device_name: String,
}

/// One push: `kind` is `"active"` (the household's wake word: `id` — null for the
/// built-in one — `phrase`, `version`, `sha256`, `threshold`, `active_threshold`)
/// or `"progress"` (`project_id`, `state`, `stage`, `progress`, `message`), with the
/// frame's data as `json`.
#[derive(Clone)]
pub struct WakeWordPush {
    pub kind: String,
    pub json: String,
}

/// Open the persistent wake-word channel and stream its pushes to Dart. Replaces
/// any channel already running.
pub fn start_wakeword_channel(
    config: WakeWordChannelConfig,
    sink: StreamSink<WakeWordPush>,
) -> anyhow::Result<()> {
    let WakeWordChannelConfig {
        orchestrator_key,
        discovery_timeout_secs,
        device_id,
        device_name,
    } = config;
    start_channel(
        &WAKEWORD,
        "wakeword",
        &orchestrator_key,
        discovery_timeout_secs,
        move |cache, timeout, key, running| async move {
            crate::wyoming::wakeword_channel::run(
                &cache,
                timeout,
                key,
                device_id,
                device_name,
                running,
                move |u| {
                    sink.add(WakeWordPush {
                        kind: u.kind.to_string(),
                        json: u.json,
                    })
                    .is_ok()
                },
            )
            .await
        },
    )
}

/// Stop the wake-word channel (if any) and join its thread. Idempotent.
pub fn stop_wakeword_channel() {
    stop_channel(&WAKEWORD);
}
