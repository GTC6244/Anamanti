//! Persistent ambient-weather channel (`role=weather`): reads the orchestrator's
//! periodic `anamanti-weather` current-conditions broadcast so the small icon +
//! temperature beside the idle clock stay fresh without a voice turn. The connection,
//! registration and reconnect logic is the shared [`super::push_channel`] driver; this
//! module only picks the weather report out of each frame (the raw `weather` JSON object,
//! as a string) — and the household's next calendar event (`anamanti-agenda`), which
//! rides the same ambient channel for the clock face's status row.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use super::discovery::EndpointCache;
use super::protocol::{self, WyomingEvent};
use super::push_channel::{self, Channel};

/// What an ambient-channel frame carries for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmbientPush {
    /// A current-conditions report (the serialized `weather` object).
    Weather(String),
    /// The next calendar event as `{"title","start_ms","end_ms"?}` JSON, plus the event
    /// happening now as `"now": {"title","end_ms"}`; an empty string for neither.
    Agenda(String),
}

/// Decode an ambient-channel frame: a weather report or the agenda.
pub fn decode(ev: &WyomingEvent) -> Option<AmbientPush> {
    if let Some(next) = ev.agenda_next() {
        // The next event as flat `{"title","start_ms","end_ms"?}`, plus the timed event
        // happening now as `"now": {"title","end_ms"}` (issue #213's calendar meeting
        // signal); empty when there is neither.
        let mut obj = serde_json::Map::new();
        if let Some((title, start_ms)) = next {
            obj.insert("title".into(), title.into());
            obj.insert("start_ms".into(), start_ms.into());
            if let Some(end) = ev.agenda_next_end() {
                obj.insert("end_ms".into(), end.into());
            }
        }
        if let Some(Some((title, end_ms))) = ev.agenda_now() {
            obj.insert(
                "now".into(),
                serde_json::json!({ "title": title, "end_ms": end_ms }),
            );
        }
        let json = if obj.is_empty() {
            String::new()
        } else {
            serde_json::Value::Object(obj).to_string()
        };
        return Some(AmbientPush::Agenda(json));
    }
    report_json(ev).map(AmbientPush::Weather)
}

/// Extract the serialized `weather` report object from an `anamanti-weather` frame,
/// or `None` if `ev` is a different frame or carries no report. Both `show` and
/// `current` actions carry a report; the ambient channel normally sees `current`.
pub fn report_json(ev: &WyomingEvent) -> Option<String> {
    match ev.weather_command()? {
        protocol::WeatherCommand::Show(v) | protocol::WeatherCommand::Current(v) => {
            Some(v.to_string())
        }
        protocol::WeatherCommand::Dismiss => None,
    }
}

/// Run the persistent weather channel until `running` is cleared or the consumer goes
/// away (see [`push_channel::run`]). Each pushed report / agenda is handed to `on_push`.
pub async fn run<F>(
    cache: &EndpointCache,
    discovery_timeout: Duration,
    orchestrator_key: Option<String>,
    device_id: String,
    device_name: String,
    running: Arc<AtomicBool>,
    on_push: F,
) where
    F: FnMut(AmbientPush) -> bool,
{
    let channel = Channel {
        label: "weather",
        hello: WyomingEvent::hello_weather(device_id, "", device_name),
        stamp_hello: None,
        outbound: None,
    };
    push_channel::run(
        cache,
        discovery_timeout,
        orchestrator_key,
        channel,
        running,
        decode,
        on_push,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_report_from_current_and_show() {
        let report = json!({ "location_label": "Austin", "units": "imperial" });
        let cur = WyomingEvent::weather_current(report.clone());
        assert!(report_json(&cur).unwrap().contains("Austin"));
        let show = WyomingEvent::weather_show(report);
        assert!(report_json(&show).unwrap().contains("imperial"));
    }

    #[test]
    fn decodes_weather_and_agenda_pushes() {
        let cur = WyomingEvent::weather_current(json!({ "location_label": "Austin" }));
        assert!(matches!(decode(&cur), Some(AmbientPush::Weather(j)) if j.contains("Austin")));
        let next = decode(&WyomingEvent::agenda(Some(("Dentist", 42)))).unwrap();
        let AmbientPush::Agenda(j) = next else {
            panic!("agenda")
        };
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["title"], "Dentist");
        assert_eq!(v["start_ms"], 42);
        assert_eq!(
            decode(&WyomingEvent::agenda(None)),
            Some(AmbientPush::Agenda(String::new()))
        );
        // The event happening now and the next event's end ride along (issue #213).
        let full = decode(&WyomingEvent::agenda_with(
            Some(("Review", 50, Some(80))),
            Some(("Standup", 30)),
        ))
        .unwrap();
        let AmbientPush::Agenda(j) = full else {
            panic!("agenda")
        };
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["title"], "Review");
        assert_eq!(v["end_ms"], 80);
        assert_eq!(v["now"], json!({ "title": "Standup", "end_ms": 30 }));
        let only_now = decode(&WyomingEvent::agenda_with(None, Some(("Standup", 30)))).unwrap();
        let AmbientPush::Agenda(j) = only_now else {
            panic!("agenda")
        };
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert!(v.get("title").is_none());
        assert_eq!(v["now"]["title"], "Standup");
        assert_eq!(decode(&WyomingEvent::interrupt()), None);
    }

    #[test]
    fn dismiss_and_other_frames_yield_no_report() {
        assert_eq!(report_json(&WyomingEvent::weather_dismiss()), None);
        assert_eq!(report_json(&WyomingEvent::interrupt()), None);
    }
}
