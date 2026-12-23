//! Bridge from the (`!Send`, real-time) capture/playback thread to the async
//! Wyoming turn (Plan.MD §3, Phases 3 & 5; architecture.md §4).
//!
//! The engine's capture/inference loop runs on a dedicated std thread because the
//! `cpal` streams are `!Send`. The Wyoming client, by contrast, is async `tokio`
//! networking. [`Network`] owns a small single-worker tokio runtime and marshals
//! between the two worlds:
//!
//! - On a wake-word detection the capture thread calls [`Network::on_wake_word`].
//!   If no turn is active it spawns one: resolve the host over mDNS → dial → run
//!   the [`crate::wyoming`] state machine. If a turn *is* active, the call is a
//!   **barge-in**: it flushes playback, interrupts the running turn, and requests
//!   a fresh turn once the current one tears down (Plan.MD §3, Phase 5).
//! - While a turn is active the capture thread calls [`Network::push_pcm`] with
//!   each resampled 16 kHz block; the samples are forwarded over a bounded channel
//!   to the turn task, which frames them as Wyoming `audio-chunk`s.
//! - Returned TTS audio is handed to the shared [`PlaybackSink`] so the same
//!   `cpal` layer that captured the mic plays the reply back.
//! - Turn progress (connecting / streaming / transcript / reply-token / speaking /
//!   disconnected) is emitted to Dart on the same [`StreamSink`] as wake-word
//!   events.
//!
//! Full-duplex is preserved: wake-word scoring keeps running on the capture thread
//! throughout a turn (the engine raises the confidence threshold while
//! `is_active()` — the AEC-interim mitigation).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::runtime::{Handle, Runtime};
use tokio::sync::mpsc;

use crate::api::engine::{WakeWordConfig, WakeWordEvent};
use crate::audio::playback::PlaybackSink;
use crate::engine::timer::TimerManager;
use crate::frb_generated::StreamSink;
use crate::wyoming::{
    self, AudioFormat, EndpointCache, TurnUpdate, WyomingConnection, DEFAULT_DISCOVERY_TIMEOUT,
    DEFAULT_TURN_TIMEOUT, TURN_CONNECT_ATTEMPTS, TURN_CONNECT_RETRY_PAUSE,
};
use tokio::io::{AsyncBufRead, AsyncWrite};

/// The deepest follow-up the device reopens the mic for while the wake word is off
/// (touch only — the Bedroom default — a meeting, sleep hours, the Mute key). The Core
/// asks to listen after every spoken reply and, with `follow_up.max_chain` 0 (its
/// default), never stops asking, so without this cap room talk or a TV heard in one
/// follow-up window would keep a conversation going with no further touch. The one
/// follow-up after a touch turn is part of that turn (the person just touched the
/// screen; the "listening for your reply" cue shows); a reply to it needs a new touch.
pub const MAX_FOLLOWUP_DEPTH_WAKE_OFF: u32 = 1;

/// Whether the device reopens the mic for a follow-up of chain `depth` (`0` = none was
/// asked for), given whether the wake word is listening right now.
fn follow_up_allowed(depth: u32, wake_listening: bool) -> bool {
    depth > 0 && (wake_listening || depth <= MAX_FOLLOWUP_DEPTH_WAKE_OFF)
}

/// Whether a finished turn's drain watcher reopens the mic for the follow-up of chain
/// `depth` the Core asked for (issue #206 follow-up). [`follow_up_allowed`] decides the
/// depth rules; on top of that a touch to stop listening (`stopped`) ends the
/// conversation, and a pending barge-in restart (`pending_restart`) has already started
/// the next turn, so neither may reopen the mic.
fn reopen_for_follow_up(
    depth: u32,
    wake_listening: bool,
    stopped: bool,
    pending_restart: bool,
) -> bool {
    follow_up_allowed(depth, wake_listening) && !stopped && !pending_restart
}

/// Whether a turn interrupted while still dialling reports its normal end
/// (`Disconnected("turn complete")`) (issue #206 follow-up). Only a touch to stop
/// listening does (`stopped`, no restart), so the UI leaves "connecting" for idle. A
/// barge-in (`pending_restart`) hands over to its restart turn, and the engine shutting
/// down (`Drop` clears `pending_restart` without setting `stopped`) must not look like a
/// turn that finished normally.
fn abandoned_dial_reports_end(stopped: bool, pending_restart: bool) -> bool {
    stopped && !pending_restart
}

/// How an ordinary turn was started (issue #206). Stamped as `wake` on the turn's
/// `audio-start` ([`WakeSource::wire`]) so the Core's Conversations can tell a
/// touch-started turn from a wake-word one; otherwise the two turns are identical. A
/// follow-up turn (the device reopened the mic after a reply) has no source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeSource {
    /// The wake word fired.
    Word,
    /// A long-press, the on-screen mic button, or a touch barge-in during a reply.
    Touch,
}

impl WakeSource {
    /// The `audio-start` `wake` value: `"word"` / `"touch"`.
    pub fn wire(self) -> &'static str {
        match self {
            WakeSource::Word => wyoming::protocol::WAKE_WORD,
            WakeSource::Touch => wyoming::protocol::WAKE_TOUCH,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            WakeSource::Word => 0,
            WakeSource::Touch => 1,
        }
    }

    fn from_u8(v: u8) -> Self {
        if v == 1 {
            WakeSource::Touch
        } else {
            WakeSource::Word
        }
    }
}

/// Depth of the capture→turn PCM channel (in blocks). A handful of ~256 ms worth
/// of blocks absorbs network jitter; on overflow the newest block is dropped
/// rather than back-pressuring the real-time capture thread.
const PCM_CHANNEL_DEPTH: usize = 32;

/// How often the post-turn watcher polls the playback ring to see whether the reply
/// audio has finished draining (so the UI can drop the on-screen text).
const PLAYBACK_DRAIN_POLL: Duration = Duration::from_millis(100);

/// Safety cap on the drain watch. The playback ring holds at most a handful of tens
/// of seconds of audio, so if it hasn't drained by now the stream is wedged; emit
/// `SpeakingDone` anyway rather than leak the task or pin the text on screen forever.
const PLAYBACK_DRAIN_CAP: Duration = Duration::from_secs(45);

/// State shared between the capture thread and every (possibly restarted) turn
/// task. Held in an `Arc` so a barge-in restart, spawned from the finishing
/// turn's own cleanup, can re-enter [`Shared::spawn_turn`].
struct Shared {
    sink: StreamSink<WakeWordEvent>,
    cache: Arc<EndpointCache>,
    /// True while a turn task is in flight (gates re-triggers + PCM forwarding).
    /// Shared with the timer manager so a ringing alarm holds its repeats mid-turn.
    active: Arc<AtomicBool>,
    /// Sender to the current turn's PCM channel, present only while active.
    pcm_tx: Mutex<Option<mpsc::Sender<Vec<i16>>>>,
    /// Barge-in signal to the current turn, present only while active.
    interrupt_tx: Mutex<Option<mpsc::Sender<()>>>,
    /// Set when a wake word (or a touch) barges in mid-turn; the finishing turn starts
    /// a fresh one when it sees this.
    pending_restart: AtomicBool,
    /// The [`WakeSource`] of the barge-in that set [`Self::pending_restart`], so the
    /// restarted turn is stamped with how the user actually started it.
    pending_wake: AtomicU8,
    /// Set by [`Network::stop_turn`] (touch to stop listening): the user ended the
    /// conversation, so no follow-up listen may reopen the mic after it, even one the
    /// Core asked for before the stop. Cleared when the user next starts a turn
    /// ([`Network::on_wake_word`]).
    stopped: AtomicBool,
    /// Speaker playback sink for returned TTS frames (absent if no output device).
    playback: Option<Arc<PlaybackSink>>,
    discovery_timeout: Duration,
    turn_timeout: Duration,
    /// Stable selection key of the pinned orchestrator; `None` = Auto (first
    /// available). Threaded into every `resolve` so voice turns hit the selected
    /// Mac (strict: stay offline if it's unreachable).
    orchestrator_key: Option<String>,
}

/// Owns the tokio runtime and the shared turn state.
pub struct Network {
    runtime: Runtime,
    /// The alarm clock's watch loop on this runtime (stopped with the engine).
    alarms: tokio::task::AbortHandle,
    shared: Arc<Shared>,
}

impl Network {
    /// Build the network bridge and its runtime. A single worker thread keeps the
    /// footprint small on the Echo Show's ~1 GB budget while still driving spawned
    /// turn tasks without an explicit `block_on`. `playback`, when present, is the
    /// shared sink used to play returned TTS audio.
    pub fn new(
        config: &WakeWordConfig,
        sink: StreamSink<WakeWordEvent>,
        playback: Option<Arc<PlaybackSink>>,
    ) -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("wyoming-net")
            .enable_all()
            .build()?;

        let discovery_timeout = match config.discovery_timeout_secs {
            0 => DEFAULT_DISCOVERY_TIMEOUT,
            n => Duration::from_secs(n),
        };
        let turn_timeout = match config.turn_timeout_secs {
            0 => DEFAULT_TURN_TIMEOUT,
            n => Duration::from_secs(n),
        };
        // Empty selection key = Auto (first available orchestrator).
        let orchestrator_key = {
            let k = config.orchestrator_key.trim();
            if k.is_empty() {
                None
            } else {
                Some(k.to_string())
            }
        };

        // Shared mDNS endpoint cache: used both by the turn path and by a fired
        // timer voicing its announcement through the orchestrator.
        let cache = Arc::new(EndpointCache::new());
        let active = Arc::new(AtomicBool::new(false));

        // The timer manager shares the event sink + playback and spawns countdown
        // tasks on this runtime (so they outlive any single turn's socket). It also
        // shares the endpoint cache so a fired timer can reach the orchestrator for
        // its Piper "Time's up …" announcement (bell-only when offline).
        let timers = TimerManager::new(
            sink.clone(),
            playback.clone(),
            runtime.handle().clone(),
            cache.clone(),
            discovery_timeout,
            orchestrator_key.clone(),
            active.clone(),
        );
        // Publish it so the Core's timer list (notify channel) and the display's "Cancel
        // timer" button reach it.
        crate::engine::timer::set_manager(Some(timers));
        // The alarm clock (issue #212): schedules and rings this display's alarms from
        // the saved list, on this runtime, with the same sink, speaker and Core path.
        let alarms = crate::engine::alarm::AlarmManager::new(
            sink.clone(),
            playback.clone(),
            runtime.handle().clone(),
            cache.clone(),
            discovery_timeout,
            orchestrator_key.clone(),
            active.clone(),
        )
        .spawn();

        Ok(Self {
            runtime,
            alarms,
            shared: Arc::new(Shared {
                sink,
                cache,
                active,
                pcm_tx: Mutex::new(None),
                interrupt_tx: Mutex::new(None),
                pending_restart: AtomicBool::new(false),
                pending_wake: AtomicU8::new(WakeSource::Word.to_u8()),
                stopped: AtomicBool::new(false),
                playback,
                discovery_timeout,
                turn_timeout,
                orchestrator_key,
            }),
        })
    }

    /// Whether a Wyoming turn is currently in flight. The engine uses this to pick
    /// the (higher) active wake-word threshold and to decide whether to forward
    /// PCM.
    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::SeqCst)
    }

    /// Called by the capture thread when the wake word fires, or when the user starts
    /// a turn by touch (`source` = [`WakeSource::Touch`], issue #206) — the two take
    /// exactly the same path; only the `wake` stamp on the `audio-start` differs.
    ///
    /// **Always flush playback first.** The orchestrator relays a whole reply faster
    /// than real-time, so a turn reaches `Idle` (its TTS `audio-stop` arrives) within
    /// a second or two, while the audio itself keeps playing out of the multi-second
    /// playback ring for much longer. So a wake word spoken *while the reply is still
    /// audible* usually lands when no turn is technically active — yet the user
    /// clearly means "stop talking and listen." Clearing the playback ring on every
    /// wake word makes that barge-in feel instant whether or not a turn is in flight.
    ///
    /// If a turn *is* still active (STT/relay window), also interrupt it (sending the
    /// `anamanti-interrupt` frame so the orchestrator aborts generation/TTS) and
    /// request a restart so the finishing turn spawns a fresh one.
    pub fn on_wake_word(&self, source: WakeSource) {
        // Silence any in-flight or still-draining reply immediately.
        if let Some(pb) = &self.shared.playback {
            pb.clear();
        }
        // The user is talking again: an earlier stop no longer holds back follow-ups.
        self.shared.stopped.store(false, Ordering::SeqCst);

        if self
            .shared
            .active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            // A wake word always starts an ordinary turn (depth 0), never a follow-up.
            Shared::spawn_turn(
                self.shared.clone(),
                self.runtime.handle().clone(),
                Some(source),
                0,
                0,
            );
        } else {
            self.shared
                .pending_wake
                .store(source.to_u8(), Ordering::SeqCst);
            self.shared.pending_restart.store(true, Ordering::SeqCst);
            if let Some(tx) = self.shared.interrupt_tx.lock().unwrap().as_ref() {
                let _ = tx.try_send(());
            }
        }
    }

    /// Touch to stop listening (issue #206 follow-up): end the turn in progress with no
    /// restart and no follow-up. Flushes playback, cancels any pending barge-in restart
    /// and, if a turn is active, interrupts it exactly like a barge-in does — so the turn
    /// sends `anamanti-interrupt`, stops its audio, reports its normal end
    /// (`Disconnected("turn complete")`) and drops the socket. The Core drops the turn if
    /// the stop arrives before it acts on the transcript (it waits briefly for the
    /// device's `audio-stop` before running any fast path or the LLM). Interrupted while
    /// still resolving or dialling (the interrupt waits queued for the dial), nothing was
    /// sent and the turn reports the same end ([`run_turn_task`]). A no-op on the
    /// network when no turn is active, apart from holding back a pending follow-up.
    pub fn stop_turn(&self) {
        if let Some(pb) = &self.shared.playback {
            pb.clear();
        }
        // Before the interrupt, so the finishing turn sees no restart and no follow-up.
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.shared.pending_restart.store(false, Ordering::SeqCst);
        if self.is_active() {
            if let Some(tx) = self.shared.interrupt_tx.lock().unwrap().as_ref() {
                let _ = tx.try_send(());
            }
        }
    }

    /// Forward a resampled 16 kHz mono block to the active turn, if any. Never
    /// blocks the capture thread: a full or closed channel just drops the block.
    pub fn push_pcm(&self, samples: &[i16]) {
        if !self.is_active() {
            return;
        }
        if let Some(tx) = self.shared.pcm_tx.lock().unwrap().as_ref() {
            let _ = tx.try_send(samples.to_vec());
        }
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        crate::engine::timer::set_manager(None);
        self.alarms.abort();
        // Signal any in-flight turn to stop forwarding + restart, then let the
        // runtime drop abort outstanding tasks. `shutdown_background` (implicit on
        // `Runtime` drop) avoids blocking the engine thread on a parked socket read.
        self.shared.active.store(false, Ordering::SeqCst);
        self.shared.pending_restart.store(false, Ordering::SeqCst);
        *self.shared.pcm_tx.lock().unwrap() = None;
        if let Some(tx) = self.shared.interrupt_tx.lock().unwrap().as_ref() {
            let _ = tx.try_send(());
        }
    }
}

impl Shared {
    /// Spawn one turn task on `handle`, wiring up its PCM + interrupt channels. On
    /// completion it clears the per-turn state and, if a barge-in requested a
    /// restart, immediately spawns the next turn. `followup_depth` is 0 for an
    /// ordinary turn and >0 for a follow-up turn the device auto-opened after a reply
    /// (stamped, with `followup_wait_secs`, on the turn's `audio-start`). `wake` is how
    /// an ordinary turn was started (`None` for a follow-up).
    fn spawn_turn(
        shared: Arc<Self>,
        handle: Handle,
        wake: Option<WakeSource>,
        followup_depth: u32,
        followup_wait_secs: u32,
    ) {
        let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(PCM_CHANNEL_DEPTH);
        let (int_tx, int_rx) = mpsc::channel::<()>(1);
        *shared.pcm_tx.lock().unwrap() = Some(pcm_tx);
        *shared.interrupt_tx.lock().unwrap() = Some(int_tx);

        let shared_task = shared.clone();
        handle.spawn(async move {
            run_turn_task(
                &shared_task,
                pcm_rx,
                int_rx,
                wake,
                followup_depth,
                followup_wait_secs,
            )
            .await;
            *shared_task.pcm_tx.lock().unwrap() = None;
            *shared_task.interrupt_tx.lock().unwrap() = None;
            shared_task.active.store(false, Ordering::SeqCst);

            // Barge-in restart: a wake word fired mid-turn → begin a fresh (ordinary)
            // turn, unless the engine is shutting down (Drop cleared `pending_restart`).
            if shared_task.pending_restart.swap(false, Ordering::SeqCst)
                && shared_task
                    .active
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                let source = WakeSource::from_u8(shared_task.pending_wake.load(Ordering::SeqCst));
                Shared::spawn_turn(shared_task.clone(), Handle::current(), Some(source), 0, 0);
            }
        });
    }
}

/// The body of one Wyoming turn: discover → connect → drive the state machine,
/// translating [`TurnUpdate`]s into Dart events and returned TTS audio into
/// playback. Errors are reported as a `Disconnected` event and swallowed so a
/// failed turn never poisons the engine.
async fn run_turn_task(
    shared: &Arc<Shared>,
    pcm_rx: mpsc::Receiver<Vec<i16>>,
    mut interrupt: mpsc::Receiver<()>,
    wake: Option<WakeSource>,
    followup_depth: u32,
    followup_wait_secs: u32,
) {
    let sink = &shared.sink;

    // A follow-up turn (the device reopened the mic after a reply, no wake word) tells
    // the UI so it can show a "listening for your reply" affordance.
    if followup_depth > 0 {
        log::info!(
            "follow-up turn: listening for input for {followup_wait_secs}s (depth {followup_depth})"
        );
        let _ = sink.add(WakeWordEvent::listening_followup());
    }

    let endpoint = match wyoming::resolve(
        &shared.cache,
        shared.discovery_timeout,
        shared.orchestrator_key.as_deref(),
    )
    .await
    {
        Ok(ep) => ep,
        Err(e) => {
            log::warn!("turn: no Wyoming host: {e}");
            let _ = sink.add(WakeWordEvent::disconnected(format!("no Wyoming host: {e}")));
            return;
        }
    };
    log::info!("turn: connecting to {endpoint}");
    let _ = sink.add(WakeWordEvent::connecting(format!(
        "connecting to {endpoint}"
    )));

    // Dial with one quick retry: a dial that times out lost its SYNs on the LAN (the
    // Core never saw it), and the next dial often gets through. The endpoint cache is
    // left alone on failure: `resolve` always browses first and uses the cache only when
    // the browse finds nothing, so clearing it here only turned the next turn's slow
    // browse into "no Wyoming host" without even trying the Core.
    let dialed = dial_turn(
        &endpoint,
        &mut interrupt,
        TURN_CONNECT_ATTEMPTS,
        TURN_CONNECT_RETRY_PAUSE,
    )
    .await;
    let mut conn = match dialed {
        // A barge-in (or the engine stopping) while dialling: nothing was sent, so just
        // end here; the barge-in's restart turn takes over at once (spawn_turn). A touch
        // to stop listening reports the turn's normal end so the UI leaves "connecting"
        // and goes back to idle; a shutdown reports nothing (`abandoned_dial_reports_end`).
        None => {
            log::info!("turn: interrupted while connecting; abandoning the dial");
            if abandoned_dial_reports_end(
                shared.stopped.load(Ordering::SeqCst),
                shared.pending_restart.load(Ordering::SeqCst),
            ) {
                let _ = sink.add(WakeWordEvent::disconnected("turn complete".to_string()));
            }
            return;
        }
        Some(Ok(c)) => c,
        Some(Err(e)) => {
            log::warn!("turn: connect failed: {e:#}");
            let _ = sink.add(WakeWordEvent::disconnected(format!("connect failed: {e}")));
            return;
        }
    };
    stamp_turn(&mut conn, wake, followup_depth, followup_wait_secs);

    // Idle watchdog for this turn: a follow-up turn keeps the mic open for the listen
    // window; give the device a small margin past it so the orchestrator's no-speech
    // finalize (at `followup_wait_secs`) ends the turn first, with this as a backstop.
    let turn_timeout = if followup_depth > 0 && followup_wait_secs > 0 {
        Duration::from_secs(followup_wait_secs as u64) + shared.turn_timeout
    } else {
        shared.turn_timeout
    };

    let playback = shared.playback.clone();
    // Set when this turn reaches SPEAKING, so we only watch for playback drain on a
    // turn that actually produced audio (see the drain watcher below).
    let spoke = AtomicBool::new(false);
    // Set when the orchestrator asks (mid-turn) to listen for a follow-up after its
    // reply: the chain depth and the listen window the follow-up turn should use. The
    // mic is reopened only after the reply audio drains (see the drain watcher below).
    let pending_followup_depth = AtomicU32::new(0);
    let pending_followup_wait = AtomicU32::new(0);
    let on_update = |update: TurnUpdate| {
        let event = match update {
            TurnUpdate::Streaming => {
                log::info!("turn: streaming mic to STT");
                WakeWordEvent::streaming()
            }
            TurnUpdate::Transcript(text) => {
                log::info!("turn: transcript {text:?}");
                WakeWordEvent::transcript(text)
            }
            TurnUpdate::ReplyToken(text) => WakeWordEvent::reply_token(text),
            TurnUpdate::Speaking => {
                log::info!("turn: speaking (TTS playback started)");
                spoke.store(true, Ordering::SeqCst);
                WakeWordEvent::speaking()
            }
            // A recipe command: surface it to the UI (which owns the recipe screen).
            // `Show` carries the recipe object, serialized to a JSON string for the
            // FRB boundary; `Dismiss` closes the screen.
            TurnUpdate::Recipe(cmd) => match cmd {
                wyoming::protocol::RecipeCommand::Show(recipe) => {
                    log::info!("turn: show recipe");
                    WakeWordEvent::show_recipe(recipe.to_string())
                }
                wyoming::protocol::RecipeCommand::Dismiss => {
                    log::info!("turn: dismiss recipe");
                    WakeWordEvent::dismiss_recipe()
                }
                wyoming::protocol::RecipeCommand::Navigate(target) => {
                    log::info!("turn: recipe navigate to {target}");
                    WakeWordEvent::recipe_navigate(target)
                }
                wyoming::protocol::RecipeCommand::Scroll(direction) => {
                    log::info!("turn: recipe scroll {direction}");
                    WakeWordEvent::recipe_scroll(direction)
                }
                wyoming::protocol::RecipeCommand::Step(step) => {
                    log::info!("turn: recipe go to step {step}");
                    WakeWordEvent::recipe_step(step)
                }
            },
            // A weather command on the voice-turn socket: surface it to the UI (which
            // owns the weather screen). `Show` opens the full screen; `Current` (also
            // pushed on the persistent channel) only refreshes the ambient indicator;
            // `Dismiss` closes the full screen.
            TurnUpdate::Weather(cmd) => match cmd {
                wyoming::protocol::WeatherCommand::Show(report) => {
                    log::info!("turn: show weather");
                    WakeWordEvent::show_weather(report.to_string())
                }
                wyoming::protocol::WeatherCommand::Current(report) => {
                    log::info!("turn: weather current refresh");
                    WakeWordEvent::weather_current(report.to_string())
                }
                wyoming::protocol::WeatherCommand::Dismiss => {
                    log::info!("turn: dismiss weather");
                    WakeWordEvent::dismiss_weather()
                }
            },
            // A place-card command relayed on the voice socket. `Show` opens the
            // full-screen card; `Dismiss` closes it. The card is UI-owned and outlives
            // the turn.
            TurnUpdate::Place(cmd) => match cmd {
                wyoming::protocol::PlaceCommand::Show(report) => {
                    log::info!("turn: show place");
                    WakeWordEvent::show_place(report.to_string())
                }
                wyoming::protocol::PlaceCommand::Dismiss => {
                    log::info!("turn: dismiss place");
                    WakeWordEvent::dismiss_place()
                }
            },
            // A camera-view command relayed on the voice socket. `Show` opens the live
            // view of the named camera (the UI then fetches the stream URL itself);
            // `Dismiss` closes it. The view is UI-owned and outlives the turn.
            TurnUpdate::Camera(cmd) => match cmd {
                wyoming::protocol::CameraCommand::Show(camera) => {
                    log::info!("turn: show camera {camera:?}");
                    WakeWordEvent::show_camera(camera)
                }
                wyoming::protocol::CameraCommand::Dismiss => {
                    log::info!("turn: dismiss camera");
                    WakeWordEvent::dismiss_camera()
                }
            },
            TurnUpdate::Music(screen) => {
                log::info!("turn: music screen -> {screen}");
                WakeWordEvent::music_screen(screen)
            }
            // A font command relayed on the voice socket: step the global font scale. The
            // UI owns + persists the scale, so just surface the direction.
            TurnUpdate::Font(cmd) => match cmd {
                wyoming::protocol::FontCommand::Adjust(direction) => {
                    log::info!("turn: font adjust {direction}");
                    WakeWordEvent::font_adjust(direction)
                }
            },
            // A voice do-not-disturb / meeting command: the UI owns those inputs.
            TurnUpdate::Dnd(cmd) => {
                log::info!("turn: do not disturb {cmd:?}");
                WakeWordEvent::do_not_disturb(dnd_command_json(cmd))
            }
            // Record the request to reopen the mic after this reply. Acted on only after
            // this turn's reply audio drains (drain watcher below), so the follow-up mic
            // never records the tail of the TTS. Nothing to add here.
            TurnUpdate::ListenFollowup(depth, wait_secs) => {
                log::info!("turn: follow-up listen requested (depth {depth}, {wait_secs}s)");
                pending_followup_depth.store(depth, Ordering::SeqCst);
                pending_followup_wait.store(wait_secs, Ordering::SeqCst);
                return;
            }
            // The orchestrator's reply to an enrollment capture (sample/verify). Surface
            // the raw JSON result to the UI (the enroll screen owns the flow + outlives
            // the turn). Does not touch the turn state machine.
            TurnUpdate::EnrollResult(json) => {
                log::info!("turn: enroll result {json}");
                WakeWordEvent::enroll_result(json)
            }
            TurnUpdate::Finished => {
                log::info!("turn: finished cleanly");
                WakeWordEvent::disconnected("turn complete".to_string())
            }
        };
        let _ = sink.add(event);
    };
    let on_audio = |pcm: &[i16], rate: u32| {
        if let Some(pb) = playback.as_ref() {
            // Spoken replies follow the reply gain (lowered during sleep hours).
            pb.submit_pcm_scaled(pcm, rate, crate::audio::playback::reply_gain());
        }
    };

    if let Err(e) = wyoming::run_turn(
        &mut conn,
        pcm_rx,
        on_update,
        on_audio,
        interrupt,
        turn_timeout,
    )
    .await
    {
        log::error!("turn error (aborting turn): {e:#}");
        let _ = sink.add(WakeWordEvent::disconnected(format!("turn error: {e}")));
    }

    // The turn has reached idle, but — because the orchestrator relays a whole reply
    // faster than real-time — the reply audio is usually still draining from the
    // playback ring for seconds after this point. The UI keeps the reply text on
    // screen until the audio actually stops, so watch the ring drain (or a barge-in
    // flush) and then emit `SpeakingDone` so the UI can remove the text. Runs
    // detached, holding no turn state, so a barge-in during drain still sees an
    // inactive turn and simply flushes.
    //
    // The same drain point gates a **follow-up listen**: if the orchestrator asked to
    // reopen the mic (`pending_followup_depth > 0`), do so with no wake word — but only
    // once the reply audio has drained, so the follow-up turn's mic never records the
    // tail of our own TTS.
    let followup = pending_followup_depth.load(Ordering::SeqCst);
    let followup_wait = pending_followup_wait.load(Ordering::SeqCst);
    let did_speak = spoke.load(Ordering::SeqCst);
    if did_speak || followup > 0 {
        let watch_shared = shared.clone();
        let playback = shared.playback.clone();
        tokio::spawn(async move {
            if let Some(pb) = &playback {
                let deadline = tokio::time::Instant::now() + PLAYBACK_DRAIN_CAP;
                while pb.pending() > 0 && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(PLAYBACK_DRAIN_POLL).await;
                }
                if did_speak {
                    let _ = watch_shared.sink.add(WakeWordEvent::speaking_done());
                }
            }

            // Reopen the mic for the follow-up. The `active` compare-exchange makes
            // this lose to a barge-in restart (which already spawned a fresh turn),
            // so we never double-start; `!pending_restart` skips it outright when a
            // barge-in is pending. With the wake word off (touch only, a meeting,
            // sleep hours) only the first follow-up after a touch is honoured. A touch
            // to stop listening (`stopped`) ends the conversation: no follow-up.
            let wake_on = crate::engine::wake_listening();
            if followup > 0 && !follow_up_allowed(followup, wake_on) {
                log::info!("follow-up: not reopening the mic (depth {followup}, wake word off)");
            }
            let stopped = watch_shared.stopped.load(Ordering::SeqCst);
            if followup > 0 && stopped {
                log::info!("follow-up: not reopening the mic (stopped by touch)");
            }
            let pending_restart = watch_shared.pending_restart.load(Ordering::SeqCst);
            if reopen_for_follow_up(followup, wake_on, stopped, pending_restart)
                && watch_shared
                    .active
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                log::info!(
                    "follow-up: reopening mic for input ({followup_wait}s, depth {followup})"
                );
                Shared::spawn_turn(
                    watch_shared.clone(),
                    Handle::current(),
                    None,
                    followup,
                    followup_wait,
                );
            }
        });
    }
}

/// The JSON the UI gets for a voice do-not-disturb command (the
/// [`WakeWordEventKind::DoNotDisturb`](crate::api::engine::WakeWordEventKind) carrier):
/// `{"set": "dnd" | "meeting", "on": bool, "until_ms"?: epoch ms}` — the `anamanti-dnd`
/// frame's own data.
fn dnd_command_json(cmd: wyoming::protocol::DndCommand) -> String {
    wyoming::protocol::WyomingEvent::dnd_command(cmd)
        .data
        .to_string()
}

/// A voice turn's socket to the Core.
type TurnConnection = WyomingConnection<
    tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
>;

/// Dial the Core for a turn ([`WyomingConnection::connect_with_retry`]), giving up as
/// soon as a barge-in (or the engine stopping) arrives on `interrupt`. With the retry a
/// black-holed dial can take ~10.5 s; a second wake word in that window must not wait it
/// out, nor cost the Core an `audio-start` followed at once by an interrupt. `None` means
/// interrupted: nothing was sent, and the in-flight dial (socket included) is dropped.
async fn dial_turn(
    endpoint: &wyoming::WyomingEndpoint,
    interrupt: &mut mpsc::Receiver<()>,
    attempts: u32,
    pause: Duration,
) -> Option<anyhow::Result<TurnConnection>> {
    tokio::select! {
        biased;
        Some(()) = interrupt.recv() => None,
        dialed = WyomingConnection::connect_with_retry(
            endpoint,
            AudioFormat::default(),
            attempts,
            pause,
        ) => Some(dialed),
    }
}

/// Stamp everything a starting turn's `audio-start` carries: how it was started
/// (`wake`), the follow-up chain depth + listen window, the display context, the font
/// context and this display's id. One function for every turn — wake word, touch and
/// follow-up — so a touch-started turn's `audio-start` can only differ from a
/// wake-word one by its `wake` value.
fn stamp_turn<R, W>(
    conn: &mut WyomingConnection<R, W>,
    wake: Option<WakeSource>,
    followup_depth: u32,
    followup_wait_secs: u32,
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // How the user started this turn (`None` on a follow-up, which has its own marker).
    conn.set_wake(wake.map(WakeSource::wire));
    // On a follow-up turn, stamp the chain depth + echo the listen window so the
    // orchestrator seeds the prompt with recent history, bounds the chain, and sizes
    // its no-speech window (no-op when depth is 0).
    conn.set_followup(followup_depth, followup_wait_secs);
    // Stamp the current display context (e.g. recipe tab/scroll state) on this turn's
    // `audio-start`, so the orchestrator's LLM knows what the display is showing and can
    // drive it (switch tabs / scroll / close). `None` on an idle screen.
    conn.set_display_context(crate::engine::display_context());
    // Stamp the orthogonal font-scaling state (`scalable` + current global scale) as
    // `screen.font`, set by the UI via `api::engine::set_font_context`, so the Core can
    // resolve "increase/decrease font" only when there's something to resize. `None`
    // (no `font` block) until the UI first reports it.
    conn.set_font_context(crate::engine::font_context());
    // Stamp this display's id so the Core knows which display is speaking (a play request
    // shows full screen here; other displays keep the small bar).
    conn.set_device_id(crate::engine::device_id());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wyoming::protocol::{read_event, types, WyomingEvent};
    use tokio::io::BufReader;

    #[test]
    fn a_voice_dnd_command_reaches_the_ui_as_its_frame_data() {
        use crate::wyoming::protocol::DndCommand;
        let json = dnd_command_json(DndCommand::Dnd {
            on: true,
            until_ms: Some(42),
        });
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "set": "dnd", "on": true, "until_ms": 42 })
        );
        let json = dnd_command_json(DndCommand::Meeting {
            on: false,
            until_ms: None,
        });
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v, serde_json::json!({ "set": "meeting", "on": false }));
    }

    /// The `audio-start` a turn started by `wake` sends, with the display's live state
    /// (device id, display context, font context) set the same way for both.
    async fn turn_audio_start(wake: Option<WakeSource>, depth: u32, wait: u32) -> WyomingEvent {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(BufReader::new(cr), cw, AudioFormat::default());
        stamp_turn(&mut conn, wake, depth, wait);
        conn.send_audio_start().await.unwrap();
        drop(conn);
        let (sr, _sw) = tokio::io::split(server_io);
        let start = read_event(&mut BufReader::new(sr)).await.unwrap().unwrap();
        assert_eq!(start.event_type, types::AUDIO_START);
        start
    }

    #[tokio::test]
    async fn a_touch_start_sends_the_wake_word_audio_start_marked_touch() {
        // The live display state both turns stamp (globals, set once for the test).
        crate::engine::set_device_id("anamanti-touchtest01");
        crate::engine::set_font_context(Some(serde_json::json!({"scalable": true, "scale": 1.0})));

        let word = turn_audio_start(Some(WakeSource::Word), 0, 0).await;
        let touch = turn_audio_start(Some(WakeSource::Touch), 0, 0).await;

        assert_eq!(word.data["wake"], serde_json::json!("word"));
        assert_eq!(touch.data["wake"], serde_json::json!("touch"));
        assert_eq!(
            touch.data["device_id"],
            serde_json::json!("anamanti-touchtest01")
        );
        // Apart from `wake`, the two frames are identical.
        let strip = |mut ev: WyomingEvent| {
            ev.data.as_object_mut().unwrap().remove("wake");
            ev
        };
        assert_eq!(strip(touch), strip(word));
    }

    #[tokio::test]
    async fn a_follow_up_turn_carries_no_wake_source() {
        let follow = turn_audio_start(None, 1, 10).await;
        assert!(follow.data.get("wake").is_none());
        assert_eq!(follow.data["followup_depth"], serde_json::json!(1));
    }

    #[test]
    fn with_the_wake_word_off_only_the_first_follow_up_reopens_the_mic() {
        // Nothing asked for: never.
        assert!(!follow_up_allowed(0, true));
        assert!(!follow_up_allowed(0, false));
        // Wake word listening: the Core's chain is honoured as before.
        for depth in 1..=5 {
            assert!(follow_up_allowed(depth, true), "depth {depth}");
        }
        // Touch only (Bedroom): the follow-up right after the touch turn, no further.
        assert!(follow_up_allowed(1, false));
        for depth in 2..=5 {
            assert!(!follow_up_allowed(depth, false), "depth {depth}");
        }
    }

    fn loopback_endpoint(port: u16) -> wyoming::WyomingEndpoint {
        wyoming::WyomingEndpoint {
            address: std::net::IpAddr::from([127, 0, 0, 1]),
            port,
            hostname: "localhost.".to_string(),
            key: "test-orch".to_string(),
            name: "Test Orchestrator".to_string(),
        }
    }

    /// A second wake word while the turn is still dialling (here: in the retry pause
    /// after a refused dial) ends the dial at once instead of waiting out the retry, so
    /// the barge-in's restart turn starts straight away.
    #[tokio::test]
    async fn a_barge_in_during_the_dial_retry_abandons_the_dial() {
        let port = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let (tx, mut rx) = mpsc::channel::<()>(1);
        let barge_in = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tx.send(()).await.unwrap();
            tx // keep the sender alive: only a real interrupt may end the dial
        });
        let started = std::time::Instant::now();
        let dialed = dial_turn(
            &loopback_endpoint(port),
            &mut rx,
            2,
            Duration::from_secs(30),
        )
        .await;
        assert!(dialed.is_none(), "the barge-in ends the dial");
        assert!(started.elapsed() < Duration::from_secs(5));
        barge_in.await.unwrap();
    }

    /// With no barge-in the turn dial is the plain retrying connect: a listening Core
    /// gets the socket, and an idle interrupt channel is not mistaken for a barge-in.
    #[tokio::test]
    async fn a_turn_dial_without_a_barge_in_connects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (_tx, mut rx) = mpsc::channel::<()>(1);
        let accept = tokio::spawn(async move { listener.accept().await.map(|_| ()) });
        let dialed = dial_turn(
            &loopback_endpoint(port),
            &mut rx,
            2,
            Duration::from_millis(10),
        )
        .await;
        assert!(matches!(dialed, Some(Ok(_))));
        accept.await.unwrap().unwrap();
    }

    /// A touch to stop listening while the turn is still resolving the Core leaves its
    /// interrupt queued; the dial sees it before connecting (even to a listening Core),
    /// so nothing is sent and the turn ends at once.
    #[tokio::test]
    async fn a_stop_queued_before_the_dial_abandons_it() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, mut rx) = mpsc::channel::<()>(1);
        tx.try_send(()).unwrap();
        let dialed = dial_turn(
            &loopback_endpoint(port),
            &mut rx,
            2,
            Duration::from_secs(30),
        )
        .await;
        assert!(dialed.is_none(), "the queued stop ends the dial");
        drop(tx);
    }

    /// An abandoned dial reports `Disconnected("turn complete")` only for a touch to
    /// stop listening (issue #206 follow-up).
    #[test]
    fn only_a_stop_reports_an_abandoned_dial_as_the_turn_end() {
        // (stopped, pending_restart, reports the end)
        let cases = [
            // Touch to stop listening: the UI leaves "connecting" for idle.
            (true, false, true),
            // Barge-in: its restart turn takes over; no end in between.
            (false, true, false),
            // Both set (a barge-in clears `stopped`, so defensive): the restart wins.
            (true, true, false),
            // Engine shutdown (Drop clears `pending_restart`, never sets `stopped`):
            // not a normal end, so the UI is not told it is back online.
            (false, false, false),
        ];
        for (stopped, pending_restart, want) in cases {
            assert_eq!(
                abandoned_dial_reports_end(stopped, pending_restart),
                want,
                "stopped {stopped}, pending_restart {pending_restart}"
            );
        }
    }

    /// A touch to stop listening or a pending barge-in keeps the mic closed after a
    /// reply, even for a follow-up the Core asked for (issue #206 follow-up).
    #[test]
    fn a_stop_or_a_barge_in_suppresses_the_follow_up() {
        // (depth, wake word on, stopped, pending_restart, reopens)
        let cases = [
            // Normal follow-up: reopened.
            (1, true, false, false, true),
            (1, false, false, false, true),
            (3, true, false, false, true),
            // A stop suppresses a follow-up the Core asked for.
            (1, true, true, false, false),
            (1, false, true, false, false),
            // A barge-in suppresses it (its restart turn already started).
            (1, true, false, true, false),
            (1, true, true, true, false),
            // Nothing asked for: never.
            (0, true, false, false, false),
            // Wake word off: only the first follow-up, as before.
            (2, false, false, false, false),
        ];
        for (depth, wake_on, stopped, pending_restart, want) in cases {
            assert_eq!(
                reopen_for_follow_up(depth, wake_on, stopped, pending_restart),
                want,
                "depth {depth}, wake {wake_on}, stopped {stopped}, restart {pending_restart}"
            );
        }
        // With no stop and no barge-in the depth rules are exactly `follow_up_allowed`.
        for depth in 0..=5 {
            for wake_on in [true, false] {
                assert_eq!(
                    reopen_for_follow_up(depth, wake_on, false, false),
                    follow_up_allowed(depth, wake_on),
                    "depth {depth}, wake {wake_on}"
                );
            }
        }
    }

    #[test]
    fn a_barge_in_restart_keeps_how_it_was_started() {
        for source in [WakeSource::Word, WakeSource::Touch] {
            assert_eq!(WakeSource::from_u8(source.to_u8()), source);
        }
        assert_eq!(WakeSource::Touch.wire(), "touch");
        assert_eq!(WakeSource::Word.wire(), "word");
    }
}
