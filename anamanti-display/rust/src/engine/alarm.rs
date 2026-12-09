//! This display's alarm clock (issue #212, `plans/TimersPlan.md` § Alarms).
//!
//! The Core owns the household alarm list and pushes it down the timers channel
//! (`anamanti-alarms`). This module keeps that list **on disk** (`alarms.json` in the
//! folder Flutter names at boot, [`set_store_dir`]) and works out, from the shared rule
//! in [`anamanti_protocol::alarm`] and the device's own clock and time zone, when each
//! alarm marked `own` rings — so an alarm rings with the Core offline overnight and
//! after a reboot without the Core.
//!
//! Snoozes and stops taken on the display ([`act`]) are applied to the local copy at
//! once and queued as `anamanti-alarm-actions` ([`actions_outbound`]), resent after
//! every reconnect until the Core's list reflects them. Each push from the Core is
//! merged with the queued actions still pending ([`merge`]), so a stale push never
//! undoes a snooze.
//!
//! While the engine runs, [`AlarmManager`] re-reads the list every second: it tells
//! Flutter what changed (a `WakeWordEvent::alarms` with the list as JSON), and sounds a
//! ringing alarm — a built-in tone ramped up from quiet (gentle wake), or the household
//! music via the Core with the tone as fallback after [`MUSIC_FALLBACK`]. The sound
//! plays at full volume even during sleep hours (it skips the reply gain), and pauses
//! while a voice turn is in flight so "snooze" / "stop" can be heard. After a stop, an
//! alarm with `briefing` asks the Core for the morning briefing and plays it at the
//! reply gain like any spoken reply; the Core skips it while this display is in
//! do-not-disturb for anything but its sleep hours (its spoken-push gate, issue #213).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Result;
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::api::engine::WakeWordEvent;
use crate::audio::playback::PlaybackSink;
use crate::frb_generated::StreamSink;
use crate::wyoming::protocol::alarm::{self as rule, AlarmAction, AlarmStatus, RING_LIMIT_MS};
use crate::wyoming::protocol::{AlarmActionReport, SharedAlarm, WyomingEvent};
use crate::wyoming::push_channel::Outbound;
use crate::wyoming::EndpointCache;

/// The file the list is kept in, inside the store folder.
const STORE_FILE: &str = "alarms.json";

/// How long a "Play my music" alarm waits for the Core to start the music before it
/// rings the built-in tone instead.
pub const MUSIC_FALLBACK: Duration = Duration::from_secs(10);

/// How long a gentle alarm takes to ramp from quiet to full volume.
pub const GENTLE_RAMP: Duration = Duration::from_secs(45);

/// The gentle ramp's starting volume (fraction of full).
const GENTLE_FLOOR: f32 = 0.12;

/// How often the manager re-reads the list (a store change wakes it sooner).
const TICK: Duration = Duration::from_secs(1);

/// The most queued actions kept (oldest dropped first).
const MAX_PENDING: usize = 64;

/// What is saved: the merged list and the actions the Core hasn't confirmed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub alarms: Vec<SharedAlarm>,
    #[serde(default)]
    pub pending: Vec<AlarmActionReport>,
}

/// Bring a pushed list in line with the actions still pending here: each pending action
/// is applied to the pushed copy of its alarm; one that changes nothing has landed and
/// is dropped (as is one whose alarm is gone). Returns the list to use and the actions
/// still pending. Pure.
pub fn merge<Tz: TimeZone>(
    pushed: Vec<SharedAlarm>,
    pending: &[AlarmActionReport],
    tz: &Tz,
) -> (Vec<SharedAlarm>, Vec<AlarmActionReport>) {
    let mut alarms = pushed;
    let mut still = Vec::new();
    for report in pending {
        let Some(a) = alarms.iter_mut().find(|a| a.id == report.id) else {
            continue; // deleted on the Core: nothing to keep
        };
        if rule::apply_action(a, report.action, report.at_ms, report.minutes, tz) {
            still.push(*report);
        }
    }
    (alarms, still)
}

impl Store {
    /// Read the store from `dir` (a missing or unreadable file is empty).
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join(STORE_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Write the store to `dir` (temp file + rename, so a crash never leaves half a
    /// list). Best effort: a failure is logged.
    pub fn save(&self, dir: &Path) {
        let write = || -> Result<()> {
            std::fs::create_dir_all(dir)?;
            let path = dir.join(STORE_FILE);
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec(self)?)?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        };
        if let Err(e) = write() {
            log::warn!("alarms: could not save to {}: {e:#}", dir.display());
        }
    }

    /// Take a pushed list (see [`merge`]).
    pub fn apply_core<Tz: TimeZone>(&mut self, pushed: Vec<SharedAlarm>, tz: &Tz) {
        let (alarms, pending) = merge(pushed, &self.pending, tz);
        self.alarms = alarms;
        self.pending = pending;
    }

    /// Snooze or stop alarm `id` at `at_ms` (`minutes` 0 = its own snooze). Applied
    /// here at once and queued for the Core. Returns whether anything changed.
    pub fn act<Tz: TimeZone>(
        &mut self,
        id: u32,
        action: AlarmAction,
        at_ms: i64,
        minutes: u32,
        tz: &Tz,
    ) -> bool {
        let Some(a) = self.alarms.iter_mut().find(|a| a.id == id) else {
            return false;
        };
        if !rule::apply_action(a, action, at_ms, minutes, tz) {
            return false;
        }
        self.pending.push(AlarmActionReport {
            id,
            action,
            at_ms,
            minutes,
        });
        if self.pending.len() > MAX_PENDING {
            self.pending.remove(0);
        }
        true
    }

    /// Each alarm with where it stands at `now_ms` (own ones are the ones that ring here).
    pub fn statuses<Tz: TimeZone>(&self, now_ms: i64, tz: &Tz) -> Vec<(SharedAlarm, AlarmStatus)> {
        self.alarms
            .iter()
            .map(|a| (a.clone(), rule::status_at(a, now_ms, tz)))
            .collect()
    }
}

/// The list as Flutter reads it: every alarm's fields plus `status`
/// (`off`/`scheduled`/`ringing`/`snoozed`) and `next_ms` (when it next sounds, or
/// `null`), soonest first.
pub fn view_json(statuses: &[(SharedAlarm, AlarmStatus)]) -> String {
    let mut rows: Vec<&(SharedAlarm, AlarmStatus)> = statuses.iter().collect();
    rows.sort_by_key(|(a, s)| {
        let next = s.next_ring_ms();
        (next.is_none(), next.unwrap_or(i64::MAX), a.id)
    });
    let list: Vec<Value> = rows
        .into_iter()
        .map(|(a, s)| {
            let mut v = serde_json::to_value(a).unwrap_or(Value::Null);
            if let Value::Object(map) = &mut v {
                map.insert("status".into(), json!(s.name()));
                map.insert("next_ms".into(), json!(s.next_ring_ms()));
                map.insert("sound".into(), json!(a.sound()));
            }
            v
        })
        .collect();
    Value::Array(list).to_string()
}

/// What changed for one own alarm between two looks, and what to do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingChange {
    /// It started ringing (sound it).
    Start,
    /// It stopped ringing because it was snoozed (silence it).
    Snoozed,
    /// It was turned off while ringing (silence it; brief if asked).
    Stopped,
    /// It rang out unanswered (silence it).
    TimedOut,
}

/// The [`RingChange`] from `before` to `after` at `now_ms`, if any. Pure.
pub fn ring_change(before: AlarmStatus, after: AlarmStatus, now_ms: i64) -> Option<RingChange> {
    match (before, after) {
        (AlarmStatus::Ringing { .. }, AlarmStatus::Ringing { .. }) => None,
        (_, AlarmStatus::Ringing { .. }) => Some(RingChange::Start),
        (AlarmStatus::Ringing { .. }, AlarmStatus::Snoozed { .. }) => Some(RingChange::Snoozed),
        (AlarmStatus::Ringing { since_ms }, _) if now_ms - since_ms >= RING_LIMIT_MS - 2_000 => {
            Some(RingChange::TimedOut)
        }
        (AlarmStatus::Ringing { .. }, _) => Some(RingChange::Stopped),
        _ => None,
    }
}

/// The volume a gentle alarm plays at `elapsed` into ringing (full when not gentle).
pub fn gentle_gain(gentle: bool, elapsed: Duration) -> f32 {
    if !gentle {
        return 1.0;
    }
    let t = (elapsed.as_secs_f32() / GENTLE_RAMP.as_secs_f32()).clamp(0.0, 1.0);
    GENTLE_FLOOR + (1.0 - GENTLE_FLOOR) * t
}

// ---------------------------------------------------------------- the shared store

struct Shared {
    dir: Option<PathBuf>,
    store: Store,
}

static STATE: OnceLock<Mutex<Shared>> = OnceLock::new();

fn state() -> &'static Mutex<Shared> {
    STATE.get_or_init(|| {
        Mutex::new(Shared {
            dir: None,
            store: Store::default(),
        })
    })
}

/// Signalled on every store change: wakes the manager, and resends the pending actions.
static CHANGES: OnceLock<watch::Sender<()>> = OnceLock::new();

fn changes() -> &'static watch::Sender<()> {
    CHANGES.get_or_init(|| watch::channel(()).0)
}

fn changed() {
    changes().send_replace(());
}

/// Keep the list in `dir` and load what is there (call once at boot, before the
/// engine). An alarm list saved before a reboot is back at once, Core or not.
pub fn set_store_dir(dir: &str) {
    let dir = PathBuf::from(dir);
    let loaded = Store::load(&dir);
    {
        let mut s = state().lock().unwrap();
        // Anything the Core sent before the folder was known stays (it is newer).
        if s.store.alarms.is_empty() {
            s.store = loaded;
        }
        s.dir = Some(dir);
        let snapshot = s.store.clone();
        if let Some(dir) = &s.dir {
            snapshot.save(dir);
        }
    }
    changed();
}

/// Take the Core's alarm list (an `anamanti-alarms` push).
pub fn apply_core_alarms(list: Vec<SharedAlarm>) {
    {
        let mut s = state().lock().unwrap();
        s.store.apply_core(list, &Local);
        if let Some(dir) = &s.dir {
            s.store.save(dir);
        }
    }
    changed();
}

/// Snooze (`minutes` 0 = its own length) or stop alarm `id` now — the ringing screen's
/// buttons. Works offline; the Core hears about it on the next connection.
pub fn act(id: u32, action: AlarmAction, minutes: u32) -> bool {
    let did = {
        let mut s = state().lock().unwrap();
        let did = s
            .store
            .act(id, action, Local::now().timestamp_millis(), minutes, &Local);
        if did {
            if let Some(dir) = &s.dir {
                s.store.save(dir);
            }
        }
        did
    };
    if did {
        log::info!("alarm {id}: {action:?} on the display");
        changed();
    }
    did
}

/// The list as Flutter reads it ([`view_json`]), now.
pub fn snapshot_json() -> String {
    let s = state().lock().unwrap();
    view_json(&s.store.statuses(Local::now().timestamp_millis(), &Local))
}

/// The pending actions as an `anamanti-alarm-actions` frame (empty when none).
pub fn current_actions() -> WyomingEvent {
    WyomingEvent::alarm_actions(&state().lock().unwrap().store.pending)
}

/// The timers channel's outbound alarm actions: sent after every (re)connect and on
/// each change.
pub fn actions_outbound() -> Outbound {
    Outbound {
        changes: changes().subscribe(),
        frames: Box::new(|| vec![current_actions()]),
    }
}

// ---------------------------------------------------------------- ringing

/// Runs this display's alarms while the engine is up. Cheap to clone.
#[derive(Clone)]
pub struct AlarmManager {
    inner: Arc<Inner>,
}

struct Inner {
    sink: StreamSink<WakeWordEvent>,
    playback: Option<Arc<PlaybackSink>>,
    handle: Handle,
    cache: Arc<EndpointCache>,
    discovery_timeout: Duration,
    orchestrator_key: Option<String>,
    turn_active: Arc<AtomicBool>,
}

impl AlarmManager {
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
            }),
        }
    }

    /// Start the watch loop on the engine's runtime; it ends when the runtime does.
    pub fn spawn(&self) -> AbortHandle {
        let inner = self.inner.clone();
        self.inner.handle.spawn(watch_loop(inner)).abort_handle()
    }
}

/// One ringing alarm's sound task, and whether it got the music going.
struct Ringer {
    task: AbortHandle,
    music: Arc<AtomicBool>,
}

async fn watch_loop(inner: Arc<Inner>) {
    let mut rx = changes().subscribe();
    let mut last_json = String::new();
    let mut last: HashMap<u32, AlarmStatus> = HashMap::new();
    let mut ringers: HashMap<u32, Ringer> = HashMap::new();
    loop {
        let now = Local::now().timestamp_millis();
        let statuses = state().lock().unwrap().store.statuses(now, &Local);
        let json = view_json(&statuses);
        if json != last_json {
            let _ = inner.sink.add(WakeWordEvent::alarms(json.clone()));
            last_json = json;
        }
        let mut seen = Vec::new();
        for (alarm, status) in statuses.iter().filter(|(a, _)| a.own) {
            seen.push(alarm.id);
            let before = last.insert(alarm.id, *status).unwrap_or(AlarmStatus::Off);
            match ring_change(before, *status, now) {
                Some(RingChange::Start) => {
                    log::info!("alarm {} ringing ({})", alarm.id, alarm.sound());
                    if let Some(old) = ringers.remove(&alarm.id) {
                        old.task.abort();
                    }
                    ringers.insert(alarm.id, start_ringer(&inner, alarm.clone()));
                }
                Some(change) => {
                    if let Some(r) = ringers.remove(&alarm.id) {
                        stop_ringer(&inner, r);
                    }
                    if change == RingChange::Stopped && alarm.briefing {
                        inner.handle.spawn(play_briefing(inner.clone()));
                    }
                }
                None => {}
            }
        }
        // Alarms that left the list (deleted, or no longer ours) while ringing.
        last.retain(|id, _| seen.contains(id));
        let gone: Vec<u32> = ringers
            .keys()
            .filter(|id| !seen.contains(id))
            .copied()
            .collect();
        for id in gone {
            if let Some(r) = ringers.remove(&id) {
                stop_ringer(&inner, r);
            }
        }
        tokio::select! {
            _ = rx.changed() => {}
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

fn stop_ringer(inner: &Arc<Inner>, r: Ringer) {
    r.task.abort();
    if let Some(pb) = &inner.playback {
        pb.clear();
    }
    if r.music.load(Ordering::SeqCst) {
        let inner = inner.clone();
        inner.handle.clone().spawn(async move {
            let _ = music(&inner, "alarm_stop", None).await;
        });
    }
}

/// Ask the Core to start/stop the household music for an alarm.
async fn music(inner: &Inner, action: &str, value: Option<i64>) -> Result<String> {
    crate::wyoming::control::music_control(
        &inner.cache,
        inner.discovery_timeout,
        inner.orchestrator_key.as_deref(),
        action,
        value,
        &crate::engine::device_id(),
    )
    .await
}

fn start_ringer(inner: &Arc<Inner>, alarm: SharedAlarm) -> Ringer {
    let music_on = Arc::new(AtomicBool::new(false));
    let flag = music_on.clone();
    let inner2 = inner.clone();
    let task = inner.handle.spawn(async move {
        if alarm.sound() == "music" {
            let started = tokio::time::timeout(
                MUSIC_FALLBACK,
                music(&inner2, "alarm_start", Some(i64::from(alarm.gentle))),
            )
            .await;
            match started {
                Ok(Ok(msg)) => {
                    log::info!("alarm {}: music started ({msg})", alarm.id);
                    flag.store(true, Ordering::SeqCst);
                    return; // the music plays until the alarm is snoozed or stopped
                }
                Ok(Err(e)) => log::info!("alarm {}: no music ({e:#}); ringing the tone", alarm.id),
                Err(_) => log::info!(
                    "alarm {}: music didn't start in time; ringing the tone",
                    alarm.id
                ),
            }
        }
        ring_tone(&inner2, &alarm).await;
    });
    Ringer {
        task: task.abort_handle(),
        music: music_on,
    }
}

/// Ring `alarm`'s tone until aborted: louder each round while gentle, paused while a
/// voice turn is in flight.
async fn ring_tone(inner: &Inner, alarm: &SharedAlarm) {
    let Some(pb) = inner.playback.clone() else {
        return; // no speaker: the ringing screen still shows
    };
    let tone_name = if alarm.sound() == "music" {
        rule::DEFAULT_SOUND
    } else {
        alarm.sound()
    };
    let (pcm, rate) = tone(tone_name);
    let started = tokio::time::Instant::now();
    loop {
        let gain = gentle_gain(alarm.gentle, started.elapsed());
        if !inner.turn_active.load(Ordering::SeqCst) {
            // Not the reply gain: an alarm sounds at full volume in sleep hours too.
            pb.submit_pcm_scaled(&pcm, rate, gain);
        }
        let played = Duration::from_secs_f64(pcm.len() as f64 / f64::from(rate.max(1)));
        tokio::time::sleep(played + Duration::from_millis(600)).await;
    }
}

/// After a stop: wait for any voice turn ("stop" was said) to finish, then fetch the
/// morning briefing from the Core and play it at the reply gain. Silent when the Core is
/// unreachable, or when it skips the briefing because this display is in do-not-disturb
/// other than sleep hours (it answers with a bare `audio-stop`).
async fn play_briefing(inner: Arc<Inner>) {
    let Some(pb) = inner.playback.clone() else {
        return;
    };
    for _ in 0..40 {
        if !inner.turn_active.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    tokio::time::sleep(Duration::from_millis(800)).await;
    let request = WyomingEvent::briefing(&crate::engine::device_id());
    match crate::engine::timer::speak_request(
        &inner.cache,
        inner.discovery_timeout,
        inner.orchestrator_key.as_deref(),
        &request,
    )
    .await
    {
        // Speech, not the alarm sound: it follows the reply gain (lowered during sleep
        // hours; a sleep-hours DND doesn't stop the briefing, any other DND does).
        Ok((pcm, rate)) => pb.submit_pcm_scaled(&pcm, rate, crate::audio::playback::reply_gain()),
        Err(e) => log::info!("alarm briefing skipped: {e:#}"),
    }
}

/// A built-in alarm tone as mono `i16` PCM at the device rate: `"bell"` (the timer's
/// two-strike bell), `"chime"` (three rising notes) or `"beeps"` (a classic alarm-clock
/// beep-beep-beep-beep).
pub fn tone(name: &str) -> (Vec<i16>, u32) {
    const RATE: u32 = crate::audio::TARGET_SAMPLE_RATE;
    match name {
        "chime" => {
            let mut out = Vec::new();
            for (i, freq) in [523.25f32, 659.25, 783.99].iter().enumerate() {
                let len = (RATE as f32 * if i == 2 { 1.1 } else { 0.42 }) as usize;
                out.extend((0..len).map(|n| {
                    let t = n as f32 / RATE as f32;
                    let attack = (t / 0.01).min(1.0);
                    let s = (2.0 * std::f32::consts::PI * freq * t).sin()
                        + 0.3 * (2.0 * std::f32::consts::PI * freq * 2.0 * t).sin();
                    (s / 1.3 * attack * (-t * 3.0).exp() * 0.9 * i16::MAX as f32) as i16
                }));
            }
            (out, RATE)
        }
        "beeps" => {
            let beep = (RATE as f32 * 0.11) as usize;
            let gap = (RATE as f32 * 0.09) as usize;
            let mut out = Vec::new();
            for _ in 0..4 {
                out.extend((0..beep).map(|n| {
                    let t = n as f32 / RATE as f32;
                    let edge = ((n.min(beep - n)) as f32 / (RATE as f32 * 0.004)).min(1.0);
                    let s = (2.0 * std::f32::consts::PI * 2000.0 * t).sin();
                    (s * edge * 0.8 * i16::MAX as f32) as i16
                }));
                out.extend(std::iter::repeat_n(0i16, gap));
            }
            (out, RATE)
        }
        _ => crate::engine::timer::alarm_pcm(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wyoming::protocol::alarm::days;
    use chrono_tz::Europe::London;

    fn london(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        London
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .unwrap()
            .timestamp_millis()
    }

    const MIN: i64 = 60_000;

    fn temp_dir() -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "anamanti-display-alarms-{}-{nanos}",
            std::process::id()
        ))
    }

    fn weekday_alarm(set_at: i64) -> SharedAlarm {
        let mut a = SharedAlarm::new(7, 6, 45, days::WEEKDAYS, set_at);
        a.own = true;
        a.briefing = true;
        a
    }

    /// The display rings its alarms from the list it saved, with the Core gone: across
    /// a reboot, a snooze, another reboot, the stop, and then the Core coming back.
    #[test]
    fn rings_from_the_saved_list_with_the_core_offline() {
        let dir = temp_dir();
        // Tuesday evening: the Core pushed the alarm, then went away.
        let evening = london(2026, 12, 8, 21, 0);
        let mut store = Store::default();
        store.apply_core(vec![weekday_alarm(evening)], &London);
        store.save(&dir);

        // Reboot overnight: the list is back from disk, and the alarm rings at 6:45.
        let mut store = Store::load(&dir);
        let at = london(2026, 12, 9, 6, 45);
        assert_eq!(
            store.statuses(at - 1, &London)[0].1,
            AlarmStatus::Scheduled { at_ms: at }
        );
        assert_eq!(
            store.statuses(at, &London)[0].1,
            AlarmStatus::Ringing { since_ms: at }
        );

        // A sleepy slap snoozes it (offline): queued for the Core, saved.
        assert!(store.act(7, AlarmAction::Snooze, at + MIN, 0, &London));
        assert_eq!(store.pending.len(), 1);
        store.save(&dir);
        let mut store = Store::load(&dir); // another reboot mid-snooze
        assert_eq!(
            store.statuses(at + 5 * MIN, &London)[0].1,
            AlarmStatus::Snoozed {
                until_ms: at + 11 * MIN
            }
        );
        // It rings again when the snooze is up, and a stop keeps tomorrow's alarm.
        assert!(matches!(
            store.statuses(at + 11 * MIN, &London)[0].1,
            AlarmStatus::Ringing { .. }
        ));
        assert!(store.act(7, AlarmAction::Stop, at + 12 * MIN, 0, &London));
        assert_eq!(
            store.statuses(at + 13 * MIN, &London)[0].1,
            AlarmStatus::Scheduled {
                at_ms: london(2026, 12, 10, 6, 45)
            }
        );

        // The Core comes back with its stale copy (no snooze, no stop): the pending
        // actions are applied over it, so nothing rings again today.
        store.apply_core(vec![weekday_alarm(evening)], &London);
        assert_eq!(store.pending.len(), 2, "not confirmed yet");
        assert_eq!(
            store.statuses(at + 14 * MIN, &London)[0].1,
            AlarmStatus::Scheduled {
                at_ms: london(2026, 12, 10, 6, 45)
            }
        );
        // The Core applied them (as `apply_alarm_reports` does) and pushes again:
        // confirmed, so the queue empties.
        let mut core_copy = weekday_alarm(evening);
        for r in &store.pending {
            rule::apply_action(&mut core_copy, r.action, r.at_ms, r.minutes, &London);
        }
        store.apply_core(vec![core_copy], &London);
        assert!(store.pending.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_alarm_drops_its_pending_actions() {
        let evening = london(2026, 12, 8, 21, 0);
        let pending = [AlarmActionReport {
            id: 7,
            action: AlarmAction::Stop,
            at_ms: evening,
            minutes: 0,
        }];
        let (alarms, still) = merge(Vec::new(), &pending, &London);
        assert!(alarms.is_empty() && still.is_empty());
        // Acting on an alarm that isn't ringing changes nothing and queues nothing.
        let mut store = Store {
            alarms: vec![weekday_alarm(evening)],
            pending: Vec::new(),
        };
        assert!(!store.act(7, AlarmAction::Snooze, evening + MIN, 0, &London));
        assert!(store.pending.is_empty());
    }

    #[test]
    fn ring_changes_and_gentle_ramp() {
        let ringing = AlarmStatus::Ringing { since_ms: 0 };
        let next = AlarmStatus::Scheduled { at_ms: 99 };
        assert_eq!(ring_change(next, ringing, 0), Some(RingChange::Start));
        assert_eq!(ring_change(ringing, ringing, 5), None);
        assert_eq!(
            ring_change(ringing, AlarmStatus::Snoozed { until_ms: 9 }, 5),
            Some(RingChange::Snoozed)
        );
        assert_eq!(
            ring_change(ringing, next, 60_000),
            Some(RingChange::Stopped)
        );
        assert_eq!(
            ring_change(ringing, next, RING_LIMIT_MS),
            Some(RingChange::TimedOut)
        );
        assert_eq!(ring_change(next, next, 0), None);
        assert!((gentle_gain(true, Duration::ZERO) - GENTLE_FLOOR).abs() < 1e-6);
        assert!(gentle_gain(true, GENTLE_RAMP / 2) < 0.7);
        assert_eq!(gentle_gain(true, GENTLE_RAMP * 2), 1.0);
        assert_eq!(gentle_gain(false, Duration::ZERO), 1.0);
    }

    #[test]
    fn view_lists_soonest_first_with_status() {
        let evening = london(2026, 12, 8, 21, 0);
        let mut off = SharedAlarm::new(3, 5, 0, 0, evening);
        off.enabled = false;
        let store = Store {
            alarms: vec![off, weekday_alarm(evening)],
            pending: Vec::new(),
        };
        let v: Value = serde_json::from_str(&view_json(&store.statuses(evening, &London))).unwrap();
        assert_eq!(v[0]["id"], 7);
        assert_eq!(v[0]["status"], "scheduled");
        assert_eq!(v[0]["next_ms"], london(2026, 12, 9, 6, 45));
        assert_eq!(v[0]["sound"], "bell");
        assert_eq!(v[1]["status"], "off");
        assert!(v[1]["next_ms"].is_null());
    }

    #[test]
    fn tones_are_audible_and_distinct() {
        for name in ["bell", "chime", "beeps", "unknown"] {
            let (pcm, rate) = tone(name);
            assert_eq!(rate, crate::audio::TARGET_SAMPLE_RATE);
            assert!(pcm.iter().any(|s| s.unsigned_abs() > 8000), "{name}");
        }
        assert_ne!(tone("chime").0.len(), tone("beeps").0.len());
    }

    #[test]
    fn pending_actions_ride_the_outbound_frame() {
        let mut out = actions_outbound();
        out.changes.borrow_and_update();
        {
            let mut s = state().lock().unwrap();
            s.store.pending = vec![AlarmActionReport {
                id: 1,
                action: AlarmAction::Snooze,
                at_ms: 5,
                minutes: 0,
            }];
        }
        changed();
        assert!(out.changes.has_changed().unwrap());
        assert_eq!((out.frames)()[0].alarm_action_reports().unwrap().len(), 1);
        state().lock().unwrap().store.pending.clear();
    }
}
