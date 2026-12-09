//! This display's share of the household timers (`plans/TimersPlan.md`).
//!
//! The Core owns every timer. It pushes the full list down the persistent notify channel
//! (`anamanti-timers`) whenever it changes; this module keeps a local countdown for each
//! timer marked `own` (the ones this display rings) and drops the rest. Each countdown is
//! a task on the **long-lived** network runtime anchored to the device's own monotonic
//! clock, so it keeps counting — and rings — even when the Mac is unreachable. Flutter
//! renders the countdown from the `TimerStarted` event's remaining time.
//!
//! When a timer fires it rings a loud two-strike bell locally, then — if the Mac is
//! reachable — asks the orchestrator (over a fresh Wyoming socket, same mDNS path a
//! turn uses) to synthesize "Time's up for {name}" with Piper and plays that audio
//! through the same `PlaybackSink`, right after the bell. When the Mac is offline the
//! timer is bell-only, and so it is while the display is in do-not-disturb (issue #213:
//! the bell still rings, the spoken "Time's up" is skipped). The alarm then **repeats
//! every [`ALARM_REPEAT`]** (bell + the cached voice, no further Mac round-trips) until
//! the timer is turned off — by voice
//! on any display (the Core drops it from the list), or by this display's "Cancel
//! timer" button ([`dismiss_timer`]). A repeat is skipped while a voice turn is in
//! flight so the alarm never talks over the user or the reply.
//!
//! A button dismissal stops the alarm at once and is sent up the notify channel
//! (`anamanti-timer-dismiss`, [`dismiss_outbound`]); it is re-sent on every reconnect
//! until the Core's list no longer carries the timer, so it still lands when the button
//! was pressed while the Mac was unreachable.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::api::engine::WakeWordEvent;
use crate::audio::playback::PlaybackSink;
use crate::frb_generated::StreamSink;
use crate::wyoming::protocol::{self, types, SharedTimer, WyomingEvent};
use crate::wyoming::push_channel::Outbound;
use crate::wyoming::{resolve, EndpointCache};

/// Defense-in-depth cap on a timer (24h); the Core already clamps.
const MAX_TIMER: Duration = Duration::from_secs(24 * 60 * 60);

/// How far a pushed end time may drift from the local one before the countdown is
/// re-armed (an adjust moves it by whole seconds; network jitter stays well under this).
const RESYNC_TOLERANCE: Duration = Duration::from_millis(1500);

/// How often a ringing timer re-sounds its alarm (start to start) until turned off.
/// Stretched to the alarm's own length if that is longer, so repeats never pile up.
const ALARM_REPEAT: Duration = Duration::from_secs(5);

/// One local countdown: its cancellation handle, label, and the instant it fires.
struct TimerEntry {
    label: String,
    abort: AbortHandle,
    /// When this timer fires, on the device's monotonic clock.
    deadline: Instant,
    /// Set once the timer has fired and its alarm is repeating.
    ringing: Arc<AtomicBool>,
}

/// Runs this display's timers. Cheap to `clone` — it shares the registry behind an `Arc`.
#[derive(Clone)]
pub struct TimerManager {
    inner: Arc<Inner>,
}

struct Inner {
    sink: StreamSink<WakeWordEvent>,
    playback: Option<Arc<PlaybackSink>>,
    handle: Handle,
    /// Shared mDNS endpoint cache (same one the turn path uses) so a fired timer can
    /// reach the orchestrator to voice its announcement, and the discovery timeout.
    cache: Arc<EndpointCache>,
    discovery_timeout: Duration,
    /// Pinned orchestrator selection key (`None` = Auto); a fired timer's Piper
    /// announcement resolves the same Mac the turns use.
    orchestrator_key: Option<String>,
    /// True while a voice turn is in flight (the network bridge's flag); a ringing
    /// alarm skips its repeat then, so it never talks over the user or the reply.
    turn_active: Arc<AtomicBool>,
    timers: Mutex<HashMap<u32, TimerEntry>>,
}

/// What [`plan_sync`] decided for one pushed list.
#[derive(Debug, Default, PartialEq, Eq)]
struct SyncPlan {
    /// Local countdowns to stop (gone from the list, or about to be re-armed).
    stop: Vec<u32>,
    /// Countdowns to (re)start: `(id, label, time left)`.
    start: Vec<(u32, String, Duration)>,
}

/// Decide how to bring the local countdowns in line with a pushed list. `local` is each
/// running countdown's `(id, time left, ringing)`; `pending` are ids dismissed here but
/// not yet confirmed by the Core (they stay off). Pure, so it is unit-testable.
fn plan_sync(
    local: &[(u32, Duration, bool)],
    pushed: &[SharedTimer],
    pending: &BTreeSet<u32>,
) -> SyncPlan {
    let own: HashMap<u32, &SharedTimer> = pushed
        .iter()
        .filter(|t| t.own && !pending.contains(&t.id))
        .map(|t| (t.id, t))
        .collect();
    let mut plan = SyncPlan::default();
    for (id, left, ringing) in local {
        match own.get(id) {
            None => plan.stop.push(*id),
            // A ringing alarm keeps ringing until the Core drops the timer — unless the
            // Core gave it real time back (time added just as it rang here, a moment
            // before the Core's clock saw it due): then it counts down again.
            Some(t) if *ringing => {
                let want = Duration::from_millis(t.remaining_ms);
                if !t.ringing && want > RESYNC_TOLERANCE {
                    plan.stop.push(*id);
                    plan.start.push((*id, t.label.clone(), want));
                }
            }
            Some(t) => {
                let want = Duration::from_millis(t.remaining_ms);
                let drift = want.abs_diff(*left);
                if drift > RESYNC_TOLERANCE {
                    plan.stop.push(*id);
                    plan.start.push((*id, t.label.clone(), want));
                }
            }
        }
    }
    let known: BTreeSet<u32> = local.iter().map(|(id, _, _)| *id).collect();
    let mut fresh: Vec<&&SharedTimer> = own.values().filter(|t| !known.contains(&t.id)).collect();
    fresh.sort_by_key(|t| t.id);
    for t in fresh {
        plan.start
            .push((t.id, t.label.clone(), Duration::from_millis(t.remaining_ms)));
    }
    plan
}

impl TimerManager {
    /// Build a manager that emits timer events on `sink`, sounds the alarm through
    /// `playback` (when an output device exists), and spawns countdown tasks on
    /// `handle` (the network runtime). `cache`/`discovery_timeout` let a fired timer
    /// reach the orchestrator (via the same mDNS path as a turn) to voice its
    /// "Time's up …" announcement through Piper; when the Mac is unreachable the
    /// timer still rings the bell locally.
    pub fn new(
        sink: StreamSink<WakeWordEvent>,
        playback: Option<Arc<PlaybackSink>>,
        handle: Handle,
        cache: Arc<EndpointCache>,
        discovery_timeout: Duration,
        orchestrator_key: Option<String>,
        turn_active: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                sink,
                playback,
                handle,
                cache,
                discovery_timeout,
                orchestrator_key,
                turn_active,
                timers: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Bring the local countdowns in line with the Core's list (see [`plan_sync`]).
    fn sync(&self, pushed: &[SharedTimer]) {
        let pending = pending_dismissals().lock().unwrap().clone();
        let now = Instant::now();
        let plan = {
            let mut timers = self.inner.timers.lock().unwrap();
            let local: Vec<(u32, Duration, bool)> = timers
                .iter()
                .map(|(id, e)| {
                    (
                        *id,
                        e.deadline.saturating_duration_since(now),
                        e.ringing.load(Ordering::SeqCst),
                    )
                })
                .collect();
            let plan = plan_sync(&local, pushed, &pending);
            for id in &plan.stop {
                if let Some(entry) = timers.remove(id) {
                    entry.abort.abort();
                }
            }
            plan
        };
        let restarted: BTreeSet<u32> = plan.start.iter().map(|(id, _, _)| *id).collect();
        for id in &plan.stop {
            if !restarted.contains(id) {
                let _ = self.inner.sink.add(WakeWordEvent::timer_cancelled(*id));
            }
        }
        for (id, label, left) in plan.start {
            self.spawn_countdown(id, label, left);
        }
    }

    /// Spawn the countdown task for timer `id` firing `left` from now (capped at
    /// [`MAX_TIMER`]) and register its [`TimerEntry`]. Emits `timer_started(id, …,
    /// remaining)` so Flutter (re-)anchors the countdown and progress ring.
    fn spawn_countdown(&self, id: u32, label: String, left: Duration) {
        let left = left.min(MAX_TIMER);
        let inner = self.inner.clone();
        let task_label = label.clone();
        let ringing = Arc::new(AtomicBool::new(false));
        let task_ringing = ringing.clone();
        let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        let task = self.inner.handle.spawn(async move {
            let _ = inner
                .sink
                .add(WakeWordEvent::timer_started(id, &task_label, secs as u32));
            tokio::time::sleep(left).await;
            // Fired: the entry stays registered (ringing) until the Core drops it or the
            // button dismisses it, which aborts this task and so stops the repeats.
            task_ringing.store(true, Ordering::SeqCst);
            let _ = inner
                .sink
                .add(WakeWordEvent::timer_finished(id, &task_label));
            let Some(pb) = inner.playback.clone() else {
                return; // no speaker: the screen shows "Time's up" until dismissed
            };
            // Sound the alarm through the same cpal layer that plays TTS: the bell,
            // then the announcement in the assistant's Piper voice (fetched once from
            // the orchestrator and cached for the repeats; bell-only when offline).
            let (bell, bell_rate) = alarm_pcm();
            let phrase = announce_phrase(Some(task_label.as_str()));
            let mut voice: Option<(Vec<i16>, u32)> = None;
            let mut first = true;
            loop {
                if !inner.turn_active.load(Ordering::SeqCst) {
                    pb.submit_pcm(&bell, bell_rate);
                    // Do not disturb (issue #213): the bell rings (the timer was set on
                    // purpose), but the spoken "Time's up" is skipped.
                    let speak = crate::engine::dnd::speaks_announcements(
                        &crate::engine::dnd::current(),
                        crate::engine::dnd::now_ms(),
                    );
                    if first && !speak {
                        first = false;
                        log::info!("timer voice announcement skipped ({phrase:?}): do not disturb");
                    }
                    if first {
                        first = false;
                        match synthesize_via_orchestrator(
                            &inner.cache,
                            inner.discovery_timeout,
                            inner.orchestrator_key.as_deref(),
                            &phrase,
                        )
                        .await
                        {
                            Ok(v) => voice = Some(v),
                            Err(e) => {
                                log::info!("timer voice announcement skipped ({phrase:?}): {e:#}")
                            }
                        }
                    }
                    if let Some((pcm, rate)) = &voice {
                        pb.submit_pcm(pcm, *rate);
                    }
                }
                let played = pcm_duration(bell.len(), bell_rate)
                    + voice
                        .as_ref()
                        .map_or(Duration::ZERO, |(pcm, rate)| pcm_duration(pcm.len(), *rate));
                tokio::time::sleep(repeat_interval(played)).await;
            }
        });
        self.inner.timers.lock().unwrap().insert(
            id,
            TimerEntry {
                label,
                abort: task.abort_handle(),
                deadline: Instant::now() + left,
                ringing,
            },
        );
    }

    /// Turn off one timer by id — the display's "Cancel timer" button. Stops a ringing
    /// alarm's repeats (or a running countdown) at once and emits `timer_cancelled`;
    /// the Core hears about it through [`dismiss_outbound`]. A no-op for an unknown id.
    pub fn dismiss(&self, id: u32) {
        let entry = self.inner.timers.lock().unwrap().remove(&id);
        if let Some(entry) = entry {
            entry.abort.abort();
            log::info!("timer {id} ({:?}) dismissed on the display", entry.label);
            let _ = self.inner.sink.add(WakeWordEvent::timer_cancelled(id));
            pending_dismissals().lock().unwrap().insert(id);
            publish_dismissals();
        }
    }
}

/// The running engine's timer manager, published so the Core's list (the notify
/// channel) and the display's "Cancel timer" button ([`dismiss_timer`]) can reach it.
/// Set by the network bridge on start and cleared on teardown.
static MANAGER: OnceLock<Mutex<Option<TimerManager>>> = OnceLock::new();

fn manager_slot() -> &'static Mutex<Option<TimerManager>> {
    MANAGER.get_or_init(|| Mutex::new(None))
}

/// The Core's latest list, kept so an engine that (re)starts after it arrived picks it
/// up at once.
static LATEST: OnceLock<Mutex<Option<Vec<SharedTimer>>>> = OnceLock::new();

fn latest() -> &'static Mutex<Option<Vec<SharedTimer>>> {
    LATEST.get_or_init(|| Mutex::new(None))
}

/// Timers dismissed by the button that the Core hasn't dropped yet.
static PENDING: OnceLock<Mutex<BTreeSet<u32>>> = OnceLock::new();

fn pending_dismissals() -> &'static Mutex<BTreeSet<u32>> {
    PENDING.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Publish (or, with `None`, withdraw) the running engine's timer manager. A new
/// manager starts with the Core's latest list, so a timer due while the engine was down
/// rings as soon as it is up.
pub fn set_manager(manager: Option<TimerManager>) {
    let list = latest().lock().unwrap().clone();
    if let (Some(m), Some(list)) = (&manager, &list) {
        m.sync(list);
    }
    *manager_slot().lock().unwrap() = manager;
}

/// Apply the Core's timer list (an `anamanti-timers` push on the notify channel): start,
/// re-time or stop this display's countdowns to match, and forget dismissals the Core
/// has confirmed.
pub fn apply_core_timers(list: Vec<SharedTimer>) {
    {
        let ids: BTreeSet<u32> = list.iter().map(|t| t.id).collect();
        pending_dismissals()
            .lock()
            .unwrap()
            .retain(|id| ids.contains(id));
    }
    *latest().lock().unwrap() = Some(list.clone());
    let manager = manager_slot().lock().unwrap().clone();
    if let Some(m) = manager {
        m.sync(&list);
    }
}

/// Process-wide "a dismissal is waiting for the Core" signal behind the
/// `anamanti-timer-dismiss` frame. The value is just a tick; the frame is rebuilt at
/// send time ([`current_dismissals`]).
static DISMISS_CHANGES: OnceLock<watch::Sender<()>> = OnceLock::new();

fn dismiss_changes() -> &'static watch::Sender<()> {
    DISMISS_CHANGES.get_or_init(|| watch::channel(()).0)
}

/// Signal a new dismissal. Never blocks.
fn publish_dismissals() {
    // `send_replace` notifies even when no channel is subscribed yet.
    dismiss_changes().send_replace(());
}

/// The `anamanti-timer-dismiss` frame for every dismissal the Core hasn't confirmed.
pub fn current_dismissals() -> WyomingEvent {
    let ids: Vec<u32> = pending_dismissals()
        .lock()
        .unwrap()
        .iter()
        .copied()
        .collect();
    WyomingEvent::timer_dismiss(&ids)
}

/// The notify channel's outbound dismissals: sent after every (re)connect and on each
/// new dismissal.
pub fn dismiss_outbound() -> Outbound {
    Outbound {
        changes: dismiss_changes().subscribe(),
        frames: Box::new(|| vec![current_dismissals()]),
    }
}

/// Turn off timer `id` on the running engine (a no-op when no engine is running).
pub fn dismiss_timer(id: u32) {
    let manager = manager_slot().lock().unwrap().clone();
    if let Some(m) = manager {
        m.dismiss(id);
    }
}

/// How long a buffer of `samples` mono samples at `rate` Hz plays for.
fn pcm_duration(samples: usize, rate: u32) -> Duration {
    Duration::from_secs_f64(samples as f64 / rate.max(1) as f64)
}

/// The wait before the next alarm repeat, given how long one alarm (bell + voice)
/// plays: every [`ALARM_REPEAT`], stretched so a long alarm still gets a short pause
/// instead of queueing repeats back to back.
fn repeat_interval(played: Duration) -> Duration {
    ALARM_REPEAT.max(played + Duration::from_millis(750))
}

/// Synthesize a bell alarm — two struck-bell tones — as mono `i16` PCM at the device
/// rate. Returns the samples plus their sample rate, suitable for
/// [`PlaybackSink::submit_pcm`].
///
/// Each strike is a sum of inharmonic partials (which gives the metallic, bell-like
/// timbre a pure sine lacks), each with an exponential decay — fast attack, long
/// ring-out — so it reads as a bell being rung rather than a beep. The whole alarm is
/// two such strikes separated by a short gap ("ring it twice").
/// The alarm bell's peak level as a fraction of full scale (was ~0.35 before the
/// louder alarm; ~0.95 is about +8.7 dB while leaving headroom against clipping).
const ALARM_PEAK: f32 = 0.95;

pub(crate) fn alarm_pcm() -> (Vec<i16>, u32) {
    const RATE: u32 = crate::audio::TARGET_SAMPLE_RATE;
    const STRIKES: u32 = 2;
    const STRIKE_MS: u32 = 1100; // strike + ring-out
    const GAP_MS: u32 = 260; // silence between the two rings
    const BASE_FREQ: f32 = 660.0;
    // (frequency multiplier, relative amplitude, decay rate in 1/s). Inharmonic
    // ratios + faster decay on the higher partials = a struck-bell timbre.
    const PARTIALS: [(f32, f32, f32); 4] = [
        (1.0, 1.0, 2.8),
        (2.0, 0.6, 3.8),
        (2.76, 0.4, 5.0),
        (5.4, 0.25, 7.0),
    ];

    let strike_len = (RATE * STRIKE_MS / 1000) as usize;
    let gap_len = (RATE * GAP_MS / 1000) as usize;
    let attack = (RATE as f32 * 0.004).max(1.0) as usize; // ~4 ms, avoids an onset click
                                                          // One strike, unscaled, then normalised so its loudest sample sits at
                                                          // [`ALARM_PEAK`] of full scale — a loud alarm that still never clips.
    let strike: Vec<f32> = (0..strike_len)
        .map(|n| {
            let t = n as f32 / RATE as f32;
            let mut s = 0.0f32;
            for (mult, amp, decay) in PARTIALS {
                s += amp
                    * (2.0 * std::f32::consts::PI * BASE_FREQ * mult * t).sin()
                    * (-t * decay).exp();
            }
            s * (n as f32 / attack as f32).clamp(0.0, 1.0) // soft attack
        })
        .collect();
    let peak = strike
        .iter()
        .fold(0.0f32, |m, s| m.max(s.abs()))
        .max(f32::EPSILON);
    let gain = ALARM_PEAK / peak;
    let mut out = Vec::with_capacity((strike_len + gap_len) * STRIKES as usize);
    for _ in 0..STRIKES {
        out.extend(
            strike
                .iter()
                .map(|s| ((s * gain).clamp(-1.0, 1.0) * i16::MAX as f32) as i16),
        );
        out.extend(std::iter::repeat_n(0i16, gap_len));
    }
    (out, RATE)
}

/// The phrase a fired timer asks the orchestrator to speak: named timers announce
/// their name ("Time's up for pasta"); an unnamed (empty) timer is just "Time's up".
fn announce_phrase(label: Option<&str>) -> String {
    match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => format!("Time's up for {name}"),
        None => "Time's up".to_string(),
    }
}

/// Ask the orchestrator to synthesize `text` (Piper) and return the audio as mono
/// `i16` PCM + its sample rate, so a ringing alarm can replay it on every repeat
/// without another round-trip. Errors (offline, no host, dropped socket) are returned
/// so the caller can degrade to bell-only.
async fn synthesize_via_orchestrator(
    cache: &EndpointCache,
    discovery_timeout: Duration,
    preferred: Option<&str>,
    text: &str,
) -> anyhow::Result<(Vec<i16>, u32)> {
    speak_request(
        cache,
        discovery_timeout,
        preferred,
        &WyomingEvent::speak(text),
    )
    .await
}

/// Send one spoken-audio request to the orchestrator — `anamanti-speak` (a timer's
/// "Time's up"), `anamanti-briefing` (an alarm's morning briefing) — over a fresh
/// Wyoming socket to the mDNS-resolved host, and collect the `audio-start` /
/// `audio-chunk`… / `audio-stop` reply as mono `i16` PCM + its sample rate.
pub(crate) async fn speak_request(
    cache: &EndpointCache,
    discovery_timeout: Duration,
    preferred: Option<&str>,
    request: &WyomingEvent,
) -> anyhow::Result<(Vec<i16>, u32)> {
    let endpoint = resolve(cache, discovery_timeout, preferred).await?;
    let stream = TcpStream::connect(endpoint.socket_addr()).await?;
    stream.set_nodelay(true).ok();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    protocol::write_event(&mut write_half, request).await?;

    let mut rate = crate::audio::TARGET_SAMPLE_RATE;
    let mut pcm = Vec::new();
    // Bounded, so a Core that never answers can't hold the task forever.
    let read = async {
        while let Some(ev) = protocol::read_event(&mut reader).await? {
            match ev.event_type.as_str() {
                types::AUDIO_START => {
                    if let Some(fmt) = protocol::audio_format(&ev.data) {
                        rate = fmt.rate;
                    }
                }
                types::AUDIO_CHUNK => {
                    if let Some(payload) = &ev.payload {
                        pcm.extend(decode_pcm_i16(payload));
                    }
                }
                types::AUDIO_STOP => break,
                _ => {} // ignore any other frames on this out-of-band socket
            }
        }
        anyhow::Ok(())
    };
    tokio::time::timeout(Duration::from_secs(60), read)
        .await
        .map_err(|_| anyhow::anyhow!("orchestrator took too long to answer"))??;
    anyhow::ensure!(!pcm.is_empty(), "orchestrator returned no audio");
    Ok((pcm, rate))
}

/// Decode a little-endian `i16` PCM payload into samples (a trailing odd byte, never
/// expected from a well-formed server, is ignored).
fn decode_pcm_i16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(id: u32, remaining_ms: u64, own: bool) -> SharedTimer {
        SharedTimer {
            id,
            label: format!("t{id}"),
            duration_secs: 600,
            remaining_ms,
            ringing: remaining_ms == 0,
            device_id: if own { "me".into() } else { "other".into() },
            display: String::new(),
            own,
        }
    }

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn sync_starts_own_new_timers_and_ignores_other_displays() {
        let pushed = [
            shared(2, 60_000, true),
            shared(3, 5_000, false),
            shared(1, 0, true),
        ];
        let plan = plan_sync(&[], &pushed, &BTreeSet::new());
        assert!(plan.stop.is_empty());
        // Sorted by id; a timer already due starts with no time left (rings at once).
        assert_eq!(
            plan.start,
            vec![(1, "t1".into(), Duration::ZERO), (2, "t2".into(), S(60))]
        );
    }

    #[test]
    fn sync_stops_dropped_timers_and_rearms_only_on_real_drift() {
        let local = [(1, S(60), false), (2, S(60), false), (3, S(0), true)];
        let pushed = [
            shared(1, 60_400, true),  // jitter: left alone
            shared(2, 120_000, true), // adjusted by a minute: re-armed
            shared(3, 0, true),       // ringing: keeps ringing
        ];
        let plan = plan_sync(&local, &pushed, &BTreeSet::new());
        assert_eq!(plan.stop, vec![2]);
        assert_eq!(plan.start, vec![(2, "t2".into(), S(120))]);

        // Cancelled by voice anywhere: the Core drops it, and so do we.
        let plan = plan_sync(&local, &[shared(1, 60_000, true)], &BTreeSet::new());
        let mut stop = plan.stop.clone();
        stop.sort_unstable();
        assert_eq!(stop, vec![2, 3]);
        assert!(plan.start.is_empty());
    }

    #[test]
    fn a_ringing_timer_given_time_back_counts_down_again() {
        let local = [(5, S(0), true), (6, S(0), true)];
        let pushed = [
            shared(5, 60_000, true), // "add a minute" landed as it rang here
            SharedTimer {
                ringing: false,
                ..shared(6, 800, true) // clock skew only: keeps ringing
            },
        ];
        let plan = plan_sync(&local, &pushed, &BTreeSet::new());
        assert_eq!(plan.stop, vec![5]);
        assert_eq!(plan.start, vec![(5, "t5".into(), S(60))]);
    }

    #[test]
    fn sync_keeps_a_pending_dismissal_off() {
        // Dismissed here while the Core still lists it: not restarted.
        let pending = BTreeSet::from([4]);
        let plan = plan_sync(&[], &[shared(4, 0, true)], &pending);
        assert_eq!(plan, SyncPlan::default());
    }

    #[test]
    fn dismissal_frame_lists_pending_ids_and_change_signal_notifies() {
        let mut out = dismiss_outbound();
        out.changes.borrow_and_update();
        pending_dismissals().lock().unwrap().insert(77);
        publish_dismissals();
        assert!(out.changes.has_changed().unwrap());
        let ev = (out.frames)().remove(0);
        assert_eq!(ev.event_type, types::TIMER_DISMISS);
        assert!(ev.timer_dismiss_ids().unwrap().contains(&77));
        // A list sent before the Core saw the dismissal still has it: it stays pending
        // (and so is resent after a reconnect), and the latest list is kept for an
        // engine that starts later.
        apply_core_timers(vec![shared(77, 0, true)]);
        assert!(pending_dismissals().lock().unwrap().contains(&77));
        assert!((out.frames)()[0].timer_dismiss_ids().unwrap().contains(&77));
        assert_eq!(latest().lock().unwrap().as_ref().map(|l| l[0].id), Some(77));
        // The Core's list no longer has it: confirmed, so it is forgotten.
        apply_core_timers(vec![]);
        assert!(!pending_dismissals().lock().unwrap().contains(&77));
    }

    #[test]
    fn announce_phrase_uses_name_or_falls_back() {
        assert_eq!(announce_phrase(Some("pasta")), "Time's up for pasta");
        // Empty / whitespace-only labels are treated as unnamed.
        assert_eq!(announce_phrase(Some("")), "Time's up");
        assert_eq!(announce_phrase(Some("   ")), "Time's up");
        assert_eq!(announce_phrase(None), "Time's up");
    }

    #[test]
    fn alarm_repeats_every_five_seconds_or_after_a_long_alarm() {
        assert_eq!(
            repeat_interval(Duration::from_secs(3)),
            Duration::from_secs(5)
        );
        assert_eq!(
            repeat_interval(Duration::from_secs(6)),
            Duration::from_millis(6750)
        );
        assert_eq!(pcm_duration(32_000, 16_000), Duration::from_secs(2));
    }

    #[test]
    fn decode_pcm_i16_reads_le_pairs_and_ignores_odd_tail() {
        assert_eq!(decode_pcm_i16(&[1, 0, 0, 1]), vec![1, 256]);
        assert_eq!(decode_pcm_i16(&[1, 0, 9]), vec![1]); // trailing odd byte dropped
        assert!(decode_pcm_i16(&[]).is_empty());
    }

    #[test]
    fn alarm_pcm_rings_twice_and_is_audible() {
        let (pcm, rate) = alarm_pcm();
        assert_eq!(rate, crate::audio::TARGET_SAMPLE_RATE);
        let strike = (rate * 1100 / 1000) as usize;
        let gap = (rate * 260 / 1000) as usize;
        // Two strikes, each followed by a gap.
        assert_eq!(pcm.len(), (strike + gap) * 2);
        // Loud: the bell peaks near full scale (but never clips).
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak as f32 > 0.9 * i16::MAX as f32, "peak {peak}");
        assert!(peak < i16::MAX as u16);
        // Rung twice: the gap before the second strike is silent, and the second
        // strike then sounds — so there is audible energy in both halves.
        let half = pcm.len() / 2;
        assert!(pcm[..half].iter().any(|&s| s.abs() > i16::MAX / 8));
        assert!(pcm[half..].iter().any(|&s| s.abs() > i16::MAX / 8));
    }
}
