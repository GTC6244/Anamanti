//! Persistent proactive-notification channel (Approach A, visual-only phase;
//! `role=notify`): reads `anamanti-notify` push frames so the orchestrator can reach the
//! display unprompted. The connection, registration and reconnect logic is the shared
//! [`super::push_channel`] driver (see there for the transport details); this module
//! only decodes each frame into a [`NotifyPush`]: a [`Notification`] (a held-notification
//! summary carries its `items`), or the household quiet time. The channel also carries
//! this display's do-not-disturb up to the Core (issue #213): on its hello and as
//! `anamanti-dnd-update` on every change ([`crate::engine::dnd`]). (Timers have their own
//! channel, [`super::timers_channel`].)

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use super::discovery::EndpointCache;
use super::protocol::{types, HeldItem, WyomingEvent};
use super::push_channel::{self, Channel};

/// A proactive notification decoded from an `anamanti-notify` frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    /// Stable id (for dedup / ack in a later phase).
    pub id: String,
    /// `"info"` | `"reminder"` | `"alert"` (defaults to `"info"` if absent).
    pub priority: String,
    /// Short headline.
    pub title: String,
    /// Body text.
    pub body: String,
    /// The held notifications, when this is a "While you were busy" summary (else
    /// empty).
    pub items: Vec<HeldItem>,
}

/// What the notify channel hands the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum NotifyPush {
    /// A banner to show.
    Note(Notification),
    /// The household quiet time ends at this epoch ms, or `None` (none / ended).
    QuietTime(Option<i64>),
}

impl NotifyPush {
    /// Decode a notify-channel frame (`None` for anything else).
    pub fn from_event(ev: &WyomingEvent) -> Option<Self> {
        if let Some(until) = ev.quiet_time_until() {
            return Some(Self::QuietTime(until));
        }
        Notification::from_event(ev).map(Self::Note)
    }
}

impl Notification {
    /// Decode an `anamanti-notify` frame, or `None` if `ev` is a different frame.
    pub fn from_event(ev: &WyomingEvent) -> Option<Self> {
        if ev.event_type != types::ANAMANTI_NOTIFY {
            return None;
        }
        let field = |key: &str| {
            ev.data
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        };
        let priority = field("priority");
        Some(Self {
            id: field("id"),
            priority: if priority.is_empty() {
                "info".to_string()
            } else {
                priority
            },
            title: field("title"),
            body: field("body"),
            items: ev.notify_items(),
        })
    }
}

/// Run the persistent notify channel until `running` is cleared or the consumer goes
/// away (see [`push_channel::run`]). Each decoded push is handed to `on_notification`.
#[allow(clippy::too_many_arguments)]
pub async fn run<F>(
    cache: &EndpointCache,
    discovery_timeout: Duration,
    orchestrator_key: Option<String>,
    device_id: String,
    device_name: String,
    room_mode: String,
    running: Arc<AtomicBool>,
    on_notification: F,
) where
    F: FnMut(NotifyPush) -> bool,
{
    // `instance_id` is left empty — the orchestrator only needs the role + device id +
    // friendly name, plus this display's room mode (optional; e.g. "bedroom") and its
    // current do-not-disturb (stamped fresh on every connect, then kept current).
    let channel = Channel {
        label: "notify",
        hello: WyomingEvent::hello(device_id, "", device_name).with_room_mode(&room_mode),
        stamp_hello: Some(crate::engine::dnd::stamp_hello),
        outbound: Some(crate::engine::dnd::outbound()),
    };
    push_channel::run(
        cache,
        discovery_timeout,
        orchestrator_key,
        channel,
        running,
        NotifyPush::from_event,
        on_notification,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_notify_frame() {
        let ev = WyomingEvent::notify("7-0", "alert", "Doorbell", "Someone is at the door");
        let note = Notification::from_event(&ev).expect("decodes");
        assert_eq!(
            note,
            Notification {
                id: "7-0".into(),
                priority: "alert".into(),
                title: "Doorbell".into(),
                body: "Someone is at the door".into(),
                items: Vec::new(),
            }
        );
    }

    #[test]
    fn missing_priority_defaults_to_info() {
        let ev = WyomingEvent::with_data(types::ANAMANTI_NOTIFY, json!({ "title": "Hi" }));
        let note = Notification::from_event(&ev).expect("decodes");
        assert_eq!(note.priority, "info");
        assert_eq!(note.title, "Hi");
        assert!(note.body.is_empty());
    }

    #[test]
    fn ignores_non_notify_frames() {
        assert_eq!(Notification::from_event(&WyomingEvent::interrupt()), None);
        assert_eq!(NotifyPush::from_event(&WyomingEvent::interrupt()), None);
    }

    #[test]
    fn decodes_a_summary_and_the_quiet_time() {
        let items = vec![HeldItem {
            id: "1".into(),
            priority: "info".into(),
            title: "Parcel".into(),
            body: String::new(),
            at_ms: 4,
        }];
        let ev = WyomingEvent::notify_summary(
            "s",
            "While you were busy: 1 notification",
            "Parcel",
            &items,
        );
        match NotifyPush::from_event(&ev) {
            Some(NotifyPush::Note(n)) => {
                assert_eq!(n.items, items);
                assert_eq!(n.title, "While you were busy: 1 notification");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            NotifyPush::from_event(&WyomingEvent::quiet_time(Some(9))),
            Some(NotifyPush::QuietTime(Some(9)))
        );
        assert_eq!(
            NotifyPush::from_event(&WyomingEvent::quiet_time(None)),
            Some(NotifyPush::QuietTime(None))
        );
    }
}
