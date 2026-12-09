//! Household alarms (issue #212, `plans/TimersPlan.md` § Alarms).
//!
//! An alarm is a timer with a wall-clock time and a repeat rule instead of a duration,
//! so it lives beside the timers: in the same [`TimerService`], the same saved file
//! (`timers_path`) and the same `role=timers` channel. The Core owns the list; the
//! display that rings an alarm schedules its next occurrence itself (from the shared
//! rule in [`anamanti_protocol::alarm`]) so it rings with the Core offline, and reports
//! snoozes and stops back (`anamanti-alarm-actions`).
//!
//! Where a new alarm rings: the display named in the request; else the display being
//! spoken to when it is in Bedroom mode; else the household's Bedroom display (a
//! wake-up alarm set in the kitchen rings by the bed); else the display spoken to.
//!
//! Every public method works in the Core's local time zone (`chrono::Local`); the
//! `*_in` variants take the zone, for tests.

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone};
use serde_json::{json, Value};

use super::{display_of_name, normalize_display, now_ms, TimerService, MAX_DISPLAYS};
use crate::wyoming::protocol::alarm::{self as rule, days, AlarmAction, AlarmStatus};
use crate::wyoming::protocol::{AlarmActionReport, SharedAlarm, WyomingEvent};

/// The room mode whose display a wake-up alarm defaults to.
pub const BEDROOM: &str = "bedroom";

/// The most alarms the house keeps (the edit frame is open to the LAN).
pub const MAX_ALARMS: usize = 64;

/// Where a new alarm will ring, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlarmPlace {
    pub device_id: String,
    /// The display's friendly name (may be empty).
    pub name: String,
    /// True when it was moved off the speaking display to the Bedroom display.
    pub bedroom_default: bool,
}

/// Why no display could be picked for a new alarm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceError {
    /// The named display isn't known; the known names, sorted.
    Unknown { spoken: String, known: Vec<String> },
    /// No display was named and the speaking display didn't identify itself.
    NoDisplay,
}

impl std::fmt::Display for PlaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlaceError::Unknown { spoken, known } if known.is_empty() => {
                write!(f, "there is no display called \"{spoken}\"")
            }
            PlaceError::Unknown { spoken, known } => write!(
                f,
                "there is no display called \"{spoken}\"; the displays are: {}",
                known.join(", ")
            ),
            PlaceError::NoDisplay => write!(
                f,
                "this display hasn't identified itself to the Core yet, so an alarm set on it \
                 couldn't ring; try again in a moment or name a display"
            ),
        }
    }
}

impl TimerService {
    /// Remember `device_id`'s room mode (from its notify `anamanti-hello`, issue #211).
    /// An empty room clears it.
    pub fn display_room_seen(&self, device_id: &str, room_mode: &str) {
        if device_id.is_empty() {
            return;
        }
        let room = room_mode.trim().to_ascii_lowercase();
        let mut state = self.state.lock().unwrap();
        if state.rooms.get(device_id).map(String::as_str) == Some(room.as_str())
            || (room.is_empty() && !state.rooms.contains_key(device_id))
        {
            return;
        }
        if room.is_empty() {
            state.rooms.remove(device_id);
        } else if state.rooms.contains_key(device_id) || state.rooms.len() < MAX_DISPLAYS {
            state.rooms.insert(device_id.to_string(), room);
        } else {
            return;
        }
        self.save(&state);
    }

    /// The displays whose last announced room mode is `room` (`(device_id, name)`,
    /// sorted by name then id).
    pub fn displays_in_room(&self, room: &str) -> Vec<(String, String)> {
        let want = room.trim().to_ascii_lowercase();
        let state = self.state.lock().unwrap();
        let mut out: Vec<(String, String)> = state
            .rooms
            .iter()
            .filter(|(_, r)| **r == want)
            .map(|(id, _)| {
                (
                    id.clone(),
                    state.displays.get(id).cloned().unwrap_or_default(),
                )
            })
            .collect();
        out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Every display the Core remembers: `(device_id, name, room mode)`, sorted by name
    /// then id (the admin page's "ring on" list).
    pub fn known_displays(&self) -> Vec<(String, String, String)> {
        let state = self.state.lock().unwrap();
        let mut out: Vec<(String, String, String)> = state
            .displays
            .iter()
            .map(|(id, name)| {
                (
                    id.clone(),
                    name.clone(),
                    state.rooms.get(id).cloned().unwrap_or_default(),
                )
            })
            .collect();
        out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Where a new alarm rings (see the module docs): `named` is the display the request
    /// names, `speaking` the display being spoken to.
    pub fn alarm_place(
        &self,
        speaking: Option<&str>,
        named: Option<&str>,
    ) -> Result<AlarmPlace, PlaceError> {
        if let Some(spoken) = named.map(str::trim).filter(|s| !s.is_empty()) {
            return match self.find_display(spoken) {
                Ok((device_id, name)) => Ok(AlarmPlace {
                    device_id,
                    name,
                    bedroom_default: false,
                }),
                Err(e) => Err(PlaceError::Unknown {
                    spoken: spoken.to_string(),
                    known: e.known,
                }),
            };
        }
        let speaking = speaking.filter(|s| !s.is_empty());
        let bedroom = self.displays_in_room(BEDROOM);
        let here_is_bedroom = speaking.is_some_and(|id| bedroom.iter().any(|(b, _)| b == id));
        match (speaking, bedroom.first()) {
            (Some(id), _) if here_is_bedroom => Ok(AlarmPlace {
                device_id: id.to_string(),
                name: self.display_name(id),
                bedroom_default: false,
            }),
            (_, Some((id, name))) => Ok(AlarmPlace {
                device_id: id.clone(),
                name: name.clone(),
                bedroom_default: speaking != Some(id.as_str()),
            }),
            (Some(id), None) => Ok(AlarmPlace {
                device_id: id.to_string(),
                name: self.display_name(id),
                bedroom_default: false,
            }),
            (None, None) => Err(PlaceError::NoDisplay),
        }
    }

    /// Add an alarm from `template` (its rule and options; id/state are filled in)
    /// ringing on `device_id`, counting from `now_ms`. Setting an alarm that already
    /// exists on that display (same time and repeat days) switches that one back on
    /// instead of adding a duplicate. Returns the saved alarm, or a speakable error when
    /// the house already has [`MAX_ALARMS`] alarms and none is switched off to make room.
    pub fn add_alarm(
        &self,
        template: SharedAlarm,
        device_id: &str,
        now_ms: i64,
    ) -> Result<SharedAlarm, String> {
        let mut a = template;
        a.normalize();
        a.device_id = device_id.to_string();
        a.enabled = true;
        a.after_ms = now_ms;
        a.snoozed_until_ms = 0;
        a.own = false;
        let mut state = self.state.lock().unwrap();
        a.display = state.displays.get(device_id).cloned().unwrap_or_default();
        let same = state.alarms.iter_mut().find(|x| {
            x.device_id == a.device_id
                && x.hour == a.hour
                && x.minute == a.minute
                && x.days == a.days
                && x.date == a.date
        });
        let saved = match same {
            Some(existing) => {
                a.id = existing.id;
                if a.label.is_empty() {
                    a.label = existing.label.clone();
                }
                *existing = a.clone();
                a
            }
            None => {
                if state.alarms.len() >= MAX_ALARMS {
                    // Make room by forgetting the oldest switched-off alarm; with every
                    // one on, refuse (the edit frame is open to the LAN).
                    match state.alarms.iter().position(|x| !x.enabled) {
                        Some(i) => {
                            state.alarms.remove(i);
                        }
                        None => {
                            return Err(format!(
                                "There are already {MAX_ALARMS} alarms. Delete one first."
                            ))
                        }
                    }
                }
                a.id = state.next_alarm_id.max(1);
                state.next_alarm_id = a.id.wrapping_add(1).max(1);
                state.alarms.push(a.clone());
                a
            }
        };
        self.save(&state);
        drop(state);
        self.changed();
        Ok(saved)
    }

    /// Save an alarm edited on a display or the admin page: id `0` adds it (ringing on
    /// `device_id`, or `edited.device_id` when set); otherwise it replaces that alarm's
    /// rule and options. A changed time, repeat or on/off restarts its schedule from
    /// `now_ms`. Errors are speakable.
    pub fn save_alarm(
        &self,
        mut edited: SharedAlarm,
        device_id: &str,
        now_ms: i64,
    ) -> Result<SharedAlarm, String> {
        edited.normalize();
        if !edited.is_valid() {
            return Err("That isn't a valid alarm time.".into());
        }
        if edited.id == 0 {
            let owner = if edited.device_id.trim().is_empty() {
                device_id.to_string()
            } else {
                edited.device_id.trim().to_string()
            };
            if owner.is_empty() {
                return Err("Pick a display for the alarm to ring on.".into());
            }
            let enabled = edited.enabled;
            let mut saved = self.add_alarm(edited, &owner, now_ms)?;
            if !enabled {
                saved = self.update_alarm(saved.id, |a| a.enabled = false)?;
            }
            return Ok(saved);
        }
        self.update_alarm(edited.id, |a| {
            let restart = a.hour != edited.hour
                || a.minute != edited.minute
                || a.days != edited.days
                || a.date != edited.date
                || (edited.enabled && !a.enabled);
            a.label = edited.label.clone();
            a.hour = edited.hour;
            a.minute = edited.minute;
            a.days = edited.days;
            a.date = edited.date.clone();
            a.enabled = edited.enabled;
            a.sound = edited.sound.clone();
            a.gentle = edited.gentle;
            a.sunrise = edited.sunrise;
            a.briefing = edited.briefing;
            a.snooze_mins = edited.snooze_mins;
            if !edited.device_id.trim().is_empty() {
                a.device_id = edited.device_id.trim().to_string();
            }
            if restart || !a.enabled {
                a.after_ms = now_ms;
                a.snoozed_until_ms = 0;
            }
        })
    }

    /// Change alarm `id` in place (and save + signal). `Err` when there is no such alarm.
    fn update_alarm(
        &self,
        id: u32,
        f: impl FnOnce(&mut SharedAlarm),
    ) -> Result<SharedAlarm, String> {
        let mut state = self.state.lock().unwrap();
        let names = state.displays.clone();
        let Some(a) = state.alarms.iter_mut().find(|a| a.id == id) else {
            return Err("That alarm no longer exists.".into());
        };
        f(a);
        a.display = names.get(&a.device_id).cloned().unwrap_or_default();
        let saved = a.clone();
        self.save(&state);
        drop(state);
        self.changed();
        Ok(saved)
    }

    /// Delete the alarms with these ids, returning them.
    pub fn delete_alarms(&self, ids: &[u32]) -> Vec<SharedAlarm> {
        let mut state = self.state.lock().unwrap();
        let (gone, kept): (Vec<SharedAlarm>, Vec<SharedAlarm>) =
            state.alarms.drain(..).partition(|a| ids.contains(&a.id));
        state.alarms = kept;
        if !gone.is_empty() {
            self.save(&state);
            drop(state);
            self.changed();
        }
        gone
    }

    /// Skip the next occurrence of each alarm in `ids` ("skip tomorrow's alarm"),
    /// returning each changed alarm with the occurrence it skipped.
    pub fn skip_next_alarms(&self, ids: &[u32], now_ms: i64) -> Vec<(SharedAlarm, i64)> {
        self.skip_next_alarms_in(ids, now_ms, &Local)
    }

    pub fn skip_next_alarms_in<Tz: TimeZone>(
        &self,
        ids: &[u32],
        now_ms: i64,
        tz: &Tz,
    ) -> Vec<(SharedAlarm, i64)> {
        self.mutate_alarms(|alarms| {
            alarms
                .iter_mut()
                .filter(|a| ids.contains(&a.id))
                .filter_map(|a| rule::skip_next(a, now_ms, tz).map(|t| (a.clone(), t)))
                .collect()
        })
    }

    /// Pause alarms until `until_ms` ("no alarms until Monday"): each alarm in `ids`
    /// (every alarm when empty) next rings at or after `until_ms`; a one-off that would
    /// have rung before then is switched off. Returns the alarms changed.
    pub fn pause_alarms(&self, ids: &[u32], until_ms: i64, now_ms: i64) -> Vec<SharedAlarm> {
        self.pause_alarms_in(ids, until_ms, now_ms, &Local)
    }

    pub fn pause_alarms_in<Tz: TimeZone>(
        &self,
        ids: &[u32],
        until_ms: i64,
        now_ms: i64,
        tz: &Tz,
    ) -> Vec<SharedAlarm> {
        self.mutate_alarms(|alarms| {
            let mut changed = Vec::new();
            for a in alarms
                .iter_mut()
                .filter(|a| ids.is_empty() || ids.contains(&a.id))
            {
                rule::settle(a, now_ms, tz);
                if !a.enabled {
                    continue;
                }
                let next = rule::status_at(a, now_ms, tz).next_ring_ms();
                if next.is_none_or(|t| t >= until_ms) {
                    continue;
                }
                a.snoozed_until_ms = 0;
                if a.repeats() {
                    a.after_ms = a.after_ms.max(until_ms - 1);
                } else {
                    a.enabled = false;
                }
                changed.push(a.clone());
            }
            changed
        })
    }

    /// Apply snoozes/stops a display reported (`anamanti-alarm-actions`). Each is
    /// idempotent, so a resent action changes nothing. Returns how many changed.
    pub fn apply_alarm_reports(&self, reports: &[AlarmActionReport]) -> usize {
        self.apply_alarm_reports_in(reports, &Local)
    }

    pub fn apply_alarm_reports_in<Tz: TimeZone>(
        &self,
        reports: &[AlarmActionReport],
        tz: &Tz,
    ) -> usize {
        self.mutate_alarms(|alarms| {
            let mut n = 0;
            for r in reports {
                if let Some(a) = alarms.iter_mut().find(|a| a.id == r.id) {
                    if rule::apply_action(a, r.action, r.at_ms, r.minutes, tz) {
                        n += 1;
                    }
                }
            }
            n
        })
    }

    /// The alarms a voice "snooze" (`Snooze`) or "stop the alarm" (`Stop`) from
    /// `device_id` means at `now_ms`: the ringing ones on that display (for a stop, its
    /// snoozed ones too), else the ringing ones anywhere. Nothing changes.
    pub fn voice_alarm_targets(
        &self,
        action: AlarmAction,
        device_id: Option<&str>,
        now_ms: i64,
    ) -> Vec<SharedAlarm> {
        self.voice_alarm_targets_in(action, device_id, now_ms, &Local)
    }

    pub fn voice_alarm_targets_in<Tz: TimeZone>(
        &self,
        action: AlarmAction,
        device_id: Option<&str>,
        now_ms: i64,
        tz: &Tz,
    ) -> Vec<SharedAlarm> {
        let state = self.state.lock().unwrap();
        let matches = |a: &&SharedAlarm, here_only: bool| {
            let here = device_id == Some(a.device_id.as_str());
            match rule::status_at(a, now_ms, tz) {
                AlarmStatus::Ringing { .. } => here || !here_only,
                AlarmStatus::Snoozed { .. } => action == AlarmAction::Stop && here,
                _ => false,
            }
        };
        let here: Vec<SharedAlarm> = state
            .alarms
            .iter()
            .filter(|a| matches(a, true))
            .cloned()
            .collect();
        if !here.is_empty() {
            return here;
        }
        state
            .alarms
            .iter()
            .filter(|a| matches(a, false))
            .cloned()
            .collect()
    }

    /// Snooze or stop the alarms a voice request from `device_id` means (see
    /// [`voice_alarm_targets`](Self::voice_alarm_targets)); `minutes` 0 = each alarm's
    /// own snooze length. Returns the alarms changed.
    pub fn voice_alarm_action(
        &self,
        action: AlarmAction,
        minutes: u32,
        device_id: Option<&str>,
        now_ms: i64,
    ) -> Vec<SharedAlarm> {
        self.voice_alarm_action_in(action, minutes, device_id, now_ms, &Local)
    }

    pub fn voice_alarm_action_in<Tz: TimeZone>(
        &self,
        action: AlarmAction,
        minutes: u32,
        device_id: Option<&str>,
        now_ms: i64,
        tz: &Tz,
    ) -> Vec<SharedAlarm> {
        let ids: Vec<u32> = self
            .voice_alarm_targets_in(action, device_id, now_ms, tz)
            .iter()
            .map(|a| a.id)
            .collect();
        self.mutate_alarms(|alarms| {
            alarms
                .iter_mut()
                .filter(|a| ids.contains(&a.id))
                .filter_map(|a| {
                    rule::apply_action(a, action, now_ms, minutes, tz).then(|| a.clone())
                })
                .collect()
        })
    }

    /// Run `f` over the alarm list; save + signal when any alarm changed.
    fn mutate_alarms<R>(&self, f: impl FnOnce(&mut Vec<SharedAlarm>) -> R) -> R {
        let mut state = self.state.lock().unwrap();
        let before = state.alarms.clone();
        let out = f(&mut state.alarms);
        if state.alarms != before {
            self.save(&state);
            drop(state);
            self.changed();
        }
        out
    }

    /// Every alarm as of `now_ms`, past unanswered occurrences settled (and saved),
    /// soonest ring first, switched-off ones last.
    pub fn alarms(&self, now_ms: i64) -> Vec<SharedAlarm> {
        self.alarms_in(now_ms, &Local)
    }

    pub fn alarms_in<Tz: TimeZone>(&self, now_ms: i64, tz: &Tz) -> Vec<SharedAlarm> {
        let mut list = self.mutate_alarms(|alarms| {
            for a in alarms.iter_mut() {
                rule::settle(a, now_ms, tz);
            }
            alarms.clone()
        });
        let names = self.state.lock().unwrap().displays.clone();
        for a in &mut list {
            a.display = display_of_name(&names, &a.device_id, &a.display);
        }
        list.sort_by_key(|a| {
            let next = rule::status_at(a, now_ms, tz).next_ring_ms();
            (next.is_none(), next.unwrap_or(i64::MAX), a.id)
        });
        list
    }

    /// The `anamanti-alarms` frame for the display `device_id`: every alarm, with `own`
    /// set on the ones it rings.
    pub fn alarms_frame_for(&self, device_id: &str, now_ms: i64) -> WyomingEvent {
        let list: Vec<SharedAlarm> = self
            .alarms(now_ms)
            .into_iter()
            .map(|mut a| {
                a.own = a.device_id == device_id;
                a
            })
            .collect();
        WyomingEvent::alarms(&list)
    }

    /// Whether one of `device_id`'s alarms is ringing at `now_ms` — what a bare "stop"
    /// said to that display may turn off (`orchestrator/alarm.rs`).
    pub fn alarm_ringing_on(&self, device_id: Option<&str>, now_ms: i64) -> bool {
        self.alarm_ringing_on_in(device_id, now_ms, &Local)
    }

    pub fn alarm_ringing_on_in<Tz: TimeZone>(
        &self,
        device_id: Option<&str>,
        now_ms: i64,
        tz: &Tz,
    ) -> bool {
        let Some(device_id) = device_id.filter(|d| !d.is_empty()) else {
            return false;
        };
        let state = self.state.lock().unwrap();
        state.alarms.iter().any(|a| {
            a.device_id == device_id
                && matches!(rule::status_at(a, now_ms, tz), AlarmStatus::Ringing { .. })
        })
    }

    /// How many alarms are ringing right now (any display).
    pub fn alarms_ringing(&self, now_ms: i64) -> u32 {
        let state = self.state.lock().unwrap();
        state
            .alarms
            .iter()
            .filter(|a| {
                matches!(
                    rule::status_at(a, now_ms, &Local),
                    AlarmStatus::Ringing { .. }
                )
            })
            .count() as u32
    }

    /// The System-2 prompt block: every alarm with its id, time, repeat, display and
    /// what it does next, or "No alarms are set." — so alarm questions are answered
    /// from the live list.
    pub fn alarm_prompt_block(&self, device_id: Option<&str>, now_ms: i64) -> String {
        self.alarm_prompt_block_in(device_id, now_ms, &Local)
    }

    pub fn alarm_prompt_block_in<Tz: TimeZone>(
        &self,
        device_id: Option<&str>,
        now_ms: i64,
        tz: &Tz,
    ) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        let alarms = self.alarms_in(now_ms, tz);
        let mut block = String::from(
            "# Alarms right now\nThis list is live and complete — answer any question about \
             alarms from it alone. To change particular alarms, pass their ids.",
        );
        if alarms.is_empty() {
            block.push_str("\nNo alarms are set.");
            return block;
        }
        for a in &alarms {
            let place = match (
                device_id == Some(a.device_id.as_str()),
                a.display.is_empty(),
            ) {
                (true, _) => "on this display".to_string(),
                (false, false) => format!("on the {} display", a.display),
                (false, true) => "on another display".to_string(),
            };
            let status = describe_status(rule::status_at(a, now_ms, tz), now_ms, tz);
            block.push_str(&format!(
                "\n- id {}: {}, {place}: {status}",
                a.id,
                describe_alarm(a)
            ));
        }
        block
    }

    /// The alarms for `/timers.json` and the admin page: `[{id, label, time, hour,
    /// minute, days, repeat, date, enabled, sound, gentle, sunrise, briefing,
    /// snooze_mins, device_id, display, status, next_ms}]`, soonest first.
    pub fn alarms_json(&self, now_ms: i64) -> Value {
        let list: Vec<Value> = self
            .alarms(now_ms)
            .iter()
            .map(|a| {
                let status = rule::status_at(a, now_ms, &Local);
                json!({
                    "id": a.id,
                    "label": a.label,
                    "time": spoken_time(a.hour, a.minute),
                    "hour": a.hour,
                    "minute": a.minute,
                    "days": a.days,
                    "repeat": days::describe(a.days),
                    "date": a.date,
                    "enabled": a.enabled,
                    "sound": a.sound(),
                    "gentle": a.gentle,
                    "sunrise": a.sunrise,
                    "briefing": a.briefing,
                    "snooze_mins": a.snooze_mins(),
                    "device_id": a.device_id,
                    "display": a.display,
                    "status": status.name(),
                    "next_ms": status.next_ring_ms(),
                })
            })
            .collect();
        Value::Array(list)
    }

    /// The alarms a request means by `ids`, else by `label` (any display), else this
    /// display's alarms. Nothing changes.
    pub fn alarm_targets(
        &self,
        ids: &[u32],
        label: Option<&str>,
        device_id: Option<&str>,
    ) -> Vec<SharedAlarm> {
        let list = self.alarms(now_ms() as i64);
        if !ids.is_empty() {
            return list.into_iter().filter(|a| ids.contains(&a.id)).collect();
        }
        if let Some(want) = label.map(normalize_alarm_label).filter(|l| !l.is_empty()) {
            return list
                .into_iter()
                .filter(|a| normalize_alarm_label(&a.label) == want)
                .collect();
        }
        list.into_iter()
            .filter(|a| device_id == Some(a.device_id.as_str()))
            .collect()
    }
}

/// An alarm label as compared: lowercase, without a leading "the " or a trailing
/// " alarm".
fn normalize_alarm_label(label: &str) -> String {
    let l = label.trim().to_lowercase();
    let l = l.strip_prefix("the ").unwrap_or(&l);
    let l = l.strip_suffix(" alarm").unwrap_or(l);
    normalize_display(l)
}

/// Read a clock time: `"06:45"`, `"6:45"`, `"7"`, `"7am"`, `"6:45 pm"`, `"18:30"`.
pub fn parse_clock(text: &str) -> Option<(u8, u8)> {
    let t = text.trim().to_lowercase().replace('.', "");
    let (body, pm) = if let Some(b) = t.strip_suffix("pm") {
        (b.trim(), Some(true))
    } else if let Some(b) = t.strip_suffix("am") {
        (b.trim(), Some(false))
    } else {
        (t.as_str(), None)
    };
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h.trim().parse::<u8>().ok()?, m.trim().parse::<u8>().ok()?),
        None => (body.trim().parse::<u8>().ok()?, 0),
    };
    if m > 59 {
        return None;
    }
    let h = match pm {
        Some(_) if !(1..=12).contains(&h) => return None,
        Some(true) => h % 12 + 12,
        Some(false) => h % 12,
        None if h < 24 => h,
        None => return None,
    };
    Some((h, m))
}

/// "6:45 AM", "7 AM", "12:30 PM".
pub fn spoken_time(hour: u8, minute: u8) -> String {
    let (h12, ampm) = match hour {
        0 => (12, "AM"),
        1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        h => (h - 12, "PM"),
    };
    if minute == 0 {
        format!("{h12} {ampm}")
    } else {
        format!("{h12}:{minute:02} {ampm}")
    }
}

/// "the 6:45 AM weekdays alarm (work)" style description: time, repeat, label.
pub fn describe_alarm(a: &SharedAlarm) -> String {
    let mut s = format!("{} alarm", spoken_time(a.hour, a.minute));
    if a.repeats() {
        s.push_str(&format!(", {}", days::describe(a.days)));
    } else if let Some(d) = a.one_off_date() {
        s.push_str(&format!(", once on {}", d.format("%A %B %-d")));
    } else {
        s.push_str(", once");
    }
    if !a.label.is_empty() {
        s.push_str(&format!(" called \"{}\"", a.label));
    }
    s
}

/// When `at_ms` is, from `now_ms`, aloud: "today at 6:45 AM", "tomorrow at 7 AM",
/// "on Friday at 7 AM", "on December 24 at 7 AM".
pub fn spoken_when<Tz: TimeZone>(at_ms: i64, now_ms: i64, tz: &Tz) -> String {
    let (Some(at), Some(now)) = (
        DateTime::from_timestamp_millis(at_ms),
        DateTime::from_timestamp_millis(now_ms),
    ) else {
        return String::new();
    };
    let at = at.with_timezone(tz).naive_local();
    let today = now.with_timezone(tz).date_naive();
    let time = spoken_time(
        chrono::Timelike::hour(&at) as u8,
        chrono::Timelike::minute(&at) as u8,
    );
    let date: NaiveDate = at.date();
    let days_ahead = (date - today).num_days();
    match days_ahead {
        0 => format!("today at {time}"),
        1 => format!("tomorrow at {time}"),
        2..=6 => format!("on {} at {time}", date.weekday_name()),
        _ => format!("on {} at {time}", date.format("%B %-d")),
    }
}

/// What an alarm does next, for the prompt and the tools.
fn describe_status<Tz: TimeZone>(status: AlarmStatus, now_ms: i64, tz: &Tz) -> String {
    match status {
        AlarmStatus::Off => "switched off".to_string(),
        AlarmStatus::Scheduled { at_ms } => format!("rings {}", spoken_when(at_ms, now_ms, tz)),
        AlarmStatus::Ringing { .. } => "ringing now".to_string(),
        AlarmStatus::Snoozed { until_ms } => {
            format!("snoozed, rings again {}", spoken_when(until_ms, now_ms, tz))
        }
    }
}

/// The local weekday name of a date ("Friday").
trait WeekdayName {
    fn weekday_name(&self) -> &'static str;
}

impl WeekdayName for NaiveDate {
    fn weekday_name(&self) -> &'static str {
        match self.weekday() {
            chrono::Weekday::Mon => "Monday",
            chrono::Weekday::Tue => "Tuesday",
            chrono::Weekday::Wed => "Wednesday",
            chrono::Weekday::Thu => "Thursday",
            chrono::Weekday::Fri => "Friday",
            chrono::Weekday::Sat => "Saturday",
            chrono::Weekday::Sun => "Sunday",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::New_York;

    fn ny(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        New_York
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .unwrap()
            .timestamp_millis()
    }

    const MIN: i64 = 60_000;

    fn svc() -> TimerService {
        let s = TimerService::new();
        s.display_seen("dev-k", "Kitchen");
        s.display_seen("dev-b", "Bedroom");
        s
    }

    #[test]
    fn a_new_alarm_defaults_to_the_bedroom_display() {
        let s = svc();
        // No room known yet: it rings where it was set.
        let p = s.alarm_place(Some("dev-k"), None).unwrap();
        assert_eq!((p.device_id.as_str(), p.bedroom_default), ("dev-k", false));
        s.display_room_seen("dev-b", "Bedroom");
        s.display_room_seen("dev-k", "kitchen");
        let p = s.alarm_place(Some("dev-k"), None).unwrap();
        assert_eq!(p.device_id, "dev-b");
        assert_eq!(p.name, "Bedroom");
        assert!(p.bedroom_default);
        // Set in the bedroom: there, without the note.
        let p = s.alarm_place(Some("dev-b"), None).unwrap();
        assert!(!p.bedroom_default);
        // A named display wins.
        assert_eq!(
            s.alarm_place(Some("dev-b"), Some("the kitchen display"))
                .unwrap()
                .device_id,
            "dev-k"
        );
        assert!(matches!(
            s.alarm_place(Some("dev-b"), Some("garage")),
            Err(PlaceError::Unknown { .. })
        ));
        // Nobody identified and no bedroom: nowhere to ring.
        let lone = TimerService::new();
        assert_eq!(lone.alarm_place(None, None), Err(PlaceError::NoDisplay));
    }

    #[test]
    fn setting_the_same_alarm_again_reuses_it() {
        let s = svc();
        let now = ny(2026, 12, 8, 21, 0);
        let mut t = SharedAlarm::new(0, 6, 45, days::WEEKDAYS, 0);
        t.label = "work".into();
        let a = s.add_alarm(t.clone(), "dev-b", now).unwrap();
        assert_eq!((a.id, a.display.as_str()), (1, "Bedroom"));
        s.update_alarm(a.id, |x| x.enabled = false).unwrap();
        t.label.clear();
        let again = s.add_alarm(t, "dev-b", now + MIN).unwrap();
        assert_eq!(again.id, a.id);
        assert!(again.enabled);
        assert_eq!(again.label, "work", "an unnamed re-set keeps the name");
        assert_eq!(s.alarms_in(now, &New_York).len(), 1);
    }

    #[test]
    fn display_actions_snooze_and_stop_and_resends_are_harmless() {
        let s = svc();
        let a = s
            .add_alarm(
                SharedAlarm::new(0, 7, 0, days::DAILY, 0),
                "dev-b",
                ny(2026, 12, 8, 0, 0),
            )
            .unwrap();
        let at = ny(2026, 12, 8, 7, 0);
        let snooze = AlarmActionReport {
            id: a.id,
            action: AlarmAction::Snooze,
            at_ms: at + MIN,
            minutes: 0,
        };
        let stop = AlarmActionReport {
            id: a.id,
            action: AlarmAction::Stop,
            at_ms: at + 12 * MIN,
            minutes: 0,
        };
        assert_eq!(s.apply_alarm_reports_in(&[snooze], &New_York), 1);
        assert_eq!(s.apply_alarm_reports_in(&[snooze], &New_York), 0);
        assert_eq!(s.apply_alarm_reports_in(&[snooze, stop], &New_York), 1);
        let list = s.alarms_in(at + 13 * MIN, &New_York);
        assert_eq!(
            rule::status_at(&list[0], at + 13 * MIN, &New_York),
            AlarmStatus::Scheduled {
                at_ms: ny(2026, 12, 9, 7, 0)
            }
        );
    }

    #[test]
    fn voice_snooze_prefers_this_display_then_any_ringing() {
        let s = svc();
        let start = ny(2026, 12, 8, 0, 0);
        let b = s
            .add_alarm(SharedAlarm::new(0, 7, 0, days::DAILY, 0), "dev-b", start)
            .unwrap();
        let at = ny(2026, 12, 8, 7, 0);
        // From the kitchen: nothing rings there, so the bedroom alarm is meant.
        let got = s.voice_alarm_action_in(AlarmAction::Snooze, 5, Some("dev-k"), at, &New_York);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].snoozed_until_ms, at + 5 * MIN);
        // Snoozed: a snooze has nothing ringing to act on; a stop from the bedroom does.
        assert!(s
            .voice_alarm_targets_in(AlarmAction::Snooze, Some("dev-b"), at + MIN, &New_York)
            .is_empty());
        let got = s.voice_alarm_action_in(AlarmAction::Stop, 0, Some("dev-b"), at + MIN, &New_York);
        assert_eq!(got[0].id, b.id);
        assert_eq!(got[0].snoozed_until_ms, 0);
    }

    #[test]
    fn the_alarm_list_is_capped() {
        let s = svc();
        let now = ny(2026, 12, 8, 21, 0);
        let fill = |i: usize| SharedAlarm::new(0, (i / 60) as u8, (i % 60) as u8, 0, 0);
        for i in 0..MAX_ALARMS {
            s.add_alarm(fill(i), "dev-b", now).unwrap();
        }
        // Every alarm on: the next one is refused, by the edit frame too.
        let extra = SharedAlarm::new(0, 23, 59, 0, 0);
        assert!(s.add_alarm(extra.clone(), "dev-b", now).is_err());
        assert!(s.save_alarm(extra.clone(), "dev-b", now).is_err());
        assert_eq!(s.alarms_in(now, &New_York).len(), MAX_ALARMS);
        // Re-setting an existing alarm still works (it isn't a new one).
        assert!(s.add_alarm(fill(3), "dev-b", now).is_ok());
        // One switched off makes room.
        s.update_alarm(1, |a| a.enabled = false).unwrap();
        assert!(s.add_alarm(extra, "dev-b", now).is_ok());
        assert_eq!(s.alarms_in(now, &New_York).len(), MAX_ALARMS);
    }

    #[test]
    fn ringing_on_is_per_display() {
        let s = svc();
        let start = ny(2026, 12, 8, 0, 0);
        s.add_alarm(SharedAlarm::new(0, 7, 0, days::DAILY, 0), "dev-b", start)
            .unwrap();
        let at = ny(2026, 12, 8, 7, 0);
        assert!(s.alarm_ringing_on_in(Some("dev-b"), at, &New_York));
        assert!(!s.alarm_ringing_on_in(Some("dev-k"), at, &New_York));
        assert!(!s.alarm_ringing_on_in(None, at, &New_York));
        assert!(!s.alarm_ringing_on_in(Some("dev-b"), at - MIN, &New_York));
    }

    #[test]
    fn skip_and_pause_move_the_next_ring() {
        let s = svc();
        let now = ny(2026, 12, 8, 22, 0); // Tuesday evening
        let a = s
            .add_alarm(SharedAlarm::new(0, 6, 45, days::WEEKDAYS, 0), "dev-b", now)
            .unwrap();
        let once = s
            .add_alarm(SharedAlarm::new(0, 9, 0, 0, 0), "dev-b", now)
            .unwrap();
        let skipped = s.skip_next_alarms_in(&[a.id], now, &New_York);
        assert_eq!(skipped[0].1, ny(2026, 12, 9, 6, 45));
        // Pause everything until Monday: the weekday alarm waits, the one-off goes off.
        let monday = ny(2026, 12, 14, 0, 0);
        let paused = s.pause_alarms_in(&[], monday, now, &New_York);
        assert_eq!(paused.len(), 2);
        let list = s.alarms_in(now, &New_York);
        let get = |id| list.iter().find(|x| x.id == id).unwrap();
        assert_eq!(
            rule::status_at(get(a.id), now, &New_York),
            AlarmStatus::Scheduled {
                at_ms: ny(2026, 12, 14, 6, 45)
            }
        );
        assert!(!get(once.id).enabled);
    }

    #[test]
    fn prompt_block_and_json_list_every_alarm() {
        let s = svc();
        let now = ny(2026, 12, 8, 21, 0);
        assert!(s
            .alarm_prompt_block_in(Some("dev-b"), now, &New_York)
            .ends_with("No alarms are set."));
        let mut t = SharedAlarm::new(0, 6, 45, days::WEEKDAYS, 0);
        t.label = "work".into();
        s.add_alarm(t, "dev-b", now).unwrap();
        let block = s.alarm_prompt_block_in(Some("dev-k"), now, &New_York);
        assert!(
            block.contains(
                "- id 1: 6:45 AM alarm, weekdays called \"work\", on the Bedroom display: rings tomorrow at 6:45 AM"
            ),
            "{block}"
        );
        let v = s.alarms_json(now_ms() as i64);
        assert_eq!(v[0]["repeat"], "weekdays");
        assert_eq!(v[0]["display"], "Bedroom");
    }

    #[test]
    fn frame_marks_own_alarms_and_edits_restart_the_schedule() {
        let s = svc();
        let now = now_ms() as i64;
        let a = s
            .add_alarm(
                SharedAlarm::new(0, 6, 0, days::DAILY, 0),
                "dev-b",
                now - 1000,
            )
            .unwrap();
        let frame = s.alarms_frame_for("dev-b", now);
        let list = frame.shared_alarms().unwrap();
        assert!(list[0].own);
        assert!(!s.alarms_frame_for("dev-k", now).shared_alarms().unwrap()[0].own);
        let mut edited = list[0].clone();
        edited.hour = 7;
        edited.briefing = true;
        let saved = s.save_alarm(edited, "dev-k", now).unwrap();
        assert_eq!(saved.after_ms, now);
        assert!(saved.briefing);
        assert_eq!(saved.device_id, "dev-b", "an edit keeps the display");
        // A new alarm from the edit screen rings on the display that made it.
        let fresh = s
            .save_alarm(SharedAlarm::new(0, 8, 0, 0, 0), "dev-k", now)
            .unwrap();
        assert_eq!(fresh.device_id, "dev-k");
        assert!(s
            .save_alarm(SharedAlarm::new(0, 25, 0, 0, 0), "dev-k", now)
            .is_err());
        assert_eq!(s.delete_alarms(&[a.id, 999]).len(), 1);
    }

    #[test]
    fn alarms_survive_a_core_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "anamanti-alarms-{}-{nanos}.json",
            std::process::id()
        ));
        let s = TimerService::new();
        s.open(&path).unwrap();
        s.display_seen("dev-b", "Bedroom");
        s.display_room_seen("dev-b", "bedroom");
        let now = now_ms() as i64;
        let a = s
            .add_alarm(SharedAlarm::new(0, 6, 45, days::WEEKDAYS, 0), "dev-b", now)
            .unwrap();
        s.apply_alarm_reports(&[]);
        let again = TimerService::new();
        again.open(&path).unwrap();
        let list = again.alarms(now);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, a.id);
        assert_eq!(list[0].days, days::WEEKDAYS);
        assert_eq!(again.displays_in_room("bedroom")[0].0, "dev-b");
        // Ids keep counting up after a reload.
        let b = again
            .add_alarm(SharedAlarm::new(0, 9, 0, 0, 0), "dev-b", now)
            .unwrap();
        assert!(b.id > a.id);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn spoken_times_and_days() {
        assert_eq!(spoken_time(0, 5), "12:05 AM");
        assert_eq!(spoken_time(7, 0), "7 AM");
        assert_eq!(spoken_time(13, 30), "1:30 PM");
        let now = ny(2026, 12, 8, 21, 0);
        assert_eq!(
            spoken_when(ny(2026, 12, 9, 6, 45), now, &New_York),
            "tomorrow at 6:45 AM"
        );
        assert_eq!(
            spoken_when(ny(2026, 12, 11, 7, 0), now, &New_York),
            "on Friday at 7 AM"
        );
    }
}
