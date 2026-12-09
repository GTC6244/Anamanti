//! Household timers, owned by the Core (`plans/TimersPlan.md`).
//!
//! - [`MAX_TIMER_SECS`]: the limit shared by every path that starts a timer (the LLM's
//!   `set_timer` tool in `llm::rig` and the System-1 `timer` fast path in `orchestrator`).
//! - [`TimerService`]: every timer in the house. A timer belongs to the display that
//!   rings it (by default the one it was set from), but any display can ask about,
//!   adjust or turn off any timer. The list is saved to `timers_path` so timers survive
//!   a Core restart, and pushed to every display over its persistent `role=timers`
//!   channel (`anamanti-timers`). Each display counts down and rings its own timers
//!   locally from that list, so an alarm still sounds when the Mac is unreachable; a
//!   display's "Cancel timer" button comes back as `anamanti-timer-dismiss`.
//!
//! A timer is *ringing* once its end time has passed; it stays in the list (ringing on
//! its display) until someone cancels or dismisses it. A timer that came due while the
//! Core or its display was down therefore rings as soon as the display reconnects.
//!
//! The household **alarms** (issue #212) live beside the timers, in the same saved
//! file and on the same channel — see [`alarm`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::wyoming::protocol::{SharedAlarm, SharedTimer, TimerContext, WyomingEvent};

pub mod alarm;
pub mod briefing;

/// Hard cap on a timer duration (24 h) so a mis-parsed request can't spin an
/// effectively-infinite timer. The `set_timer` tool clamps to it; the System-1 fast
/// path defers a longer request to System-2.
pub const MAX_TIMER_SECS: u64 = 24 * 60 * 60;

/// How many display names are remembered. The timers channel is open to the LAN, so a
/// stream of made-up `device_id`s must not grow the saved file without bound: past this,
/// a display with no timers is forgotten to make room.
const MAX_DISPLAYS: usize = 64;

/// One household timer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timer {
    /// Core-assigned id, stable for the timer's life (and across restarts).
    pub id: u32,
    /// Spoken name ("pasta"), `None` when unnamed.
    #[serde(default)]
    pub label: Option<String>,
    /// The `device_id` of the display that rings it.
    pub device_id: String,
    /// That display's friendly name when the timer was set ("Kitchen"), may be empty.
    #[serde(default)]
    pub display: String,
    /// Full duration in seconds (after any adjust).
    pub duration_secs: u64,
    /// Core wall-clock (Unix ms) when it comes due.
    pub ends_at_ms: u64,
}

impl Timer {
    /// Milliseconds left at `now_ms` (0 once due).
    pub fn remaining_ms(&self, now_ms: u64) -> u64 {
        self.ends_at_ms.saturating_sub(now_ms)
    }

    /// Whole seconds left at `now_ms`, rounded **up** (a just-started 5 min timer reads
    /// 300); 0 once due.
    pub fn remaining_secs(&self, now_ms: u64) -> u64 {
        self.remaining_ms(now_ms).div_ceil(1000)
    }

    /// Whether it has come due (its alarm rings until it is turned off).
    pub fn ringing(&self, now_ms: u64) -> bool {
        now_ms >= self.ends_at_ms
    }

    /// The spoken name, or `None` when unnamed.
    pub fn name(&self) -> Option<&str> {
        self.label.as_deref()
    }
}

/// What is saved to `timers_path`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// The next id to hand out (ids are never reused while the file lives).
    #[serde(default)]
    next_id: u32,
    #[serde(default)]
    timers: Vec<Timer>,
    /// Every display seen on a timers channel (at most [`MAX_DISPLAYS`]): `device_id` →
    /// friendly name. Lets a
    /// timer be set on a named display ("on the kitchen display") and keeps the name of
    /// a display that is offline.
    #[serde(default)]
    displays: BTreeMap<String, String>,
    /// Every alarm in the house (issue #212, [`alarm`]).
    #[serde(default)]
    alarms: Vec<SharedAlarm>,
    /// The next alarm id to hand out.
    #[serde(default)]
    next_alarm_id: u32,
    /// Each display's room mode as it last announced it (`"bedroom"`, …; issue #211),
    /// so an alarm set elsewhere can default to the bedroom display even while that
    /// display is offline. At most [`MAX_DISPLAYS`] are kept.
    #[serde(default)]
    rooms: BTreeMap<String, String>,
}

/// Why a named display couldn't be picked for a timer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownDisplay {
    /// The names of the displays the Core knows, sorted.
    pub known: Vec<String>,
}

/// Every timer in the house (see the module docs). Cheap to share behind an `Arc`.
pub struct TimerService {
    state: Mutex<State>,
    /// Where the list is saved; `None` keeps it in memory only (tests, or
    /// `timers_path: "off"`).
    path: Mutex<Option<PathBuf>>,
    /// Signalled on every change, so each timers channel re-sends the list.
    changes: watch::Sender<()>,
}

impl Default for TimerService {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                next_id: 1,
                next_alarm_id: 1,
                ..State::default()
            }),
            path: Mutex::new(None),
            changes: watch::channel(()).0,
        }
    }
}

impl std::fmt::Debug for TimerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimerService").finish_non_exhaustive()
    }
}

/// The Core's wall clock in Unix ms.
pub fn now_ms() -> u64 {
    crate::clock::now_millis() as u64
}

impl TimerService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load the saved list from `path` (a missing file is an empty list) and save every
    /// later change there. Timers that came due while the Core was down are kept, so
    /// they ring when their display reconnects.
    pub fn open(&self, path: &Path) -> Result<()> {
        let loaded = match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str::<State>(&text)
                .with_context(|| format!("parsing timers file {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => {
                return Err(e).with_context(|| format!("reading timers file {}", path.display()))
            }
        };
        {
            let mut state = self.state.lock().unwrap();
            let floor = loaded.timers.iter().map(|t| t.id).max().unwrap_or(0) + 1;
            state.next_id = loaded.next_id.max(floor).max(1);
            state.timers = loaded.timers;
            state.displays = loaded.displays;
            let alarm_floor = loaded.alarms.iter().map(|a| a.id).max().unwrap_or(0) + 1;
            state.next_alarm_id = loaded.next_alarm_id.max(alarm_floor).max(1);
            state.alarms = loaded.alarms;
            state.rooms = loaded.rooms;
        }
        *self.path.lock().unwrap() = Some(path.to_path_buf());
        self.changed();
        Ok(())
    }

    /// A receiver signalled whenever the list changes.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// Remember a display's friendly name (it opened its timers channel). Past
    /// [`MAX_DISPLAYS`] a display with no timers is forgotten first; when every
    /// remembered display has timers, the new one isn't remembered.
    pub fn display_seen(&self, device_id: &str, name: &str) {
        if device_id.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let name = name.trim().to_string();
        if state.displays.get(device_id) == Some(&name) {
            return;
        }
        if !state.displays.contains_key(device_id) && state.displays.len() >= MAX_DISPLAYS {
            let idle = state
                .displays
                .keys()
                .find(|id| {
                    !state.timers.iter().any(|t| &t.device_id == *id)
                        && !state.alarms.iter().any(|a| &a.device_id == *id)
                })
                .cloned();
            match idle {
                Some(id) => {
                    state.displays.remove(&id);
                }
                None => {
                    log::warn!("timers: not remembering display {device_id:?} (list full)");
                    return;
                }
            }
        }
        state.displays.insert(device_id.to_string(), name);
        self.save(&state);
    }

    /// The friendly name of `device_id`, empty when unknown or unnamed.
    pub fn display_name(&self, device_id: &str) -> String {
        self.state
            .lock()
            .unwrap()
            .displays
            .get(device_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Find a display by a spoken name ("kitchen", "the Kitchen display"): an exact
    /// case-insensitive match first, then a name containing the spoken words (or the
    /// other way round). Returns its `(device_id, name)`.
    pub fn find_display(&self, spoken: &str) -> Result<(String, String), UnknownDisplay> {
        let state = self.state.lock().unwrap();
        let want = normalize_display(spoken);
        let named = || state.displays.iter().filter(|(_, n)| !n.trim().is_empty());
        let exact = named().find(|(_, n)| normalize_display(n) == want);
        let partial = || {
            let mut hits = named().filter(|(_, n)| {
                let n = normalize_display(n);
                !want.is_empty() && (n.contains(&want) || want.contains(&n))
            });
            match (hits.next(), hits.next()) {
                (Some(one), None) => Some(one),
                _ => None, // none, or ambiguous
            }
        };
        match exact.or_else(partial) {
            Some((id, name)) => Ok((id.clone(), name.clone())),
            None => {
                let mut known: Vec<String> = named().map(|(_, n)| n.trim().to_string()).collect();
                known.sort();
                known.dedup();
                Err(UnknownDisplay { known })
            }
        }
    }

    /// Start a timer that rings on `device_id`, `secs` from `now_ms` (clamped to
    /// 1 s..=[`MAX_TIMER_SECS`]).
    pub fn start(&self, device_id: &str, label: Option<&str>, secs: u64, now_ms: u64) -> Timer {
        let secs = secs.clamp(1, MAX_TIMER_SECS);
        let mut state = self.state.lock().unwrap();
        let id = state.next_id.max(1);
        state.next_id = id.wrapping_add(1).max(1);
        let timer = Timer {
            id,
            label: clean_label(label),
            device_id: device_id.to_string(),
            display: state.displays.get(device_id).cloned().unwrap_or_default(),
            duration_secs: secs,
            ends_at_ms: now_ms + secs * 1000,
        };
        state.timers.push(timer.clone());
        self.save(&state);
        drop(state);
        self.changed();
        timer
    }

    /// Turn off the timers a cancel means and return them:
    /// - with `ids`, exactly those timers, on any display (how the LLM names particular
    ///   timers — "the ten-minute one", "the eggs and the bread");
    /// - with a `label`, every timer with that name, on any display;
    /// - with neither, the **ringing** timers when any is ringing anywhere ("stop" turns
    ///   the alarm off, not the other countdowns); else the timers on `device_id`. Another
    ///   display's countdown is never cancelled without its name or id.
    pub fn cancel(
        &self,
        label: Option<&str>,
        ids: &[u32],
        device_id: Option<&str>,
        now_ms: u64,
    ) -> Vec<Timer> {
        let mut state = self.state.lock().unwrap();
        let ids = pick(
            &state.timers,
            label,
            ids,
            device_id,
            now_ms,
            Purpose::Cancel,
        );
        let removed = take(&mut state.timers, &ids);
        if !removed.is_empty() {
            self.save(&state);
            drop(state);
            self.changed();
        }
        removed
    }

    /// Add (`delta_secs > 0`) or remove (`delta_secs < 0`) time on the countdowns an
    /// adjust means, returning them as adjusted: with `ids`, those running timers; with a
    /// `label`, the running timers with that name; with neither, the running timers on
    /// `device_id` when it has any, else every running timer. A ringing timer is never
    /// adjusted. Removing more than is left leaves one second; the result is capped at
    /// [`MAX_TIMER_SECS`].
    pub fn adjust(
        &self,
        label: Option<&str>,
        ids: &[u32],
        device_id: Option<&str>,
        delta_secs: i64,
        now_ms: u64,
    ) -> Vec<Timer> {
        let mut state = self.state.lock().unwrap();
        let ids = pick(
            &state.timers,
            label,
            ids,
            device_id,
            now_ms,
            Purpose::Adjust,
        );
        let mut adjusted = Vec::new();
        for t in state.timers.iter_mut().filter(|t| ids.contains(&t.id)) {
            let remaining = t.remaining_ms(now_ms) as i64;
            let new_remaining = remaining
                .saturating_add(delta_secs.saturating_mul(1000))
                .clamp(1000, (MAX_TIMER_SECS * 1000) as i64) as u64;
            let elapsed = (t.duration_secs * 1000).saturating_sub(remaining as u64);
            t.duration_secs = (elapsed + new_remaining).div_ceil(1000).max(1);
            t.ends_at_ms = now_ms + new_remaining;
            adjusted.push(t.clone());
        }
        if !adjusted.is_empty() {
            self.save(&state);
            drop(state);
            self.changed();
        }
        adjusted
    }

    /// The timers [`cancel`](Self::cancel) would turn off, without changing anything.
    pub fn cancel_targets(
        &self,
        label: Option<&str>,
        ids: &[u32],
        device_id: Option<&str>,
        now_ms: u64,
    ) -> Vec<Timer> {
        self.targets(label, ids, device_id, now_ms, Purpose::Cancel)
    }

    /// The timers [`adjust`](Self::adjust) would change, without changing anything.
    pub fn adjust_targets(
        &self,
        label: Option<&str>,
        ids: &[u32],
        device_id: Option<&str>,
        now_ms: u64,
    ) -> Vec<Timer> {
        self.targets(label, ids, device_id, now_ms, Purpose::Adjust)
    }

    fn targets(
        &self,
        label: Option<&str>,
        ids: &[u32],
        device_id: Option<&str>,
        now_ms: u64,
        purpose: Purpose,
    ) -> Vec<Timer> {
        let state = self.state.lock().unwrap();
        let ids = pick(&state.timers, label, ids, device_id, now_ms, purpose);
        state
            .timers
            .iter()
            .filter(|t| ids.contains(&t.id))
            .cloned()
            .collect()
    }

    /// Turn off timers by id (a display's "Cancel timer" button). Unknown ids are
    /// ignored. Returns how many were removed.
    pub fn dismiss(&self, ids: &[u32]) -> usize {
        let mut state = self.state.lock().unwrap();
        let removed = take(&mut state.timers, ids).len();
        if removed > 0 {
            self.save(&state);
            drop(state);
            self.changed();
        }
        removed
    }

    /// Every timer, soonest first.
    pub fn list(&self) -> Vec<Timer> {
        let mut timers = self.state.lock().unwrap().timers.clone();
        timers.sort_by_key(|t| (t.ends_at_ms, t.id));
        timers
    }

    /// The `anamanti-timers` frame for the display `device_id` at `now_ms`: every
    /// timer, with `own` set on the ones that display rings.
    pub fn frame_for(&self, device_id: &str, now_ms: u64) -> WyomingEvent {
        let state = self.state.lock().unwrap();
        let mut timers: Vec<&Timer> = state.timers.iter().collect();
        timers.sort_by_key(|t| (t.ends_at_ms, t.id));
        let shared: Vec<SharedTimer> = timers
            .into_iter()
            .map(|t| SharedTimer {
                id: t.id,
                label: t.label.clone().unwrap_or_default(),
                duration_secs: t.duration_secs,
                remaining_ms: t.remaining_ms(now_ms),
                ringing: t.ringing(now_ms),
                device_id: t.device_id.clone(),
                display: display_of(&state.displays, t),
                own: t.device_id == device_id,
            })
            .collect();
        WyomingEvent::timers(&shared)
    }

    /// The per-turn timer summary System-1 decides on, for a turn from `device_id`:
    /// every timer in the house counts, but "time left" prefers the speaking display's
    /// own timers when it has any.
    pub fn context_for(&self, device_id: Option<&str>, now_ms: u64) -> TimerContext {
        let state = self.state.lock().unwrap();
        let timers = &state.timers;
        let own: Vec<&Timer> = timers
            .iter()
            .filter(|t| device_id == Some(t.device_id.as_str()))
            .collect();
        let pool: Vec<&Timer> = if own.is_empty() {
            timers.iter().collect()
        } else {
            own
        };
        TimerContext {
            running: timers.len() as u32,
            here: timers
                .iter()
                .filter(|t| device_id == Some(t.device_id.as_str()))
                .count() as u32,
            ringing: timers.iter().filter(|t| t.ringing(now_ms)).count() as u32,
            next_remaining_secs: pool.iter().map(|t| t.remaining_secs(now_ms)).min(),
            labels: timers.iter().filter_map(|t| t.label.clone()).collect(),
            alarms_ringing: state
                .alarms
                .iter()
                .filter(|a| {
                    matches!(
                        crate::wyoming::protocol::alarm::status_at(
                            a,
                            now_ms as i64,
                            &chrono::Local
                        ),
                        crate::wyoming::protocol::AlarmStatus::Ringing { .. }
                    )
                })
                .count() as u32,
            alarms_ringing_here: state
                .alarms
                .iter()
                .filter(|a| {
                    device_id == Some(a.device_id.as_str())
                        && matches!(
                            crate::wyoming::protocol::alarm::status_at(
                                a,
                                now_ms as i64,
                                &chrono::Local
                            ),
                            crate::wyoming::protocol::AlarmStatus::Ringing { .. }
                        )
                })
                .count() as u32,
        }
    }

    /// The System-2 prompt block: every timer with its time left and where it rings,
    /// or an explicit "no timers" line, so the model answers timer questions from the
    /// live list rather than from earlier conversation.
    pub fn prompt_block(&self, device_id: Option<&str>, now_ms: u64) -> String {
        let timers = self.list();
        let mut block = String::from(
            "# Timers right now\nThis list is live and complete — answer any question about \
             timers from it alone, never from earlier conversation. To cancel or adjust \
             particular timers, pass their ids.",
        );
        if timers.is_empty() {
            block.push_str("\nNo timers are running.");
            return block;
        }
        let names = self.state.lock().unwrap().displays.clone();
        for t in &timers {
            let name = t
                .name()
                .map_or("unnamed timer".to_string(), |n| format!("{n} timer"));
            let length = crate::speech::duration(
                t.duration_secs as f64,
                crate::speech::DurationStyle::Exact,
            );
            let status = if t.ringing(now_ms) {
                "ringing now (time's up)".to_string()
            } else {
                format!(
                    "{} left",
                    crate::speech::duration(
                        t.remaining_secs(now_ms) as f64,
                        crate::speech::DurationStyle::Exact
                    )
                )
            };
            let display = display_of(&names, t);
            let place = match (device_id == Some(t.device_id.as_str()), display.is_empty()) {
                (true, _) => "on this display".to_string(),
                (false, false) => format!("on the {display} display"),
                (false, true) => "on another display".to_string(),
            };
            block.push_str(&format!(
                "\n- id {}: {name} (set for {length}): {status}, {place}",
                t.id
            ));
        }
        block
    }

    /// The `/timers.json` payload at Core time `now_ms` (the Companion app's Timers
    /// screen): `{ok, now_ms, displays:[{device_id, name, reported_at_ms, timers:[{id,
    /// label, duration_secs, remaining_secs, ringing, ends_at_ms}]}]}`. Displays are
    /// sorted by name, then id; timers soonest first. A display with no timers is left
    /// out.
    pub fn to_json(&self, now_ms: u64) -> Value {
        let state = self.state.lock().unwrap();
        let mut by_display: BTreeMap<&str, Vec<&Timer>> = BTreeMap::new();
        for t in &state.timers {
            by_display.entry(&t.device_id).or_default().push(t);
        }
        let mut list: Vec<(String, &str, Vec<&Timer>)> = by_display
            .into_iter()
            .map(|(id, ts)| (display_of(&state.displays, ts[0]), id, ts))
            .collect();
        list.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        let displays: Vec<Value> = list
            .into_iter()
            .map(|(name, device_id, mut timers)| {
                timers.sort_by_key(|t| (t.ends_at_ms, t.id));
                let timers: Vec<Value> = timers
                    .into_iter()
                    .map(|t| {
                        json!({
                            "id": t.id,
                            "label": t.label.clone().unwrap_or_default(),
                            "duration_secs": t.duration_secs,
                            "remaining_secs": t.remaining_secs(now_ms),
                            "ringing": t.ringing(now_ms),
                            "ends_at_ms": t.ends_at_ms,
                        })
                    })
                    .collect();
                json!({
                    "device_id": device_id,
                    "name": name,
                    "reported_at_ms": now_ms,
                    "timers": timers,
                })
            })
            .collect();
        json!({ "ok": true, "now_ms": now_ms, "displays": displays })
    }

    /// Tell every timers channel the list changed.
    fn changed(&self) {
        self.changes.send_replace(());
    }

    /// Save `state` to the timers file (best effort: a failed write is logged, the
    /// in-memory list stays authoritative). Written to a temp file and renamed, so a
    /// crash mid-write never leaves a half-written list.
    fn save(&self, state: &State) {
        let Some(path) = self.path.lock().unwrap().clone() else {
            return;
        };
        let write = || -> Result<()> {
            let text = serde_json::to_string_pretty(state)?;
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, text)?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        };
        if let Err(e) = write() {
            log::warn!("could not save timers to {}: {e:#}", path.display());
        }
    }
}

/// What a label-less selection is for (see [`TimerService::cancel`] /
/// [`TimerService::adjust`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Cancel,
    Adjust,
}

/// The ids a cancel/adjust means (see [`TimerService::cancel`] /
/// [`TimerService::adjust`] for the rules).
fn pick(
    timers: &[Timer],
    label: Option<&str>,
    ids: &[u32],
    device_id: Option<&str>,
    now_ms: u64,
    purpose: Purpose,
) -> Vec<u32> {
    let candidates: Vec<&Timer> = timers
        .iter()
        .filter(|t| purpose == Purpose::Cancel || !t.ringing(now_ms))
        .collect();
    if !ids.is_empty() {
        return candidates
            .iter()
            .filter(|t| ids.contains(&t.id))
            .map(|t| t.id)
            .collect();
    }
    if let Some(want) = label.map(normalize_label).filter(|l| !l.is_empty()) {
        return candidates
            .iter()
            .filter(|t| t.label.as_deref().map(normalize_label).as_deref() == Some(want.as_str()))
            .map(|t| t.id)
            .collect();
    }
    if purpose == Purpose::Cancel {
        let ringing: Vec<u32> = candidates
            .iter()
            .filter(|t| t.ringing(now_ms))
            .map(|t| t.id)
            .collect();
        if !ringing.is_empty() {
            return ringing;
        }
    }
    let here: Vec<u32> = candidates
        .iter()
        .filter(|t| device_id == Some(t.device_id.as_str()))
        .map(|t| t.id)
        .collect();
    if !here.is_empty() || purpose == Purpose::Cancel {
        return here;
    }
    candidates.iter().map(|t| t.id).collect()
}

/// Remove the timers with these ids, returning them.
fn take(timers: &mut Vec<Timer>, ids: &[u32]) -> Vec<Timer> {
    let (removed, kept): (Vec<Timer>, Vec<Timer>) =
        timers.drain(..).partition(|t| ids.contains(&t.id));
    *timers = kept;
    removed
}

/// The display name to show for `t`: the display's current name, else the one saved
/// on the timer.
fn display_of(names: &BTreeMap<String, String>, t: &Timer) -> String {
    display_of_name(names, &t.device_id, &t.display)
}

/// `device_id`'s current friendly name, else `saved` (the name kept on a timer/alarm).
fn display_of_name(names: &BTreeMap<String, String>, device_id: &str, saved: &str) -> String {
    names
        .get(device_id)
        .filter(|n| !n.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| saved.to_string())
}

/// A trimmed, non-empty label.
fn clean_label(label: Option<&str>) -> Option<String> {
    label
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
}

/// A label as compared: lowercase, with a leading "the " and a trailing " timer"
/// dropped, so "the Pasta timer" names the "pasta" timer.
fn normalize_label(label: &str) -> String {
    let l = label.trim().to_lowercase();
    let l = l.strip_prefix("the ").unwrap_or(&l);
    let l = l.strip_suffix(" timer").unwrap_or(l);
    l.trim().to_string()
}

/// A display name as compared: lowercase, with a leading "the " and a trailing
/// " display" dropped.
fn normalize_display(name: &str) -> String {
    let l = name.trim().to_lowercase();
    let l = l.strip_prefix("the ").unwrap_or(&l);
    let l = l
        .strip_suffix(" display")
        .or_else(|| l.strip_suffix(" screen"))
        .unwrap_or(l);
    l.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svc() -> TimerService {
        let s = TimerService::new();
        s.display_seen("dev-k", "Kitchen");
        s.display_seen("dev-b", "Bedroom");
        s
    }

    #[test]
    fn start_assigns_ids_owner_and_end_time() {
        let s = svc();
        let a = s.start("dev-k", Some(" pasta "), 300, 1_000);
        let b = s.start("dev-b", None, 0, 1_000); // clamped to 1 s
        assert_eq!((a.id, b.id), (1, 2));
        assert_eq!(a.label.as_deref(), Some("pasta"));
        assert_eq!(a.display, "Kitchen");
        assert_eq!(a.ends_at_ms, 301_000);
        assert_eq!(b.duration_secs, 1);
        let huge = s.start("dev-k", None, MAX_TIMER_SECS * 5, 0);
        assert_eq!(huge.duration_secs, MAX_TIMER_SECS);
    }

    #[test]
    fn remaining_rounds_up_and_ringing_starts_at_the_end_time() {
        let t = Timer {
            id: 1,
            label: None,
            device_id: "d".into(),
            display: String::new(),
            duration_secs: 300,
            ends_at_ms: 300_000,
        };
        assert_eq!(t.remaining_secs(600), 300);
        assert_eq!(t.remaining_secs(299_000), 1);
        assert!(!t.ringing(299_999));
        assert!(t.ringing(300_000));
        assert_eq!(t.remaining_secs(400_000), 0);
    }

    #[test]
    fn labelled_cancel_matches_any_display_and_ignores_the_word_timer() {
        let s = svc();
        s.start("dev-k", Some("pasta"), 300, 0);
        s.start("dev-b", Some("Laundry"), 300, 0);
        let gone = s.cancel(Some("the laundry timer"), &[], Some("dev-k"), 1_000);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].label.as_deref(), Some("Laundry"));
        assert!(s.cancel(Some("eggs"), &[], Some("dev-k"), 1_000).is_empty());
        assert_eq!(s.list().len(), 1);
    }

    #[test]
    fn unlabelled_cancel_takes_ringing_then_this_displays_never_anothers() {
        let s = svc();
        let ring = s.start("dev-b", None, 10, 0);
        let here = s.start("dev-k", None, 600, 0);
        s.start("dev-b", None, 900, 0);
        // Something is ringing (on another display): only it goes.
        let gone = s.cancel(None, &[], Some("dev-k"), 20_000);
        assert_eq!(gone.iter().map(|t| t.id).collect::<Vec<_>>(), [ring.id]);
        // Nothing ringing: this display's timers.
        let gone = s.cancel(None, &[], Some("dev-k"), 20_000);
        assert_eq!(gone.iter().map(|t| t.id).collect::<Vec<_>>(), [here.id]);
        // This display has none: another display's countdown stays.
        assert!(s.cancel(None, &[], Some("dev-k"), 20_000).is_empty());
        assert_eq!(s.list().len(), 1);
    }

    #[test]
    fn ids_pick_exactly_those_timers_on_any_display() {
        let s = svc();
        let a = s.start("dev-k", None, 600, 0);
        let b = s.start("dev-k", None, 300, 0);
        let c = s.start("dev-b", Some("eggs"), 900, 0);
        // One of this display's two unnamed timers, and another display's by id.
        let gone = s.cancel(None, &[b.id, c.id, 999], Some("dev-k"), 1_000);
        assert_eq!(gone.iter().map(|t| t.id).collect::<Vec<_>>(), [b.id, c.id]);
        assert_eq!(s.list(), vec![a.clone()]);
        // Ids win over a label, and adjust skips a ringing timer even by id.
        let d = s.start("dev-k", None, 5, 0);
        let got = s.adjust(Some("nope"), &[a.id, d.id], None, 60, 10_000);
        assert_eq!(got.iter().map(|t| t.id).collect::<Vec<_>>(), [a.id]);
    }

    #[test]
    fn adjust_shifts_countdowns_floors_at_one_second_and_skips_ringing() {
        let s = svc();
        let t = s.start("dev-k", Some("pasta"), 300, 0);
        s.start("dev-k", Some("tea"), 5, 0);
        // 100 s in: add a minute to pasta.
        let got = s.adjust(Some("pasta"), &[], None, 60, 100_000);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].ends_at_ms, 360_000);
        assert_eq!(got[0].duration_secs, 360);
        // Removing more than is left leaves one second.
        let got = s.adjust(Some("pasta"), &[], None, -10_000, 100_000);
        assert_eq!(got[0].ends_at_ms, 101_000);
        // Tea is ringing at 100 s, so an unlabelled adjust only touches pasta.
        let got = s.adjust(None, &[], Some("dev-k"), 30, 100_000);
        assert_eq!(got.iter().map(|x| x.id).collect::<Vec<_>>(), [t.id]);
    }

    #[test]
    fn dismiss_removes_by_id() {
        let s = svc();
        let a = s.start("dev-k", None, 60, 0);
        assert_eq!(s.dismiss(&[a.id, 999]), 1);
        assert_eq!(s.dismiss(&[a.id]), 0);
    }

    #[test]
    fn frame_marks_the_receivers_own_timers() {
        let s = svc();
        s.start("dev-k", Some("pasta"), 60, 0);
        s.start("dev-b", None, 30, 0);
        let timers = s.frame_for("dev-k", 10_000).shared_timers().unwrap();
        // Soonest first.
        assert_eq!(timers[0].device_id, "dev-b");
        assert_eq!(timers[0].display, "Bedroom");
        assert!(!timers[0].own);
        assert_eq!(timers[0].remaining_ms, 20_000);
        assert!(timers[1].own && timers[1].label == "pasta");
    }

    #[test]
    fn context_counts_everything_but_prefers_this_displays_time_left() {
        let s = svc();
        assert_eq!(s.context_for(Some("dev-k"), 0), TimerContext::default());
        s.start("dev-b", None, 30, 0);
        s.start("dev-k", Some("pasta"), 600, 0);
        let here = s.context_for(Some("dev-k"), 0);
        assert_eq!(here.running, 2);
        assert_eq!((here.here, here.ringing), (1, 0));
        assert_eq!(s.context_for(Some("dev-k"), 31_000).ringing, 1);
        assert_eq!(here.next_remaining_secs, Some(600));
        assert_eq!(here.labels, ["pasta"]);
        // A display with no timers of its own hears the soonest in the house.
        assert_eq!(
            s.context_for(Some("dev-x"), 0).next_remaining_secs,
            Some(30)
        );
    }

    #[test]
    fn prompt_block_lists_timers_or_says_there_are_none() {
        let s = svc();
        assert!(s
            .prompt_block(Some("dev-k"), 0)
            .ends_with("No timers are running."));
        s.start("dev-k", Some("pasta"), 300, 0);
        s.start("dev-b", None, 5, 0);
        let block = s.prompt_block(Some("dev-k"), 10_000);
        assert!(block.contains(
            "- id 2: unnamed timer (set for 5 seconds): ringing now (time's up), on the Bedroom display"
        ));
        assert!(
            block.contains(
                "- id 1: pasta timer (set for 5 minutes): 4 minutes 50 seconds left, on this display"
            ),
            "{block}"
        );
    }

    #[test]
    fn find_display_matches_exact_then_partial_and_lists_known() {
        let s = svc();
        s.display_seen("dev-o", "Office Upstairs");
        assert_eq!(s.find_display("the kitchen display").unwrap().0, "dev-k");
        assert_eq!(s.find_display("office").unwrap().0, "dev-o");
        let err = s.find_display("garage").unwrap_err();
        assert_eq!(err.known, ["Bedroom", "Kitchen", "Office Upstairs"]);
    }

    #[test]
    fn to_json_groups_by_display_soonest_first() {
        let s = svc();
        s.start("dev-k", Some("pasta"), 125, 10_000);
        s.start("dev-k", None, 30, 10_000);
        s.start("dev-b", Some("tea"), 5, 0);
        let v = s.to_json(10_000 + 20_500);
        assert_eq!(v["displays"][0]["name"], "Bedroom");
        assert_eq!(v["displays"][0]["timers"][0]["ringing"], true);
        assert_eq!(v["displays"][0]["timers"][0]["remaining_secs"], 0);
        let kitchen = &v["displays"][1];
        assert_eq!(kitchen["device_id"], "dev-k");
        assert_eq!(kitchen["timers"][0]["remaining_secs"], 10);
        assert_eq!(kitchen["timers"][0]["ends_at_ms"], 40_000);
        assert_eq!(kitchen["timers"][1]["label"], "pasta");
        assert_eq!(kitchen["timers"][1]["remaining_secs"], 105);
    }

    #[test]
    fn saves_and_reloads_timers_and_names() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "anamanti-timers-{}-{nanos}.json",
            std::process::id()
        ));
        let s = TimerService::new();
        s.open(&path).unwrap();
        s.display_seen("dev-k", "Kitchen");
        let a = s.start("dev-k", Some("pasta"), 60, 0);
        s.start("dev-k", None, 60, 0);
        s.cancel(Some("pasta"), &[], None, 1_000);
        s.cancel(None, &[], Some("dev-k"), 1_000); // nothing ringing: this display's timers

        let b = s.start("dev-k", Some("eggs"), 60, 0);
        let again = TimerService::new();
        again.open(&path).unwrap();
        assert_eq!(again.list(), vec![b.clone()]);
        assert_eq!(again.display_name("dev-k"), "Kitchen");
        // Ids keep counting up after a reload.
        assert!(again.start("dev-k", None, 5, 0).id > b.id.max(a.id));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remembered_displays_are_capped_and_idle_ones_make_room() {
        let s = TimerService::new();
        for i in 0..MAX_DISPLAYS {
            s.display_seen(&format!("dev-{i}"), &format!("D{i}"));
        }
        // Every display but dev-0 has a timer.
        for i in 1..MAX_DISPLAYS {
            s.start(&format!("dev-{i}"), None, 60, 0);
        }
        s.display_seen("dev-new", "New");
        assert_eq!(s.display_name("dev-new"), "New");
        assert_eq!(s.display_name("dev-0"), "", "the idle display made room");
        // Now every remembered display has a timer except the new one.
        s.start("dev-new", None, 60, 0);
        s.display_seen("dev-spam", "Spam");
        assert_eq!(s.display_name("dev-spam"), "", "a full list takes no more");
        assert_eq!(s.state.lock().unwrap().displays.len(), MAX_DISPLAYS);
    }

    #[test]
    fn changes_are_signalled() {
        let s = svc();
        let mut rx = s.subscribe();
        rx.borrow_and_update();
        s.start("dev-k", None, 5, 0);
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        assert!(s.cancel(Some("nope"), &[], None, 0).is_empty());
        assert!(!rx.has_changed().unwrap(), "a no-op doesn't signal");
    }
}
