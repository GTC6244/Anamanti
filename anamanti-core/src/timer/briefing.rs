//! The morning briefing an alarm can speak after it is stopped (issue #212).
//!
//! **Templated, no LLM:** a greeting with the time and date, the current weather (the
//! same one-line summary as the System-1 weather fast path), the first few calendar
//! items of the day, and today's timers and alarms. Each source is optional and
//! bounded by [`SOURCE_BUDGET`]; one that is off, slow or failing is simply left out.
//!
//! **Language:** like every spoken canned reply (`plans/BilingualPlan.md` §2.2), the
//! words come from [`crate::lang::phrases`] in en / pt-BR / fr-CA. No turn precedes a
//! briefing, so it is spoken in the household's default language (`language.default`),
//! with that language's Piper voice ([`crate::orchestrator::Pipeline::announce_in`]).
//!
//! **Do not disturb:** the briefing speaks unprompted, so [`for_display`] asks the
//! spoken-push gate first, in its after-an-alarm form
//! ([`crate::dnd::DndService::speech_gate_after_alarm`], issue #213). A DND that is only
//! the display's sleep hours doesn't stop it: the alarm ended the night, and a bedroom
//! alarm is usually stopped inside sleep hours. A manual DND, a meeting or the household
//! quiet time skips it — the alarm itself still rang. Nothing is held for later, and no
//! refusal is spoken (the only listener is the display that is in DND).

use std::time::Duration;

use chrono::{DateTime, Local, TimeZone, Timelike};

use super::TimerService;
use crate::calendar::{CalEvent, TimeWindow};
use crate::dnd::DndGate;
use crate::lang::{phrases, Lang};
use crate::settings::SharedSettings;
use crate::weather::{ForecastWhen, WeatherReport};
use crate::wyoming::protocol::alarm::{self as rule, AlarmStatus};

/// How long the briefing waits on each outside source (weather, calendar).
pub const SOURCE_BUDGET: Duration = Duration::from_millis(3000);

/// How many calendar items it reads out.
pub const MAX_EVENTS: usize = 3;

/// The priority the briefing asks the DND gate with: an ordinary spoken push, never an
/// `alert`, so a manual DND, a meeting or the quiet time always silences it.
pub const GATE_PRIORITY: &str = "info";

/// The briefing to speak on display `device_id` after its alarm was stopped, or `None`
/// when the display is in do-not-disturb at `now_ms` for anything but its sleep hours
/// (the [`speech_gate_after_alarm`](crate::dnd::DndService::speech_gate_after_alarm)
/// refused). Sources are only fetched when it will be spoken.
pub async fn for_display(
    settings: &SharedSettings,
    device_id: &str,
    lang: Lang,
    now_ms: i64,
) -> Option<String> {
    match settings
        .dnd()
        .speech_gate_after_alarm(device_id, GATE_PRIORITY, lang, now_ms)
    {
        DndGate::Allow => Some(build(settings, device_id, lang).await),
        DndGate::Busy { until_ms, .. } => {
            log::info!("briefing for {device_id:?} skipped: do not disturb (until {until_ms:?})");
            None
        }
    }
}

/// Gather the sources and compose the briefing for the display `device_id`, in `lang`.
/// Doesn't check do-not-disturb — speak it through [`for_display`].
pub async fn build(settings: &SharedSettings, device_id: &str, lang: Lang) -> String {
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
        lang,
        &now,
        weather.as_ref(),
        &events,
        settings.timers(),
        device_id,
        &Local,
    )
}

/// The briefing text from what was gathered, in `lang` (pure, for tests).
pub fn compose<Tz: TimeZone>(
    lang: Lang,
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
    let mut parts = vec![phrases::briefing_greeting(lang, now)];
    if let Some(report) = weather {
        // The System-1 weather line, as the weather fast path speaks it.
        let summary = match lang {
            Lang::En => crate::orchestrator::weather_summary(report),
            other => phrases::weather_summary(other, report),
        };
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
            let at = (!e.all_day).then(|| (e.start.hour() as u8, e.start.minute() as u8));
            phrases::briefing_event(lang, e.summary.trim(), at)
        })
        .collect();
    parts.extend(phrases::briefing_calendar(lang, &items));
    parts.extend(phrases::briefing_timers(lang, timers.list().len()));
    // Alarms still to come today, anywhere in the house; else this display's next one.
    let now_ms = now.timestamp_millis();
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
        .filter_map(|(at, a)| {
            let local = local_time(*at, tz)?;
            (local.date() == today).then(|| {
                phrases::briefing_alarm_today(
                    lang,
                    &a.label,
                    local.hour() as u8,
                    local.minute() as u8,
                )
            })
        })
        .collect();
    if !today_left.is_empty() {
        parts.push(phrases::briefing_alarms_later(lang, &today_left));
    } else if let Some((at, _)) = upcoming.iter().find(|(_, a)| a.device_id == device_id) {
        if let Some(local) = local_time(*at, tz) {
            let when = phrases::alarm_when(
                lang,
                (local.date() - today).num_days(),
                local.date(),
                local.hour() as u8,
                local.minute() as u8,
            );
            parts.push(phrases::briefing_next_alarm(lang, &when));
        }
    }
    parts.join(" ")
}

/// The local wall-clock time of `ms` in `tz`.
fn local_time<Tz: TimeZone>(ms: i64, tz: &Tz) -> Option<chrono::NaiveDateTime> {
    DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(tz).naive_local())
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
        let text = compose(
            Lang::En,
            &now,
            Some(&weather),
            &events,
            &timers,
            "dev-b",
            &New_York,
        );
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
        let quiet = compose(
            Lang::En,
            &now,
            None,
            &[],
            &TimerService::new(),
            "dev-b",
            &New_York,
        );
        assert_eq!(quiet, "Good morning. It's 7 AM on Tuesday, December 8.");
        // With no alarm left today, this display's next alarm is named.
        let t2 = TimerService::new();
        t2.add_alarm(
            SharedAlarm::new(0, 6, 45, days::WEEKDAYS, 0),
            "dev-b",
            now_ms,
        )
        .unwrap();
        let text = compose(Lang::En, &now, None, &[], &t2, "dev-b", &New_York);
        assert!(
            text.ends_with("Your next alarm is tomorrow at 6:45 AM."),
            "{text}"
        );
    }

    #[test]
    fn the_briefing_speaks_the_household_language() {
        let timers = TimerService::new();
        let now = New_York
            .with_ymd_and_hms(2026, 12, 8, 7, 0, 0)
            .single()
            .unwrap();
        let now_ms = now.timestamp_millis();
        timers.start("dev-k", None, 300, now_ms as u64);
        let mut gym = SharedAlarm::new(0, 17, 30, 0, 0);
        gym.label = "academia".into();
        timers.add_alarm(gym, "dev-b", now_ms).unwrap();
        let pt = compose(Lang::PtBr, &now, None, &[], &timers, "dev-b", &New_York);
        assert_eq!(
            pt,
            "Bom dia. São 7 horas, terça-feira, 8 de dezembro. Você tem um temporizador \
             ativo. Mais tarde hoje: o alarme academia às 17 horas e 30."
        );
        let t2 = TimerService::new();
        t2.add_alarm(
            SharedAlarm::new(0, 6, 45, days::WEEKDAYS, 0),
            "dev-b",
            now_ms,
        )
        .unwrap();
        let fr = compose(Lang::FrCa, &now, None, &[], &t2, "dev-b", &New_York);
        assert_eq!(
            fr,
            "Bonjour. Il est 7 heures, mardi le 8 décembre. Votre prochaine alarme est \
             demain à 6 heures 45."
        );
        // No English literal leaks into another language.
        for text in [&pt, &fr] {
            for en in ["Good", "It's", "calendar", "timer", "Later", "Your next"] {
                assert!(!text.contains(en), "{en:?} in {text:?}");
            }
        }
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
        let text = compose(
            Lang::En,
            &now,
            None,
            &events,
            &TimerService::new(),
            "dev-b",
            &Local,
        );
        assert!(
            text.contains(
                "On the calendar today: Dentist at 9:30 AM, Pickup at 3 PM, and Swim at 4 PM."
            ),
            "{text}"
        );
        assert!(!text.contains("Late"));
    }
}
