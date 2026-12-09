//! Alarm clock rules shared by the Core and the display (issue #212,
//! `plans/TimersPlan.md` § Alarms).
//!
//! An alarm is a timer with a wall-clock time and a repeat rule instead of a duration.
//! The Core owns the list and pushes it to every display (`anamanti-alarms` on the
//! timers channel); the display that rings an alarm works out its next occurrence
//! itself, from the rule below, so it rings with the Core offline overnight. Both
//! sides use these functions, so they always agree on when an alarm rings, whether it
//! is ringing or snoozed, and what a snooze or stop does.
//!
//! Every function is generic over a [`chrono::TimeZone`]: the Core and the display
//! pass `chrono::Local` (each side's own time zone), tests pass a real IANA zone.
//!
//! **Daylight saving.** An alarm rings at its local wall-clock time. A local time
//! that doesn't exist (the hour skipped when clocks spring forward) rings at the next
//! valid instant — the moment the clocks jump. A local time that happens twice (the
//! hour repeated when clocks fall back) rings once, the first time.
//!
//! **State.** Besides the rule, an alarm carries `after_ms` (its next occurrence is
//! the first one strictly after this instant — moved on by a stop, a skip, a pause)
//! and `snoozed_until_ms`. [`status_at`] reads the state at a moment; [`settle`]
//! moves past occurrences that were never answered (an alarm rings for at most
//! [`RING_LIMIT_MS`]); [`apply_action`] is the snooze/stop state machine. An action
//! carries the time it was taken, and applying the same action twice changes nothing,
//! so a display can resend actions taken while the Core was unreachable.

use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};

/// How long an unanswered alarm rings before it gives up (the occurrence is then
/// over: a one-off alarm turns off, a repeating one waits for its next day).
pub const RING_LIMIT_MS: i64 = 30 * 60 * 1000;

/// Snooze length when an alarm doesn't set one.
pub const DEFAULT_SNOOZE_MINS: u32 = 10;

/// The longest snooze allowed.
pub const MAX_SNOOZE_MINS: u32 = 60;

/// The built-in alarm sounds a display can play. `"music"` asks the Core to start the
/// household music and falls back to [`DEFAULT_SOUND`] if it hasn't started in time.
pub const SOUNDS: [&str; 4] = ["bell", "chime", "beeps", "music"];

/// The sound used when an alarm names none (or an unknown one).
pub const DEFAULT_SOUND: &str = "bell";

/// Repeat days as a bitmask: bit 0 is Monday … bit 6 is Sunday. `0` = a one-off alarm.
pub mod days {
    /// Monday to Friday.
    pub const WEEKDAYS: u8 = 0b001_1111;
    /// Saturday and Sunday.
    pub const WEEKENDS: u8 = 0b110_0000;
    /// Every day.
    pub const DAILY: u8 = 0b111_1111;

    /// The bit for `day`.
    pub fn bit(day: chrono::Weekday) -> u8 {
        1 << day.num_days_from_monday()
    }

    /// A short spoken description: "every day", "weekdays", "weekends", "Mondays and
    /// Thursdays", or "once" for a one-off.
    pub fn describe(mask: u8) -> String {
        const NAMES: [&str; 7] = [
            "Mondays",
            "Tuesdays",
            "Wednesdays",
            "Thursdays",
            "Fridays",
            "Saturdays",
            "Sundays",
        ];
        match mask & DAILY {
            0 => "once".to_string(),
            DAILY => "every day".to_string(),
            WEEKDAYS => "weekdays".to_string(),
            WEEKENDS => "weekends".to_string(),
            m => {
                let names: Vec<&str> = (0..7)
                    .filter(|i| m & (1 << i) != 0)
                    .map(|i| NAMES[i])
                    .collect();
                match names.as_slice() {
                    [one] => (*one).to_string(),
                    [init @ .., last] => format!("{} and {last}", init.join(", ")),
                    [] => "once".to_string(),
                }
            }
        }
    }

    /// Parse a repeat rule as the tools and the edit frame spell it: `"once"`,
    /// `"daily"`/`"every day"`, `"weekdays"`, `"weekends"`, or a list of day names
    /// (`"mon,thu"`, `"Monday and Thursday"`). `None` when it can't be read.
    pub fn parse(text: &str) -> Option<u8> {
        let t = text.trim().to_lowercase();
        match t.as_str() {
            "" | "once" | "one-off" | "oneoff" | "none" | "never" => return Some(0),
            "daily" | "every day" | "everyday" | "all" => return Some(DAILY),
            "weekdays" | "weekday" | "work days" | "workdays" => return Some(WEEKDAYS),
            "weekends" | "weekend" => return Some(WEEKENDS),
            _ => {}
        }
        let mut mask = 0u8;
        for word in t
            .split(|c: char| !c.is_alphabetic())
            .filter(|w| !w.is_empty() && *w != "and")
        {
            let day = match word.trim_end_matches('s') {
                "mon" | "monday" => 0,
                "tue" | "tues" | "tuesday" => 1,
                "wed" | "wednesday" => 2,
                "thu" | "thur" | "thurs" | "thursday" => 3,
                "fri" | "friday" => 4,
                "sat" | "saturday" => 5,
                "sun" | "sunday" => 6,
                _ => return None,
            };
            mask |= 1 << day;
        }
        (mask != 0).then_some(mask)
    }
}

/// One alarm as pushed in an `anamanti-alarms` frame and saved by both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedAlarm {
    /// Core-assigned id, stable for the alarm's life (and across restarts).
    pub id: u32,
    /// Spoken name ("work"), empty when unnamed.
    #[serde(default)]
    pub label: String,
    /// Local wall-clock hour (0–23).
    pub hour: u8,
    /// Local wall-clock minute (0–59).
    pub minute: u8,
    /// Repeat days ([`days`] bitmask); `0` = once.
    #[serde(default)]
    pub days: u8,
    /// For a one-off alarm on a particular day: that local date (`YYYY-MM-DD`). Empty
    /// = the next time `hour:minute` comes round after `after_ms`.
    #[serde(default)]
    pub date: String,
    /// Off alarms are kept (and can be switched back on) but never ring.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// One of [`SOUNDS`]; empty or unknown = [`DEFAULT_SOUND`].
    #[serde(default)]
    pub sound: String,
    /// Ramp the sound up from quiet over the first ~45 s.
    #[serde(default = "yes")]
    pub gentle: bool,
    /// Fade the screen up (a sunrise) in the minutes before the alarm.
    #[serde(default)]
    pub sunrise: bool,
    /// Speak a short morning briefing (weather, calendar, timers and alarms) after it
    /// is stopped.
    #[serde(default)]
    pub briefing: bool,
    /// Snooze length in minutes (1..=[`MAX_SNOOZE_MINS`]).
    #[serde(default = "default_snooze")]
    pub snooze_mins: u32,
    /// The next occurrence is the first one strictly after this instant (Unix ms).
    #[serde(default)]
    pub after_ms: i64,
    /// While snoozed: when it rings again (Unix ms). `0` = not snoozed.
    #[serde(default)]
    pub snoozed_until_ms: i64,
    /// The `device_id` of the display that rings it.
    #[serde(default)]
    pub device_id: String,
    /// That display's friendly name ("Bedroom"), may be empty.
    #[serde(default)]
    pub display: String,
    /// True when the receiving display is the one that rings it.
    #[serde(default)]
    pub own: bool,
}

fn yes() -> bool {
    true
}

fn default_snooze() -> u32 {
    DEFAULT_SNOOZE_MINS
}

impl SharedAlarm {
    /// A new enabled alarm at `hour:minute` with the defaults (bell, gentle, 10 min
    /// snooze), counting from `after_ms`.
    pub fn new(id: u32, hour: u8, minute: u8, days: u8, after_ms: i64) -> Self {
        Self {
            id,
            label: String::new(),
            hour,
            minute,
            days,
            date: String::new(),
            enabled: true,
            sound: String::new(),
            gentle: true,
            sunrise: false,
            briefing: false,
            snooze_mins: DEFAULT_SNOOZE_MINS,
            after_ms,
            snoozed_until_ms: 0,
            device_id: String::new(),
            display: String::new(),
            own: false,
        }
    }

    /// Whether it repeats (has any repeat day).
    pub fn repeats(&self) -> bool {
        self.days & days::DAILY != 0
    }

    /// The sound to play: its own when known, else [`DEFAULT_SOUND`].
    pub fn sound(&self) -> &str {
        let s = self.sound.trim();
        if SOUNDS.contains(&s) {
            s
        } else {
            DEFAULT_SOUND
        }
    }

    /// The snooze length in minutes, clamped to 1..=[`MAX_SNOOZE_MINS`].
    pub fn snooze_mins(&self) -> u32 {
        self.snooze_mins.clamp(1, MAX_SNOOZE_MINS)
    }

    /// The one-off date, when it names a valid one.
    pub fn one_off_date(&self) -> Option<NaiveDate> {
        if self.repeats() {
            return None;
        }
        NaiveDate::parse_from_str(self.date.trim(), "%Y-%m-%d").ok()
    }

    /// The rule fields are in range (hour < 24, minute < 60, a readable date if any).
    pub fn is_valid(&self) -> bool {
        self.hour < 24
            && self.minute < 60
            && (self.date.trim().is_empty() || self.repeats() || self.one_off_date().is_some())
    }

    /// Clamp/normalize edited fields (a trimmed label, a known sound, a snooze in
    /// range, the date dropped from a repeating alarm).
    pub fn normalize(&mut self) {
        self.label = self.label.trim().to_string();
        self.days &= days::DAILY;
        if self.repeats() {
            self.date.clear();
        }
        self.sound = self.sound().to_string();
        self.snooze_mins = self.snooze_mins();
    }
}

/// Where an alarm stands at a moment (see [`status_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlarmStatus {
    /// Switched off, or a one-off alarm that has already rung.
    Off,
    /// Rings at `at_ms`.
    Scheduled { at_ms: i64 },
    /// Ringing since `since_ms` (the occurrence time, or the end of a snooze).
    Ringing { since_ms: i64 },
    /// Snoozed; rings again at `until_ms`.
    Snoozed { until_ms: i64 },
}

impl AlarmStatus {
    /// A short wire/UI name: `off` / `scheduled` / `ringing` / `snoozed`.
    pub fn name(&self) -> &'static str {
        match self {
            AlarmStatus::Off => "off",
            AlarmStatus::Scheduled { .. } => "scheduled",
            AlarmStatus::Ringing { .. } => "ringing",
            AlarmStatus::Snoozed { .. } => "snoozed",
        }
    }

    /// When it next makes a sound: the scheduled time or the end of the snooze.
    pub fn next_ring_ms(&self) -> Option<i64> {
        match self {
            AlarmStatus::Scheduled { at_ms } => Some(*at_ms),
            AlarmStatus::Snoozed { until_ms } => Some(*until_ms),
            AlarmStatus::Ringing { since_ms } => Some(*since_ms),
            AlarmStatus::Off => None,
        }
    }
}

/// The instant `date` at `time` happens in `tz`, following the daylight-saving rule
/// in the module docs: a skipped local time resolves to the next valid instant (the
/// moment the clocks jump), a repeated one to its first occurrence.
pub fn resolve_local<Tz: TimeZone>(tz: &Tz, date: NaiveDate, time: NaiveTime) -> Option<i64> {
    let naive = date.and_time(time);
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(t) => return Some(t.timestamp_millis()),
        LocalResult::Ambiguous(a, b) => {
            return Some(a.timestamp_millis().min(b.timestamp_millis()))
        }
        LocalResult::None => {}
    }
    // In a gap: walk forward a minute at a time to the first local time that exists.
    // (Gaps are whole minutes, at most a couple of hours.)
    for m in 1..=(26 * 60) {
        let later = naive + Duration::minutes(m);
        match tz.from_local_datetime(&later) {
            LocalResult::Single(t) => return Some(t.timestamp_millis()),
            LocalResult::Ambiguous(a, b) => {
                return Some(a.timestamp_millis().min(b.timestamp_millis()))
            }
            LocalResult::None => {}
        }
    }
    None
}

/// The local date of the instant `ms` in `tz`.
fn local_date<Tz: TimeZone>(tz: &Tz, ms: i64) -> Option<NaiveDate> {
    let utc = DateTime::from_timestamp_millis(ms)?;
    Some(utc.with_timezone(tz).date_naive())
}

/// The alarm's first occurrence strictly after `after_ms`, in `tz` (Unix ms), or `None`
/// for a one-off whose date has passed (or a rule out of range). Ignores `enabled` and
/// any snooze — see [`status_at`] for the whole picture.
pub fn next_occurrence<Tz: TimeZone>(alarm: &SharedAlarm, after_ms: i64, tz: &Tz) -> Option<i64> {
    let time = NaiveTime::from_hms_opt(u32::from(alarm.hour), u32::from(alarm.minute), 0)?;
    if let Some(date) = alarm.one_off_date() {
        return resolve_local(tz, date, time).filter(|t| *t > after_ms);
    }
    // Start the day before, in case a skipped hour moved an occurrence past midnight.
    let start = local_date(tz, after_ms)?.pred_opt()?;
    let mask = alarm.days & days::DAILY;
    for offset in 0..=9 {
        let date = start + Duration::days(offset);
        if mask != 0 && mask & days::bit(date.weekday()) == 0 {
            continue;
        }
        if let Some(t) = resolve_local(tz, date, time).filter(|t| *t > after_ms) {
            return Some(t);
        }
    }
    None
}

/// Move `alarm` past any occurrence (or snooze) that finished ringing unanswered
/// before `now_ms`: a one-off alarm turns off, a repeating one counts from the end of
/// the missed ring. Returns whether anything changed. [`status_at`] calls it on a
/// copy; the owner calls it to save the result.
pub fn settle<Tz: TimeZone>(alarm: &mut SharedAlarm, now_ms: i64, tz: &Tz) -> bool {
    if !alarm.enabled {
        return false;
    }
    let ring_start = if alarm.snoozed_until_ms > 0 {
        Some(alarm.snoozed_until_ms)
    } else {
        next_occurrence(alarm, alarm.after_ms, tz)
    };
    let Some(ring_start) = ring_start else {
        // A one-off whose day has gone: it is over.
        if !alarm.repeats() {
            alarm.enabled = false;
            alarm.snoozed_until_ms = 0;
            return true;
        }
        return false;
    };
    if now_ms < ring_start + RING_LIMIT_MS {
        return false;
    }
    alarm.snoozed_until_ms = 0;
    if alarm.repeats() {
        alarm.after_ms = alarm.after_ms.max(now_ms - RING_LIMIT_MS);
    } else {
        alarm.enabled = false;
        alarm.after_ms = alarm.after_ms.max(ring_start);
    }
    true
}

/// Where `alarm` stands at `now_ms` in `tz`.
pub fn status_at<Tz: TimeZone>(alarm: &SharedAlarm, now_ms: i64, tz: &Tz) -> AlarmStatus {
    let mut a = alarm.clone();
    settle(&mut a, now_ms, tz);
    if !a.enabled {
        return AlarmStatus::Off;
    }
    if a.snoozed_until_ms > 0 {
        return if now_ms < a.snoozed_until_ms {
            AlarmStatus::Snoozed {
                until_ms: a.snoozed_until_ms,
            }
        } else {
            AlarmStatus::Ringing {
                since_ms: a.snoozed_until_ms,
            }
        };
    }
    match next_occurrence(&a, a.after_ms, tz) {
        None => AlarmStatus::Off,
        Some(at) if now_ms < at => AlarmStatus::Scheduled { at_ms: at },
        Some(at) => AlarmStatus::Ringing { since_ms: at },
    }
}

/// What a person did to a ringing alarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlarmAction {
    /// Ring again in a few minutes.
    Snooze,
    /// Turn it off. A repeating alarm keeps its next occurrence.
    Stop,
}

/// One action as a display reports it (`anamanti-alarm-actions`): which alarm, what,
/// when (the display's wall clock, Unix ms) and, for a snooze, how many minutes (`0` =
/// the alarm's own snooze length).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlarmActionReport {
    pub id: u32,
    pub action: AlarmAction,
    pub at_ms: i64,
    #[serde(default)]
    pub minutes: u32,
}

/// The snooze/stop state machine: apply `action`, taken at `at_ms`, to `alarm`.
/// Only a ringing (or snoozed) alarm reacts; anything else is left alone. Returns
/// whether the action changed the alarm — `false` also means it has already been
/// applied, which is how a display knows a resent action has landed.
///
/// - **Snooze** (ringing or snoozed): rings again `minutes` after `at_ms` (`0` = the
///   alarm's own snooze length). A snoozed alarm's ring only ever moves later, so
///   snoozes replayed out of order end on the latest one.
/// - **Stop** (ringing or snoozed): the occurrence is over. A repeating alarm keeps
///   its next occurrence; a one-off alarm turns off.
pub fn apply_action<Tz: TimeZone>(
    alarm: &mut SharedAlarm,
    action: AlarmAction,
    at_ms: i64,
    minutes: u32,
    tz: &Tz,
) -> bool {
    settle(alarm, at_ms, tz);
    let settled = alarm.clone();
    match (status_at(alarm, at_ms, tz), action) {
        (
            status @ (AlarmStatus::Ringing { .. } | AlarmStatus::Snoozed { .. }),
            AlarmAction::Snooze,
        ) => {
            let mins = if minutes == 0 {
                alarm.snooze_mins()
            } else {
                minutes.clamp(1, MAX_SNOOZE_MINS)
            };
            let until = at_ms + i64::from(mins) * 60_000;
            // Snoozing a snoozed alarm only ever pushes the ring later: an older snooze
            // replayed after a newer one (a display's queued slap reaching the Core
            // after a voice snooze) must not pull it back.
            alarm.snoozed_until_ms = match status {
                AlarmStatus::Snoozed { until_ms } => until.max(until_ms),
                _ => until,
            };
        }
        (AlarmStatus::Ringing { .. } | AlarmStatus::Snoozed { .. }, AlarmAction::Stop) => {
            alarm.snoozed_until_ms = 0;
            alarm.after_ms = alarm.after_ms.max(at_ms);
            if !alarm.repeats() {
                alarm.enabled = false;
            }
        }
        _ => {}
    }
    // Only the action's own effect counts as a change (not the settling).
    *alarm != settled
}

/// Skip the next occurrence (from `now_ms`): a snoozed or ringing alarm is stopped,
/// otherwise the alarm counts from its next occurrence. Returns the skipped
/// occurrence, or `None` when there was nothing to skip (off).
pub fn skip_next<Tz: TimeZone>(alarm: &mut SharedAlarm, now_ms: i64, tz: &Tz) -> Option<i64> {
    settle(alarm, now_ms, tz);
    match status_at(alarm, now_ms, tz) {
        AlarmStatus::Off => None,
        AlarmStatus::Ringing { since_ms } => {
            apply_action(alarm, AlarmAction::Stop, now_ms, 0, tz);
            Some(since_ms)
        }
        AlarmStatus::Snoozed { until_ms } => {
            apply_action(alarm, AlarmAction::Stop, now_ms, 0, tz);
            Some(until_ms)
        }
        AlarmStatus::Scheduled { at_ms } => {
            alarm.after_ms = at_ms;
            if !alarm.repeats() {
                alarm.enabled = false;
            }
            Some(at_ms)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use chrono_tz::America::New_York;

    /// Unix ms of a New York local time (must be unambiguous).
    fn ny(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        New_York
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .unwrap()
            .timestamp_millis()
    }

    /// Unix ms of a UTC time.
    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .unwrap()
            .timestamp_millis()
    }

    const MIN: i64 = 60_000;

    #[test]
    fn days_parse_and_describe() {
        assert_eq!(days::parse("weekdays"), Some(days::WEEKDAYS));
        assert_eq!(days::parse("once"), Some(0));
        assert_eq!(days::parse("Monday and Thursday"), Some(0b000_1001));
        assert_eq!(days::parse("sat,sun"), Some(days::WEEKENDS));
        assert_eq!(days::parse("someday"), None);
        assert_eq!(days::describe(days::DAILY), "every day");
        assert_eq!(days::describe(0b000_1001), "Mondays and Thursdays");
        assert_eq!(days::describe(0), "once");
    }

    #[test]
    fn next_occurrence_same_day_then_tomorrow_and_weekdays_only() {
        // Tuesday 2026-12-08, 06:00 New York.
        let a = SharedAlarm::new(1, 6, 45, days::WEEKDAYS, 0);
        let now = ny(2026, 12, 8, 6, 0);
        assert_eq!(
            next_occurrence(&a, now, &New_York),
            Some(ny(2026, 12, 8, 6, 45))
        );
        // Strictly after: exactly at the time moves to the next weekday.
        let at = ny(2026, 12, 8, 6, 45);
        assert_eq!(
            next_occurrence(&a, at, &New_York),
            Some(ny(2026, 12, 9, 6, 45))
        );
        // Friday evening → Monday.
        let fri = ny(2026, 12, 11, 20, 0);
        assert_eq!(
            next_occurrence(&a, fri, &New_York),
            Some(ny(2026, 12, 14, 6, 45))
        );
        // A one-off with no date: the next 6:45.
        let once = SharedAlarm::new(2, 6, 45, 0, 0);
        assert_eq!(
            next_occurrence(&once, fri, &New_York),
            Some(ny(2026, 12, 12, 6, 45))
        );
        // A one-off on a given date, then never again.
        let mut dated = SharedAlarm::new(3, 7, 0, 0, 0);
        dated.date = "2026-12-24".into();
        assert_eq!(
            next_occurrence(&dated, fri, &New_York),
            Some(ny(2026, 12, 24, 7, 0))
        );
        assert_eq!(
            next_occurrence(&dated, ny(2026, 12, 24, 7, 0), &New_York),
            None
        );
    }

    #[test]
    fn spring_forward_rings_at_the_next_valid_instant() {
        // 2026-03-08: New York clocks jump from 02:00 EST to 03:00 EDT.
        let a = SharedAlarm::new(1, 2, 30, days::DAILY, 0);
        // Saturday 02:30 EST is a normal one.
        assert_eq!(
            next_occurrence(&a, ny(2026, 3, 6, 12, 0), &New_York),
            Some(utc(2026, 3, 7, 7, 30))
        );
        // Sunday 02:30 doesn't exist: ring at 03:00 EDT = 07:00 UTC.
        let sun = next_occurrence(&a, ny(2026, 3, 7, 12, 0), &New_York).unwrap();
        assert_eq!(sun, utc(2026, 3, 8, 7, 0));
        // And the display rings it then: scheduled before, ringing at the jump.
        let mut live = a.clone();
        live.after_ms = ny(2026, 3, 7, 12, 0);
        assert_eq!(
            status_at(&live, sun - 1, &New_York),
            AlarmStatus::Scheduled { at_ms: sun }
        );
        assert_eq!(
            status_at(&live, sun, &New_York),
            AlarmStatus::Ringing { since_ms: sun }
        );
        // Monday is back to a normal 02:30 EDT.
        assert_eq!(
            next_occurrence(&a, sun, &New_York),
            Some(utc(2026, 3, 9, 6, 30))
        );
        // A 07:00 alarm keeps local 07:00 across the change (UTC moves an hour).
        let b = SharedAlarm::new(2, 7, 0, days::DAILY, 0);
        assert_eq!(
            next_occurrence(&b, ny(2026, 3, 7, 8, 0), &New_York),
            Some(utc(2026, 3, 8, 11, 0))
        );
        assert_eq!(
            next_occurrence(&b, ny(2026, 3, 6, 8, 0), &New_York),
            Some(utc(2026, 3, 7, 12, 0))
        );
    }

    #[test]
    fn fall_back_rings_once_at_the_first_occurrence() {
        // 2026-11-01: New York clocks fall from 02:00 EDT back to 01:00 EST, so 01:30
        // happens twice (05:30 UTC and 06:30 UTC).
        let sat = ny(2026, 10, 31, 12, 0);
        let a = SharedAlarm::new(1, 1, 30, days::DAILY, sat);
        let first = next_occurrence(&a, sat, &New_York).unwrap();
        assert_eq!(first, utc(2026, 11, 1, 5, 30));
        // Stopped at the first 01:30: the repeat an hour later doesn't ring again.
        let mut rung = a.clone();
        assert!(apply_action(
            &mut rung,
            AlarmAction::Stop,
            first + MIN,
            0,
            &New_York
        ));
        assert_eq!(
            status_at(&rung, utc(2026, 11, 1, 6, 30), &New_York),
            AlarmStatus::Scheduled {
                at_ms: utc(2026, 11, 2, 6, 30)
            }
        );
        // Nor after it rang out unanswered.
        assert_eq!(
            status_at(&a, utc(2026, 11, 1, 5, 50), &New_York),
            AlarmStatus::Ringing {
                since_ms: utc(2026, 11, 1, 5, 30)
            },
            "still within the ring limit"
        );
        assert_eq!(
            status_at(&a, utc(2026, 11, 1, 6, 30), &New_York),
            AlarmStatus::Scheduled {
                at_ms: utc(2026, 11, 2, 6, 30)
            }
        );
    }

    #[test]
    fn status_rings_then_gives_up_after_the_limit() {
        let a = SharedAlarm::new(1, 7, 0, days::DAILY, ny(2026, 12, 8, 0, 0));
        let at = ny(2026, 12, 8, 7, 0);
        assert_eq!(
            status_at(&a, at - 1, &New_York),
            AlarmStatus::Scheduled { at_ms: at }
        );
        assert_eq!(
            status_at(&a, at, &New_York),
            AlarmStatus::Ringing { since_ms: at }
        );
        assert_eq!(
            status_at(&a, at + RING_LIMIT_MS, &New_York),
            AlarmStatus::Scheduled {
                at_ms: ny(2026, 12, 9, 7, 0)
            }
        );
        // A one-off that rang out is over.
        let once = SharedAlarm::new(2, 7, 0, 0, ny(2026, 12, 8, 0, 0));
        assert_eq!(
            status_at(&once, at + RING_LIMIT_MS, &New_York),
            AlarmStatus::Off
        );
        let mut off = a.clone();
        off.enabled = false;
        assert_eq!(status_at(&off, at, &New_York), AlarmStatus::Off);
    }

    #[test]
    fn snooze_state_machine_repeats_and_stop_keeps_tomorrow() {
        let mut a = SharedAlarm::new(1, 7, 0, days::WEEKDAYS, ny(2026, 12, 8, 0, 0));
        a.snooze_mins = 9;
        let at = ny(2026, 12, 8, 7, 0);
        // Not ringing yet: nothing to snooze or stop.
        assert!(!apply_action(
            &mut a,
            AlarmAction::Snooze,
            at - MIN,
            0,
            &New_York
        ));
        assert!(!apply_action(
            &mut a,
            AlarmAction::Stop,
            at - MIN,
            0,
            &New_York
        ));
        // Ringing → snooze 9 min.
        assert!(apply_action(
            &mut a,
            AlarmAction::Snooze,
            at + MIN,
            0,
            &New_York
        ));
        assert_eq!(a.snoozed_until_ms, at + 10 * MIN);
        assert_eq!(
            status_at(&a, at + 5 * MIN, &New_York),
            AlarmStatus::Snoozed {
                until_ms: at + 10 * MIN
            }
        );
        // Rings again when the snooze ends…
        assert_eq!(
            status_at(&a, at + 10 * MIN, &New_York),
            AlarmStatus::Ringing {
                since_ms: at + 10 * MIN
            }
        );
        // …and snoozes again (a different length this time).
        assert!(apply_action(
            &mut a,
            AlarmAction::Snooze,
            at + 11 * MIN,
            5,
            &New_York
        ));
        assert_eq!(a.snoozed_until_ms, at + 16 * MIN);
        // The same action resent changes nothing (how a display knows it landed).
        assert!(!apply_action(
            &mut a,
            AlarmAction::Snooze,
            at + 11 * MIN,
            5,
            &New_York
        ));
        // Stop while ringing again: tomorrow's alarm stays.
        assert!(apply_action(
            &mut a,
            AlarmAction::Stop,
            at + 17 * MIN,
            0,
            &New_York
        ));
        assert_eq!(a.snoozed_until_ms, 0);
        assert!(a.enabled);
        assert_eq!(
            status_at(&a, at + 18 * MIN, &New_York),
            AlarmStatus::Scheduled {
                at_ms: ny(2026, 12, 9, 7, 0)
            }
        );
        assert!(!apply_action(
            &mut a,
            AlarmAction::Stop,
            at + 17 * MIN,
            0,
            &New_York
        ));
        // An old snooze replayed after the stop is ignored too.
        assert!(!apply_action(
            &mut a,
            AlarmAction::Snooze,
            at + 11 * MIN,
            5,
            &New_York
        ));
        // Stopping a snoozed one-off turns it off.
        let mut once = SharedAlarm::new(2, 7, 0, 0, ny(2026, 12, 8, 0, 0));
        assert!(apply_action(
            &mut once,
            AlarmAction::Snooze,
            at,
            0,
            &New_York
        ));
        assert!(apply_action(
            &mut once,
            AlarmAction::Stop,
            at + MIN,
            0,
            &New_York
        ));
        assert!(!once.enabled);
        assert_eq!(status_at(&once, at + 30 * MIN, &New_York), AlarmStatus::Off);
    }

    #[test]
    fn an_older_snooze_replayed_late_never_pulls_the_ring_back() {
        let mut a = SharedAlarm::new(1, 7, 0, days::DAILY, ny(2026, 12, 8, 0, 0));
        let at = ny(2026, 12, 8, 7, 0);
        // The newer snooze (say, by voice at 7:05 for 10 min) lands first…
        assert!(apply_action(
            &mut a,
            AlarmAction::Snooze,
            at + 5 * MIN,
            10,
            &New_York
        ));
        assert_eq!(a.snoozed_until_ms, at + 15 * MIN);
        // …then a display's queued slap from 7:01 arrives: it changes nothing.
        assert!(!apply_action(
            &mut a,
            AlarmAction::Snooze,
            at + MIN,
            0,
            &New_York
        ));
        assert_eq!(a.snoozed_until_ms, at + 15 * MIN);
        // In order, two snoozes queued on a display drain against the Core's copy: the
        // Core applied both, and replaying either one again is a no-op.
        let mut core = SharedAlarm::new(1, 7, 0, days::DAILY, ny(2026, 12, 8, 0, 0));
        let s1 = (at + MIN, 0);
        let s2 = (at + 12 * MIN, 5);
        for (t, m) in [s1, s2] {
            assert!(apply_action(
                &mut core,
                AlarmAction::Snooze,
                t,
                m,
                &New_York
            ));
        }
        assert_eq!(core.snoozed_until_ms, at + 17 * MIN);
        for (t, m) in [s1, s2] {
            assert!(!apply_action(
                &mut core,
                AlarmAction::Snooze,
                t,
                m,
                &New_York
            ));
        }
    }

    #[test]
    fn an_unanswered_snooze_gives_up_too() {
        let mut a = SharedAlarm::new(1, 7, 0, days::DAILY, ny(2026, 12, 8, 0, 0));
        let at = ny(2026, 12, 8, 7, 0);
        apply_action(&mut a, AlarmAction::Snooze, at, 0, &New_York);
        let end = at + 10 * MIN + RING_LIMIT_MS;
        assert_eq!(
            status_at(&a, end, &New_York),
            AlarmStatus::Scheduled {
                at_ms: ny(2026, 12, 9, 7, 0)
            }
        );
        assert!(settle(&mut a, end, &New_York));
        assert_eq!(a.snoozed_until_ms, 0);
    }

    #[test]
    fn skip_next_moves_past_one_occurrence() {
        let mut a = SharedAlarm::new(1, 7, 0, days::DAILY, ny(2026, 12, 8, 0, 0));
        let now = ny(2026, 12, 8, 22, 0);
        assert_eq!(
            skip_next(&mut a, now, &New_York),
            Some(ny(2026, 12, 9, 7, 0))
        );
        assert_eq!(
            status_at(&a, now, &New_York),
            AlarmStatus::Scheduled {
                at_ms: ny(2026, 12, 10, 7, 0)
            }
        );
        let mut once = SharedAlarm::new(2, 7, 0, 0, ny(2026, 12, 8, 21, 0));
        assert!(skip_next(&mut once, now, &New_York).is_some());
        assert_eq!(status_at(&once, now, &New_York), AlarmStatus::Off);
        assert_eq!(skip_next(&mut once, now, &New_York), None);
    }

    #[test]
    fn wire_defaults_and_normalize() {
        let a: SharedAlarm =
            serde_json::from_str(r#"{"id":4,"hour":6,"minute":30,"sound":"kazoo"}"#).unwrap();
        assert!(a.enabled && a.gentle && !a.sunrise);
        assert_eq!(a.snooze_mins, DEFAULT_SNOOZE_MINS);
        assert_eq!(a.sound(), DEFAULT_SOUND);
        let mut b = SharedAlarm::new(1, 6, 30, days::DAILY, 0);
        b.date = "2026-01-01".into();
        b.snooze_mins = 500;
        b.normalize();
        assert!(b.date.is_empty());
        assert_eq!(b.snooze_mins, MAX_SNOOZE_MINS);
        assert!(!SharedAlarm::new(1, 24, 0, 0, 0).is_valid());
        let report = AlarmActionReport {
            id: 1,
            action: AlarmAction::Snooze,
            at_ms: 5,
            minutes: 0,
        };
        assert_eq!(
            serde_json::to_value(report).unwrap()["action"],
            serde_json::json!("snooze")
        );
    }
}
