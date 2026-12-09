//! The morning briefing an alarm can speak after it is stopped (issue #212).
//!
//! **Templated, no LLM:** a greeting with the time and date, the current weather (the
//! same one-line summary as the System-1 weather fast path), the first few calendar
//! items of the day, and today's timers and alarms. Each source is optional and
//! bounded by [`SOURCE_BUDGET`]; one that is off, slow or failing is simply left out.
//! English only, like the ambient weather push (`plans/BilingualPlan.md`).

use std::time::Duration;

use chrono::{DateTime, Local, TimeZone, Timelike};

use super::alarm::{spoken_time, spoken_when};
use super::TimerService;
use crate::calendar::{CalEvent, TimeWindow};
use crate::settings::SharedSettings;
use crate::weather::{ForecastWhen, WeatherReport};
use crate::wyoming::protocol::alarm::{self as rule, AlarmStatus};

/// How long the briefing waits on each outside source (weather, calendar).
pub const SOURCE_BUDGET: Duration = Duration::from_millis(3000);

/// How many calendar items it reads out.
pub const MAX_EVENTS: usize = 3;

/// Gather the sources and compose the briefing for the display `device_id`.
pub async fn build(settings: &SharedSettings, device_id: &str) -> String {
    let now = Local::now();
    let household = settings.household();
    let weather = match (
        settings.current_weather_provider(),
        household.address.weather_location(),
    ) {
        (Some(provider), Some(location)) => {
            let imperial = crate::household::units_are_imperial(household.weather_units.as_deref());
            match tokio::time::timeout(
                SOURCE_BUDGET,
                provider.fetch(&location, imperial, ForecastWhen::Now),
            )
            .await
            {
                Ok(Ok(report)) => Some(report),
                Ok(Err(e)) => {
                    log::info!("briefing: weather unavailable: {e:#}");
                    None
                }
                Err(_) => None,
            }
        }
        _ => None,
    };
    let events = match settings.calendar_source() {
        Some(source) => {
            let end = now
                .date_naive()
                .succ_opt()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .and_then(|d| Local.from_local_datetime(&d).earliest())
                .unwrap_or(now + chrono::Duration::hours(12));
            let window = TimeWindow { start: now, end };
            match tokio::time::timeout(SOURCE_BUDGET, source.events(window)).await {
                Ok(Ok(events)) => events,
                _ => Vec::new(),
            }
        }
        None => Vec::new(),
    };
    compose(
        &now,
        weather.as_ref(),
        &events,
        settings.timers(),
        device_id,
        &Local,
    )
}

/// The briefing text from what was gathered (pure, for tests).
pub fn compose<Tz: TimeZone>(
    now: &DateTime<Tz>,
    weather: Option<&WeatherReport>,
    events: &[CalEvent],
    timers: &TimerService,
    device_id: &str,
    tz: &Tz,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let greeting = match now.hour() {
        0..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    };
    let mut parts = vec![format!(
        "{greeting}. It's {} on {}.",
        spoken_time(now.hour() as u8, now.minute() as u8),
        now.format("%A, %B %-d")
    )];
    if let Some(report) = weather {
        let summary = crate::orchestrator::weather_summary(report);
        let mut chars = summary.chars();
        if let Some(first) = chars.next() {
            parts.push(first.to_uppercase().chain(chars).collect());
        }
    }
    let today = now.date_naive();
    let items: Vec<String> = events
        .iter()
        .filter(|e| !e.summary.trim().is_empty())
        .filter(|e| e.start.date_naive() == today || e.all_day)
        .take(MAX_EVENTS)
        .map(|e| {
            if e.all_day {
                e.summary.trim().to_string()
            } else {
                format!(
                    "{} at {}",
                    e.summary.trim(),
                    spoken_time(e.start.hour() as u8, e.start.minute() as u8)
                )
            }
        })
        .collect();
    match items.as_slice() {
        [] => {}
        [one] => parts.push(format!("On the calendar today: {one}.")),
        [init @ .., last] => parts.push(format!(
            "On the calendar today: {}, and {last}.",
            init.join(", ")
        )),
    }
    let now_ms = now.timestamp_millis();
    let running = timers.list();
    match running.len() {
        0 => {}
        1 => parts.push("You have one timer running.".to_string()),
        n => parts.push(format!("You have {n} timers running.")),
    }
    // Alarms still to come today, anywhere in the house; else this display's next one.
    let alarms = timers.alarms_in(now_ms, tz);
    let upcoming: Vec<(i64, &crate::wyoming::protocol::SharedAlarm)> = alarms
        .iter()
        .filter_map(|a| match rule::status_at(a, now_ms, tz) {
            AlarmStatus::Scheduled { at_ms } => Some((at_ms, a)),
            _ => None,
        })
        .collect();
    let today_left: Vec<String> = upcoming
        .iter()
        .filter(|(at, _)| local_date(*at, tz) == Some(today))
        .map(|(at, a)| {
            let when = spoken_when(*at, now_ms, tz);
            let when = when.strip_prefix("today ").unwrap_or(&when).to_string();
            if a.label.is_empty() {
                format!("an alarm {when}")
            } else {
                format!("the {} alarm {when}", a.label)
            }
        })
        .collect();
    if !today_left.is_empty() {
        parts.push(format!("Later today: {}.", today_left.join(", ")));
    } else if let Some((at, _)) = upcoming.iter().find(|(_, a)| a.device_id == device_id) {
        parts.push(format!(
            "Your next alarm is {}.",
            spoken_when(*at, now_ms, tz)
        ));
    }
    parts.join(" ")
}

/// The local date of `ms` in `tz`.
fn local_date<Tz: TimeZone>(ms: i64, tz: &Tz) -> Option<chrono::NaiveDate> {
    DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(tz).date_naive())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wyoming::protocol::alarm::days;
    use crate::wyoming::protocol::SharedAlarm;
    use chrono_tz::America::New_York;

    fn event(summary: &str, h: u32, m: u32) -> CalEvent {
        CalEvent {
            calendar: "Family".into(),
            summary: summary.into(),
            start: Local
                .from_local_datetime(
                    &chrono::NaiveDate::from_ymd_opt(2026, 12, 8)
                        .unwrap()
                        .and_hms_opt(h, m, 0)
                        .unwrap(),
                )
                .earliest()
                .unwrap(),
            end: None,
            all_day: false,
            location: None,
            organizer: None,
            attendees: vec![],
            description: None,
        }
    }

    #[test]
    fn composes_greeting_weather_calendar_timers_and_alarms() {
        let timers = TimerService::new();
        timers.display_seen("dev-b", "Bedroom");
        let now = New_York
            .with_ymd_and_hms(2026, 12, 8, 7, 0, 0)
            .single()
            .unwrap();
        let now_ms = now.timestamp_millis();
        timers.start("dev-k", Some("eggs"), 300, now_ms as u64);
        let mut gym = SharedAlarm::new(0, 17, 30, 0, 0);
        gym.label = "gym".into();
        timers.add_alarm(gym, "dev-b", now_ms).unwrap();
        timers
            .add_alarm(
                SharedAlarm::new(0, 6, 45, days::WEEKDAYS, 0),
                "dev-b",
                now_ms,
            )
            .unwrap();
        let weather = WeatherReport {
            location_label: "Austin".into(),
            units: "imperial".into(),
            current: crate::weather::CurrentConditions {
                temp: 40,
                high: 55,
                low: 35,
                description: "clear".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        // The calendar events are in the Mac's zone; use their own dates.
        let events = vec![
            event("Dentist", 9, 30),
            event("Pickup", 15, 0),
            event("Swim", 16, 0),
            event("Late", 18, 0),
        ];
        let text = compose(&now, Some(&weather), &events, &timers, "dev-b", &New_York);
        assert!(
            text.starts_with("Good morning. It's 7 AM on Tuesday, December 8."),
            "{text}"
        );
        assert!(text.contains("Clear, it's 40°F in Austin."), "{text}");
        assert!(text.contains("You have one timer running."), "{text}");
        assert!(
            text.contains("Later today: the gym alarm at 5:30 PM."),
            "{text}"
        );
        // Nothing to say beyond the greeting when every source is quiet.
        let quiet = compose(&now, None, &[], &TimerService::new(), "dev-b", &New_York);
        assert_eq!(quiet, "Good morning. It's 7 AM on Tuesday, December 8.");
        // With no alarm left today, this display's next alarm is named.
        let t2 = TimerService::new();
        t2.add_alarm(
            SharedAlarm::new(0, 6, 45, days::WEEKDAYS, 0),
            "dev-b",
            now_ms,
        )
        .unwrap();
        let text = compose(&now, None, &[], &t2, "dev-b", &New_York);
        assert!(
            text.ends_with("Your next alarm is tomorrow at 6:45 AM."),
            "{text}"
        );
    }

    #[test]
    fn calendar_items_are_capped() {
        let now = Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(2026, 12, 8)
                    .unwrap()
                    .and_hms_opt(7, 0, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap();
        let events = vec![
            event("Dentist", 9, 30),
            event("Pickup", 15, 0),
            event("Swim", 16, 0),
            event("Late", 18, 0),
        ];
        let text = compose(&now, None, &events, &TimerService::new(), "dev-b", &Local);
        assert!(
            text.contains(
                "On the calendar today: Dentist at 9:30 AM, Pickup at 3 PM, and Swim at 4 PM."
            ),
            "{text}"
        );
        assert!(!text.contains("Late"));
    }
}
