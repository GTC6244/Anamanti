//! The always-on ambient weather push: a registry of connected weather channels plus
//! a periodic task that fetches current conditions for the household location and
//! fans them out as `anamanti-weather` `{"action":"current"}` frames — so the small
//! icon + temperature beside the idle clock stay fresh without a voice turn.
//!
//! Structurally a twin of [`crate::notify::NotificationService`] — both wrap a
//! [`ChannelRegistry`]: the socket is owned by the per-connection task in
//! [`crate::server`]; the registry only holds an mpsc *sender* into that task. A
//! newly-registered channel is immediately sent the last-known report so the indicator
//! appears at once rather than after the next tick.
//!
//! The same ambient channel also carries the household's **next calendar event**
//! (`anamanti-agenda`) for the display's clock face status row: a second periodic task
//! ([`spawn_agenda_periodic`]) picks the next timed event starting within
//! [`AGENDA_HORIZON`] from the configured web calendars and pushes it (or "nothing").

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;

use serde_json::{to_value as json_to_value, Value};

use crate::calendar::{CalEvent, CalendarSource, TimeWindow};
use crate::notify::ChannelRegistry;
use crate::settings::SharedSettings;
use crate::weather::{WeatherProvider, WeatherReport};
use crate::wyoming::protocol::WyomingEvent;

/// Serialize a report to the JSON `weather` payload carried in the frame; an empty
/// object on the impossible serialize failure keeps the push infallible.
fn to_value(report: &WeatherReport) -> Value {
    json_to_value(report).unwrap_or_default()
}

/// Registry of connected weather channels + the last-known report. Cheap to share
/// behind an `Arc`; construct once at boot and hand a clone to the device-facing
/// server (which registers live channels) and the periodic push task.
#[derive(Default)]
pub struct WeatherService {
    channels: ChannelRegistry<()>,
    /// The most recent report, replayed to a channel the moment it connects.
    last: Mutex<Option<WeatherReport>>,
    /// The most recent agenda push (`anamanti-agenda`), replayed after the report.
    last_agenda: Mutex<Option<WyomingEvent>>,
}

impl WeatherService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a newly-opened weather channel. Returns a connection handle (used to
    /// [`deregister`](Self::deregister) on close) and the receiver the connection task
    /// drains to write pushes out. If a report is already cached it is queued
    /// immediately so the device shows conditions without waiting for the next tick.
    pub fn register(&self) -> (u64, mpsc::UnboundedReceiver<WyomingEvent>) {
        let report = self
            .last
            .lock()
            .unwrap()
            .as_ref()
            .map(|report| WyomingEvent::weather_current(to_value(report)));
        let agenda = self.last_agenda.lock().unwrap().clone();
        self.channels
            .register_with((), report.into_iter().chain(agenda))
    }

    /// Cache and push the household's next calendar event (`None` = nothing coming up
    /// soon) to every connected display as an `anamanti-agenda` frame. Returns the
    /// delivery count.
    pub fn broadcast_agenda(&self, next: Option<(&str, i64)>) -> usize {
        self.broadcast_agenda_frame(WyomingEvent::agenda(next))
    }

    /// Cache and push a full agenda frame (the next event with its end, and the event
    /// happening now — the displays' calendar meeting signal, issue #213).
    pub fn broadcast_agenda_frame(&self, frame: WyomingEvent) -> usize {
        *self.last_agenda.lock().unwrap() = Some(frame.clone());
        self.channels.broadcast(&frame)
    }

    /// Drop a channel from the registry (its task is ending / the device closed).
    pub fn deregister(&self, conn_id: u64) {
        self.channels.deregister(conn_id);
    }

    /// How many weather channels are currently connected.
    pub fn connected(&self) -> usize {
        self.channels.len()
    }

    /// Cache `report` and push it to every connected device as a `current` frame.
    /// Dead channels (receiver dropped) are pruned. Returns the delivery count.
    pub fn broadcast(&self, report: &WeatherReport) -> usize {
        *self.last.lock().unwrap() = Some(report.clone());
        self.channels
            .broadcast(&WyomingEvent::weather_current(to_value(report)))
    }
}

/// Spawn the periodic ambient-weather push: every `interval`, one [`push_once`] with the
/// *currently selected* forecast provider built from `settings` (so a config-page
/// provider/key change retargets the push without a restart). Returns immediately; the
/// task runs for the process lifetime.
pub fn spawn_periodic(
    service: Arc<WeatherService>,
    settings: Arc<SharedSettings>,
    interval: Duration,
) {
    tokio::spawn(async move {
        // A tiny initial delay lets the device dial its channel before the first push.
        tokio::time::sleep(Duration::from_secs(2)).await;
        loop {
            push_once(&service, &settings, settings.current_weather_provider()).await;
            tokio::time::sleep(interval).await;
        }
    });
}

/// How far ahead an event counts as "due soon" for the clock face's next-event slot.
pub const AGENDA_HORIZON: chrono::Duration = chrono::Duration::hours(3);

/// How often the agenda push re-reads the calendars (the feed fetch itself is cached by
/// the calendar source's own TTL, so this is cheap).
pub const AGENDA_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// The next **timed** event (all-day events are skipped — they have no start time worth
/// a status icon) that starts after `now` and within `horizon`, as `(title, start epoch
/// ms)`. `events` need not be sorted.
pub fn next_soon(
    events: &[CalEvent],
    now: chrono::DateTime<chrono::Local>,
    horizon: chrono::Duration,
) -> Option<(String, i64)> {
    events
        .iter()
        .filter(|e| !e.all_day && e.start > now && e.start <= now + horizon)
        .filter(|e| !e.summary.trim().is_empty())
        .min_by_key(|e| e.start)
        .map(|e| (e.summary.trim().to_string(), e.start.timestamp_millis()))
}

/// The timed event happening at `now` (started, not yet ended), as `(title, end epoch
/// ms)` — the displays' "a calendar event is happening now" meeting signal (issue #213).
/// All-day events and events with no end don't count; of several, the one ending last.
pub fn happening_now(
    events: &[CalEvent],
    now: chrono::DateTime<chrono::Local>,
) -> Option<(String, i64)> {
    events
        .iter()
        .filter(|e| !e.all_day && e.start <= now && e.end.is_some_and(|end| end > now))
        .filter(|e| !e.summary.trim().is_empty())
        .max_by_key(|e| e.end)
        .map(|e| {
            let end = e.end.map(|t| t.timestamp_millis()).unwrap_or_default();
            (e.summary.trim().to_string(), end)
        })
}

/// The end (epoch ms) of the event [`next_soon`] picked, when it has one.
fn end_of(events: &[CalEvent], title: &str, start_ms: i64) -> Option<i64> {
    events
        .iter()
        .find(|e| !e.all_day && e.summary.trim() == title && e.start.timestamp_millis() == start_ms)
        .and_then(|e| e.end)
        .map(|t| t.timestamp_millis())
}

/// One agenda tick: read the events starting in the next [`AGENDA_HORIZON`] and push
/// the first (or "nothing"), with its end, plus the timed event happening now. A calendar fetch failure keeps the last push on screen
/// (the display also hides an event once it has started). Returns the delivery count,
/// or `None` when the fetch failed.
pub async fn push_agenda_once(
    service: &WeatherService,
    source: &dyn CalendarSource,
) -> Option<usize> {
    let now = chrono::Local::now();
    let window = TimeWindow {
        start: now,
        end: now + AGENDA_HORIZON,
    };
    match source.events(window).await {
        Ok(events) => {
            let next = next_soon(&events, now, AGENDA_HORIZON);
            let current = happening_now(&events, now);
            let frame = WyomingEvent::agenda_with(
                next.as_ref()
                    .map(|(t, ms)| (t.as_str(), *ms, end_of(&events, t, *ms))),
                current.as_ref().map(|(t, end)| (t.as_str(), *end)),
            );
            Some(service.broadcast_agenda_frame(frame))
        }
        Err(e) => {
            log::debug!("agenda push: calendar unavailable: {e:#}");
            None
        }
    }
}

/// Spawn the periodic agenda push (every [`AGENDA_INTERVAL`]) over the ambient channel.
/// Only started when a web calendar is configured.
pub fn spawn_agenda_periodic(service: Arc<WeatherService>, source: Arc<dyn CalendarSource>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        loop {
            push_agenda_once(&service, source.as_ref()).await;
            tokio::time::sleep(AGENDA_INTERVAL).await;
        }
    });
}

/// One ambient-weather tick. Reads the **live** household location and units from the
/// settings (so a config-page edit of either applies on the next tick, matching the
/// spoken weather path), fetches current conditions from `provider`, and broadcasts
/// them to every connected weather channel. Returns the delivery count, or `None` when
/// the tick was skipped: no home location, weather disabled (`provider` is `None`), or
/// the fetch failed (the previous report stays on screen).
pub async fn push_once(
    service: &WeatherService,
    settings: &SharedSettings,
    provider: Option<Arc<dyn WeatherProvider>>,
) -> Option<usize> {
    let household = settings.household();
    let Some(provider) = provider else {
        log::debug!("weather push: weather disabled; skipping tick");
        return None;
    };
    let Some(location) = household.address.weather_location() else {
        log::debug!("weather push: no home location set; skipping tick");
        return None;
    };
    let imperial = crate::household::units_are_imperial(household.weather_units.as_deref());
    match provider
        .fetch(&location, imperial, crate::weather::ForecastWhen::Now)
        .await
    {
        Ok(report) => {
            let n = service.broadcast(&report);
            log::debug!(
                "weather push: {} in {} → {n} device(s)",
                report.current.temp,
                report.location_label
            );
            Some(n)
        }
        Err(e) => {
            log::warn!("weather push: fetch failed: {e:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::weather::{CurrentConditions, WeatherReport};
    use crate::wyoming::protocol::types;

    fn report() -> WeatherReport {
        WeatherReport {
            location_label: "Austin, Texas".into(),
            units: "imperial".into(),
            when_label: String::new(),
            current: CurrentConditions {
                temp: 72,
                description: "partly cloudy".into(),
                ..Default::default()
            },
            hourly: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn broadcasts_and_prunes_dead_channels() {
        let svc = WeatherService::new();
        assert_eq!(svc.connected(), 0);

        let (id_a, mut rx_a) = svc.register();
        let (_id_b, rx_b) = svc.register();
        assert_eq!(svc.connected(), 2);

        drop(rx_b);
        assert_eq!(svc.broadcast(&report()), 1);
        assert_eq!(svc.connected(), 1);

        let got = rx_a.try_recv().expect("live channel received the push");
        assert_eq!(got.event_type, types::WEATHER);
        assert_eq!(got.data["action"], serde_json::json!("current"));

        svc.deregister(id_a);
        assert_eq!(svc.connected(), 0);
    }

    #[test]
    fn a_new_channel_gets_the_last_report_immediately() {
        let svc = WeatherService::new();
        svc.broadcast(&report()); // caches, nobody connected yet
        let (_id, mut rx) = svc.register();
        let got = rx
            .try_recv()
            .expect("late joiner replayed the cached report");
        assert_eq!(got.event_type, types::WEATHER);
    }

    fn event(summary: &str, start: chrono::DateTime<chrono::Local>, all_day: bool) -> CalEvent {
        CalEvent {
            calendar: "Family".into(),
            summary: summary.into(),
            start,
            end: None,
            all_day,
            location: None,
            organizer: None,
            attendees: Vec::new(),
            description: None,
        }
    }

    #[test]
    fn next_soon_picks_the_first_timed_event_inside_the_horizon() {
        use chrono::{Duration as D, Local, TimeZone};
        let now = Local.with_ymd_and_hms(2026, 12, 9, 6, 0, 0).unwrap();
        let events = vec![
            event("Later", now + D::hours(2), false),
            event("Holiday", now + D::minutes(5), true), // all-day: skipped
            event("Started", now - D::minutes(5), false), // already begun: skipped
            event("Dentist", now + D::minutes(45), false),
            event("Tomorrow", now + D::hours(20), false), // past the horizon
        ];
        let (title, ms) = next_soon(&events, now, AGENDA_HORIZON).unwrap();
        assert_eq!(title, "Dentist");
        assert_eq!(ms, (now + D::minutes(45)).timestamp_millis());
        assert_eq!(next_soon(&events[4..], now, AGENDA_HORIZON), None);
    }

    #[test]
    fn happening_now_is_the_timed_event_in_progress() {
        use chrono::{Duration as D, Local, TimeZone};
        let now = Local.with_ymd_and_hms(2026, 12, 9, 10, 0, 0).unwrap();
        let with_end = |name: &str, start, end| CalEvent {
            end: Some(end),
            ..event(name, start, false)
        };
        let events = vec![
            with_end("Standup", now - D::minutes(5), now + D::minutes(10)),
            with_end("Planning", now - D::minutes(30), now + D::minutes(30)),
            with_end("Earlier", now - D::hours(2), now - D::hours(1)),
            with_end("Soon", now + D::minutes(5), now + D::hours(1)),
            event("No end", now - D::minutes(1), false),
            CalEvent {
                end: Some(now + D::hours(10)),
                ..event("Holiday", now - D::hours(10), true)
            },
        ];
        assert_eq!(
            happening_now(&events, now),
            Some((
                "Planning".to_string(),
                (now + D::minutes(30)).timestamp_millis()
            ))
        );
        // At an event's end it is over.
        assert_eq!(happening_now(&events[2..3], now - D::hours(1)), None);
        assert_eq!(happening_now(&events[3..], now), None);
        assert_eq!(
            end_of(&events, "Soon", (now + D::minutes(5)).timestamp_millis()),
            Some((now + D::hours(1)).timestamp_millis())
        );
    }

    #[test]
    fn a_new_channel_gets_the_last_report_and_agenda() {
        let svc = WeatherService::new();
        svc.broadcast(&report());
        assert_eq!(svc.broadcast_agenda(Some(("Dentist", 42))), 0);
        let (_id, mut rx) = svc.register();
        assert_eq!(rx.try_recv().unwrap().event_type, types::WEATHER);
        let agenda = rx.try_recv().unwrap();
        assert_eq!(
            agenda.agenda_next(),
            Some(Some(("Dentist".to_string(), 42)))
        );
        // A live channel gets each later agenda push.
        assert_eq!(svc.broadcast_agenda(None), 1);
        assert_eq!(rx.try_recv().unwrap().agenda_next(), Some(None));
    }

    /// A calendar that returns a fixed list, or fails when `events` is `None`.
    struct FakeCalendar(Option<Vec<CalEvent>>);

    #[async_trait::async_trait]
    impl CalendarSource for FakeCalendar {
        async fn events(&self, _window: TimeWindow) -> anyhow::Result<Vec<CalEvent>> {
            self.0
                .clone()
                .ok_or_else(|| anyhow::anyhow!("feed unreachable"))
        }

        fn calendar_names(&self) -> Vec<String> {
            vec!["Family".into()]
        }
    }

    #[tokio::test]
    async fn push_agenda_once_broadcasts_and_caches_the_next_event() {
        use chrono::{Duration as D, Local};
        let svc = WeatherService::new();
        let (_id, mut rx) = svc.register();
        let start = Local::now() + D::minutes(30);
        let cal = FakeCalendar(Some(vec![
            event("Holiday", Local::now() + D::minutes(1), true),
            event("Dentist", start, false),
        ]));
        assert_eq!(push_agenda_once(&svc, &cal).await, Some(1));
        let want = Some(Some(("Dentist".to_string(), start.timestamp_millis())));
        assert_eq!(rx.try_recv().unwrap().agenda_next(), want);
        // A display that connects later gets it straight away.
        let (_id2, mut late) = svc.register();
        assert_eq!(late.try_recv().unwrap().agenda_next(), want);

        // Nothing coming up: an explicit "nothing" push clears the slot.
        assert_eq!(
            push_agenda_once(&svc, &FakeCalendar(Some(Vec::new()))).await,
            Some(2)
        );
        assert_eq!(rx.try_recv().unwrap().agenda_next(), Some(None));
    }

    #[tokio::test]
    async fn push_agenda_once_keeps_the_last_agenda_when_the_calendar_fails() {
        use chrono::{Duration as D, Local};
        let svc = WeatherService::new();
        let start = Local::now() + D::minutes(30);
        let ok = FakeCalendar(Some(vec![event("Dentist", start, false)]));
        push_agenda_once(&svc, &ok).await;
        let (_id, mut rx) = svc.register();
        assert!(rx.try_recv().is_ok(), "cached agenda replayed");

        assert_eq!(push_agenda_once(&svc, &FakeCalendar(None)).await, None);
        assert!(rx.try_recv().is_err(), "a failed fetch pushes nothing");
        let (_id2, mut late) = svc.register();
        assert_eq!(
            late.try_recv().unwrap().agenda_next(),
            Some(Some(("Dentist".to_string(), start.timestamp_millis()))),
            "the last good agenda is still what new displays get"
        );
    }

    /// Records the `imperial` flag of every fetch.
    struct UnitsProbe(std::sync::Mutex<Vec<bool>>);

    #[async_trait::async_trait]
    impl WeatherProvider for UnitsProbe {
        async fn fetch(
            &self,
            _location: &str,
            imperial: bool,
            _when: crate::weather::ForecastWhen,
        ) -> anyhow::Result<WeatherReport> {
            self.0.lock().unwrap().push(imperial);
            Ok(report())
        }
    }

    fn household(units: &str) -> crate::settings::Household {
        crate::settings::Household {
            address: crate::household::HomeAddress {
                city: Some("Austin".into()),
                state: Some("Texas".into()),
                ..Default::default()
            },
            weather_units: Some(units.into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn each_tick_reads_the_live_household_units() {
        // Regression guard: the push used to capture `imperial` once at boot, so the
        // idle-screen weather disagreed with the spoken weather after a units change.
        let settings = crate::settings::SharedSettings::fixed(
            std::sync::Arc::new(crate::llm::mock::MockLlm::new("")),
            "mock",
            None,
        );
        let svc = WeatherService::new();
        let probe = Arc::new(UnitsProbe(Default::default()));

        settings.apply_household(&household("metric"));
        assert_eq!(
            push_once(&svc, &settings, Some(probe.clone())).await,
            Some(0)
        );
        settings.apply_household(&household("imperial"));
        assert_eq!(
            push_once(&svc, &settings, Some(probe.clone())).await,
            Some(0)
        );

        assert_eq!(*probe.0.lock().unwrap(), vec![false, true]);
    }

    #[tokio::test]
    async fn a_tick_without_a_home_location_or_provider_is_skipped() {
        let settings = crate::settings::SharedSettings::fixed(
            std::sync::Arc::new(crate::llm::mock::MockLlm::new("")),
            "mock",
            None,
        );
        let svc = WeatherService::new();
        let probe = Arc::new(UnitsProbe(Default::default()));
        assert_eq!(push_once(&svc, &settings, Some(probe.clone())).await, None);
        settings.apply_household(&household("metric"));
        assert_eq!(push_once(&svc, &settings, None).await, None);
        assert!(probe.0.lock().unwrap().is_empty());
    }
}
