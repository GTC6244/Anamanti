//! Per-display **Do Not Disturb** on the wire (issue #213).
//!
//! Each display works out its own do-not-disturb state (its manual setting, its sleep
//! hours, a meeting, and the household quiet time the Core pushes) and reports it to the
//! Core, which is the source of truth for routing: it holds non-`alert` notifications for
//! a display in DND and delivers a summary when DND ends.
//!
//! The frames:
//!
//! * `anamanti-hello` (notify role) carries an optional `dnd` object ([`DndState`]) so the
//!   Core knows the state before it routes anything to a fresh connection. Absent = not
//!   in DND (an older display).
//! * [`types::DND_UPDATE`](crate::types::DND_UPDATE) (device → Core, on the notify
//!   channel): the display's state changed.
//! * [`types::DND`](crate::types::DND) (Core → device, a voice device action on the turn
//!   socket): "do not disturb for two hours", "I'm in a meeting".
//! * [`types::QUIET_TIME`](crate::types::QUIET_TIME) (Core → device, on the notify
//!   channel): the household quiet time (e.g. a baby's nap), which applies to every
//!   display.
//! * `anamanti-notify` may carry `items` (the held notifications) when it is the
//!   "While you were busy" summary.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{types, WyomingEvent};

/// Why a display is in do-not-disturb (the `reason` of a [`DndState`]).
pub mod reason {
    /// The display's own manual setting (touch or voice).
    pub const MANUAL: &str = "manual";
    /// The household quiet time set on the Core.
    pub const QUIET_TIME: &str = "quiet_time";
    /// A meeting: the display's "in a meeting" toggle or a calendar event happening now.
    pub const MEETING: &str = "meeting";
    /// The display's sleep hours.
    pub const SLEEP_HOURS: &str = "sleep_hours";
}

/// One display's do-not-disturb state, as it reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DndState {
    /// Whether the display is in do-not-disturb.
    pub active: bool,
    /// Why (one of [`reason`]); empty when not active.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// When it ends (epoch ms), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
}

impl DndState {
    /// Not in do-not-disturb.
    pub fn off() -> Self {
        Self::default()
    }

    /// In do-not-disturb for `reason`, ending at `until_ms` if known.
    pub fn on(reason: &str, until_ms: Option<i64>) -> Self {
        Self {
            active: true,
            reason: reason.to_string(),
            until_ms,
        }
    }

    /// Whether this state keeps the display busy at `now_ms`: active, and its end (if
    /// any) not yet reached. A state whose `until_ms` has passed counts as over even if
    /// the display hasn't said so yet.
    pub fn busy_at(&self, now_ms: i64) -> bool {
        self.active && self.until_ms.is_none_or(|until| now_ms < until)
    }

    fn from_value(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        serde_json::from_value(v.clone()).ok()
    }

    fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// A voice do-not-disturb command for the speaking display (the [`types::DND`] frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DndCommand {
    /// Turn this display's do-not-disturb on or off, optionally until `until_ms`.
    Dnd { on: bool, until_ms: Option<i64> },
    /// Mark a meeting as started or over on this display, optionally until `until_ms`.
    Meeting { on: bool, until_ms: Option<i64> },
}

/// One held notification inside a "While you were busy" summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldItem {
    pub id: String,
    pub priority: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// When the Core received it (epoch ms).
    #[serde(default)]
    pub at_ms: i64,
}

impl WyomingEvent {
    /// Stamp this display's do-not-disturb state on an `anamanti-hello` frame as the
    /// optional `data.dnd` field. Backward compatible: an older Core ignores it. A no-op
    /// on any other frame type.
    pub fn with_dnd(mut self, dnd: &DndState) -> Self {
        if self.event_type == types::ANAMANTI_HELLO {
            if let Value::Object(map) = &mut self.data {
                map.insert("dnd".into(), dnd.to_value());
            }
        }
        self
    }

    /// The optional `dnd` state from an `anamanti-hello` frame (`None` for another frame
    /// type, or a display that predates the field).
    pub fn hello_dnd(&self) -> Option<DndState> {
        if self.event_type != types::ANAMANTI_HELLO {
            return None;
        }
        self.data.get("dnd").and_then(DndState::from_value)
    }

    /// An `anamanti-dnd-update` frame (device → Core): this display's state changed.
    pub fn dnd_update(dnd: &DndState) -> Self {
        Self::with_data(types::DND_UPDATE, json!({ "dnd": dnd.to_value() }))
    }

    /// Decode an `anamanti-dnd-update` frame (`None` for another frame, or a malformed
    /// state).
    pub fn dnd_update_state(&self) -> Option<DndState> {
        if self.event_type != types::DND_UPDATE {
            return None;
        }
        self.data.get("dnd").and_then(DndState::from_value)
    }

    /// An `anamanti-dnd` device action (Core → device).
    pub fn dnd_command(cmd: DndCommand) -> Self {
        let (set, on, until_ms) = match cmd {
            DndCommand::Dnd { on, until_ms } => ("dnd", on, until_ms),
            DndCommand::Meeting { on, until_ms } => ("meeting", on, until_ms),
        };
        let mut data = json!({ "set": set, "on": on });
        if let Some(until) = until_ms {
            data["until_ms"] = json!(until);
        }
        Self::with_data(types::DND, data)
    }

    /// Decode an `anamanti-dnd` device action (`None` for another frame or an unknown
    /// `set`).
    pub fn dnd_command_of(&self) -> Option<DndCommand> {
        if self.event_type != types::DND {
            return None;
        }
        let on = self.data.get("on").and_then(Value::as_bool)?;
        let until_ms = self.data.get("until_ms").and_then(Value::as_i64);
        match self.data.get("set").and_then(Value::as_str)? {
            "dnd" => Some(DndCommand::Dnd { on, until_ms }),
            "meeting" => Some(DndCommand::Meeting { on, until_ms }),
            _ => None,
        }
    }

    /// An `anamanti-quiet-time` push (Core → device): the household quiet time ends at
    /// `until_ms`, or `None` when there is none.
    pub fn quiet_time(until_ms: Option<i64>) -> Self {
        Self::with_data(types::QUIET_TIME, json!({ "until_ms": until_ms }))
    }

    /// Decode an `anamanti-quiet-time` push: `None` for another frame, `Some(None)` for
    /// "no quiet time", `Some(Some(until_ms))` otherwise.
    pub fn quiet_time_until(&self) -> Option<Option<i64>> {
        if self.event_type != types::QUIET_TIME {
            return None;
        }
        Some(self.data.get("until_ms").and_then(Value::as_i64))
    }

    /// An `anamanti-notify` summary of held notifications ("While you were busy: N
    /// notifications"): an ordinary notify frame (so an older display shows the title and
    /// body) plus the held `items`.
    pub fn notify_summary(
        id: impl Into<String>,
        title: impl Into<String>,
        body: impl Into<String>,
        items: &[HeldItem],
    ) -> Self {
        let mut ev = Self::notify(id, "info", title, body);
        ev.data["items"] = serde_json::to_value(items).unwrap_or(Value::Null);
        ev
    }

    /// Record on a summary how many older held notifications were dropped (past the
    /// Core's per-display cap) and so aren't in its `items` — the optional `dropped`
    /// field, so a summary that couldn't be delivered goes back in the queue with its
    /// full count. A no-op on anything but `anamanti-notify`, or for 0.
    pub fn with_dropped(mut self, dropped: u32) -> Self {
        if self.event_type == types::ANAMANTI_NOTIFY && dropped > 0 {
            self.data["dropped"] = json!(dropped);
        }
        self
    }

    /// How many dropped notifications a summary stands for beyond its `items` (0 when
    /// absent).
    pub fn notify_dropped(&self) -> u32 {
        if self.event_type != types::ANAMANTI_NOTIFY {
            return 0;
        }
        self.data
            .get("dropped")
            .and_then(Value::as_u64)
            .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// The held notifications an `anamanti-notify` summary carries (empty for an
    /// ordinary notification or another frame).
    pub fn notify_items(&self) -> Vec<HeldItem> {
        if self.event_type != types::ANAMANTI_NOTIFY {
            return Vec::new();
        }
        self.data
            .get("items")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_at_honours_the_end_time() {
        assert!(!DndState::off().busy_at(0));
        assert!(DndState::on(reason::MANUAL, None).busy_at(i64::MAX));
        let s = DndState::on(reason::MEETING, Some(100));
        assert!(s.busy_at(99));
        assert!(!s.busy_at(100));
    }

    #[test]
    fn hello_carries_an_optional_dnd_and_stays_backward_compatible() {
        let plain = WyomingEvent::hello("dev", "", "Office");
        assert_eq!(plain.hello_dnd(), None, "an older display sends none");
        let s = DndState::on(reason::SLEEP_HOURS, Some(42));
        let ev = plain.clone().with_dnd(&s).with_room_mode("office");
        assert_eq!(ev.hello_dnd(), Some(s));
        assert_eq!(ev.hello_room_mode(), Some("office"));
        // Not a hello: untouched.
        let other = WyomingEvent::interrupt().with_dnd(&DndState::off());
        assert_eq!(other, WyomingEvent::interrupt());
        assert_eq!(other.hello_dnd(), None);
        // A malformed dnd field reads as absent.
        let mut bad = WyomingEvent::hello("dev", "", "x");
        bad.data["dnd"] = json!("yes");
        assert_eq!(bad.hello_dnd(), None);
        // Off serializes compactly.
        let off = WyomingEvent::hello("d", "", "n").with_dnd(&DndState::off());
        assert_eq!(off.data["dnd"], json!({ "active": false }));
    }

    #[test]
    fn dnd_update_roundtrips() {
        let s = DndState::on(reason::QUIET_TIME, Some(7));
        assert_eq!(WyomingEvent::dnd_update(&s).dnd_update_state(), Some(s));
        assert_eq!(WyomingEvent::interrupt().dnd_update_state(), None);
        // Missing fields default (an `active`-only state).
        let ev = WyomingEvent::with_data(types::DND_UPDATE, json!({ "dnd": { "active": true } }));
        assert_eq!(ev.dnd_update_state(), Some(DndState::on("", None)));
    }

    #[test]
    fn dnd_command_roundtrips() {
        for cmd in [
            DndCommand::Dnd {
                on: true,
                until_ms: Some(5),
            },
            DndCommand::Dnd {
                on: false,
                until_ms: None,
            },
            DndCommand::Meeting {
                on: true,
                until_ms: None,
            },
        ] {
            assert_eq!(WyomingEvent::dnd_command(cmd).dnd_command_of(), Some(cmd));
        }
        let unknown = WyomingEvent::with_data(types::DND, json!({ "set": "x", "on": true }));
        assert_eq!(unknown.dnd_command_of(), None);
    }

    #[test]
    fn quiet_time_roundtrips() {
        assert_eq!(
            WyomingEvent::quiet_time(Some(9)).quiet_time_until(),
            Some(Some(9))
        );
        assert_eq!(
            WyomingEvent::quiet_time(None).quiet_time_until(),
            Some(None)
        );
        assert_eq!(WyomingEvent::interrupt().quiet_time_until(), None);
    }

    #[test]
    fn summary_is_a_notify_frame_with_items() {
        let items = vec![HeldItem {
            id: "1".into(),
            priority: "info".into(),
            title: "Parcel".into(),
            body: "At the door".into(),
            at_ms: 3,
        }];
        let ev = WyomingEvent::notify_summary("s-1", "While you were busy", "Parcel", &items);
        assert_eq!(ev.event_type, types::ANAMANTI_NOTIFY);
        assert_eq!(ev.data["title"], json!("While you were busy"));
        assert_eq!(ev.notify_items(), items);
        assert!(WyomingEvent::notify("a", "info", "t", "b")
            .notify_items()
            .is_empty());
        // The dropped count rides along (absent = 0) and only on a notify frame.
        assert_eq!(ev.notify_dropped(), 0);
        assert_eq!(ev.clone().with_dropped(0).data.get("dropped"), None);
        assert_eq!(ev.with_dropped(4).notify_dropped(), 4);
        assert_eq!(
            WyomingEvent::interrupt().with_dropped(4),
            WyomingEvent::interrupt()
        );
    }
}
