//! Proactive notifications (Approach A, visual-only phase).
//!
//! The device dials a *persistent* Wyoming connection and holds it open (an
//! `ambient-hello` `role=notify` frame registers it); the orchestrator then pushes
//! `ambient-notify` frames down that connection whenever it has something to show,
//! without the device starting a voice turn. This module owns the small registry of
//! live notify channels and the enqueue API that fan-outs a [`Notification`] to
//! them.
//!
//! The socket itself is owned by the per-connection task in [`crate::server`]; the
//! registry only holds an mpsc *sender* into that task, so pushing never touches the
//! socket directly (and a dropped receiver = a disconnected device is pruned on the
//! next push). This keeps the design a clean sidecar over the existing server accept
//! loop — no reverse dialing, no device-side listener.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::dnd::DndService;
use crate::wyoming::protocol::{DndState, WyomingEvent};

/// A proactive notification to display on the device. Visual-only in this phase.
#[derive(Debug, Clone)]
pub struct Notification {
    /// Stable id (for dedup / ack / dismiss in a later phase).
    pub id: String,
    /// `"info"` | `"reminder"` | `"alert"`.
    pub priority: String,
    /// Short headline.
    pub title: String,
    /// Body text.
    pub body: String,
}

impl Notification {
    /// Render this notification as the `ambient-notify` wire frame.
    pub fn to_event(&self) -> WyomingEvent {
        WyomingEvent::notify(&self.id, &self.priority, &self.title, &self.body)
    }
}

/// A registry of live persistent push channels (one per device connection), each an
/// mpsc sender into the connection's write pump in [`crate::server`] plus per-channel
/// metadata `M`. Shared by the notify channel ([`NotificationService`]) and the
/// ambient weather push ([`crate::weather::WeatherService`]).
///
/// The registry never touches a socket: pushing is a channel send, and a channel whose
/// receiver is gone (the device disconnected) is pruned on the next
/// [`broadcast`](Self::broadcast).
pub struct ChannelRegistry<M> {
    /// conn_id → that connection's write-pump sender + metadata.
    conns: Mutex<HashMap<u64, (mpsc::UnboundedSender<WyomingEvent>, M)>>,
    /// Monotonic connection-handle allocator.
    next_conn: AtomicU64,
}

impl<M> Default for ChannelRegistry<M> {
    fn default() -> Self {
        Self {
            conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(0),
        }
    }
}

impl<M> ChannelRegistry<M> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a newly-opened channel carrying `meta`. `initial` (if any) is queued
    /// before the channel becomes visible to [`broadcast`](Self::broadcast), so it is
    /// always the first frame the device sees. Returns the connection handle (for
    /// [`deregister`](Self::deregister)) and the receiver the connection task drains.
    pub fn register(
        &self,
        meta: M,
        initial: Option<WyomingEvent>,
    ) -> (u64, mpsc::UnboundedReceiver<WyomingEvent>) {
        self.register_with(meta, initial)
    }

    /// [`register`](Self::register) with any number of initial frames, queued in order
    /// before the channel becomes visible to [`broadcast`](Self::broadcast) (e.g. the
    /// ambient channel's last weather report *and* last agenda).
    pub fn register_with(
        &self,
        meta: M,
        initial: impl IntoIterator<Item = WyomingEvent>,
    ) -> (u64, mpsc::UnboundedReceiver<WyomingEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        for ev in initial {
            let _ = tx.send(ev);
        }
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        self.conns.lock().unwrap().insert(conn_id, (tx, meta));
        (conn_id, rx)
    }

    /// Drop a channel (its task is ending / the device closed).
    pub fn deregister(&self, conn_id: u64) {
        self.conns.lock().unwrap().remove(&conn_id);
    }

    /// How many channels are currently registered.
    pub fn len(&self) -> usize {
        self.conns.lock().unwrap().len()
    }

    /// Whether no channel is registered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Send `event` to every channel, pruning the dead ones. Returns how many channels
    /// it was delivered to.
    pub fn broadcast(&self, event: &WyomingEvent) -> usize {
        self.broadcast_with(|_| event.clone())
    }

    /// Send each channel the event `f` builds from that channel's metadata (a
    /// per-device push, e.g. each display's own music widget style), pruning the dead
    /// ones. Returns how many channels it was delivered to.
    pub fn broadcast_with(&self, f: impl Fn(&M) -> WyomingEvent) -> usize {
        let mut conns = self.conns.lock().unwrap();
        let mut delivered = 0usize;
        conns.retain(|_, (tx, meta)| match tx.send(f(meta)) {
            Ok(()) => {
                delivered += 1;
                true
            }
            Err(_) => false, // receiver gone — prune this channel
        });
        delivered
    }

    /// Send `event` to every channel whose metadata matches `pick`, pruning dead
    /// channels along the way. Returns how many channels it was delivered to.
    pub fn send_where(&self, pick: impl Fn(&M) -> bool, event: &WyomingEvent) -> usize {
        let mut conns = self.conns.lock().unwrap();
        let mut delivered = 0usize;
        conns.retain(|_, (tx, meta)| {
            if !pick(meta) {
                return !tx.is_closed();
            }
            match tx.send(event.clone()) {
                Ok(()) => {
                    delivered += 1;
                    true
                }
                Err(_) => false,
            }
        });
        delivered
    }

    /// Map every registered channel's metadata through `f` (unordered).
    pub fn list<T>(&self, f: impl Fn(&M) -> T) -> Vec<T> {
        self.conns
            .lock()
            .unwrap()
            .values()
            .map(|(_, meta)| f(meta))
            .collect()
    }
}

/// A connected display's identity, for the config page's "Connected devices" list.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ConnectedDevice {
    /// The stable `device_id` the display announced (MAC-derived, e.g.
    /// `anamanti-140ac5942aca`).
    pub device_id: String,
    /// The human-friendly name the display announced (may be empty).
    pub name: String,
    /// The display's **room mode** (`"kitchen"` / `"office"` / `"bedroom"`) from the
    /// optional `room_mode` field of its notify `anamanti-hello`; empty for a display
    /// that predates the field. Lets Core features pick a room's display (e.g. the
    /// bedroom display for an alarm).
    pub room_mode: String,
}

/// Registry of connected notify channels. Cheap to share behind an `Arc`; construct
/// once at boot and hand a clone to both the device-facing server (which registers
/// live channels) and the config page (which enqueues test notifications). Each
/// channel remembers the identity the device announced in its `anamanti-hello` frame,
/// so the config page can list which displays are connected.
///
/// Routing honours each display's **do-not-disturb** ([`crate::dnd`], issue #213): a
/// non-`alert` push for a display in DND is held (saved to disk) and delivered as one
/// "While you were busy" summary when the display leaves DND.
#[derive(Default)]
pub struct NotificationService {
    channels: ChannelRegistry<ConnectedDevice>,
    /// Monotonic per-process notification sequence (for id minting).
    seq: AtomicU64,
    /// Each display's do-not-disturb state, the hold queue and the household quiet time.
    dnd: Arc<DndService>,
    /// Serializes routing against do-not-disturb changes: a push's busy check, hold and
    /// send, a display's report and the summary it releases. Without it a notification
    /// held just as its display leaves DND would miss that summary and sit in the queue,
    /// and one sent just as a display reports DND would show anyway. Never held across
    /// an `await`; taken before the DND and channel locks, never after.
    route: Mutex<()>,
}

/// What [`NotificationService::notify`] did with a notification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct NotifyOutcome {
    /// Channels it was shown on now.
    pub delivered: usize,
    /// Displays it is waiting for (in do-not-disturb).
    pub held: usize,
}

impl NotificationService {
    pub fn new() -> Self {
        Self::default()
    }

    /// A service routing through `dnd` (the Core's one [`DndService`], shared with the
    /// voice tools through the settings).
    pub fn with_dnd(dnd: Arc<DndService>) -> Self {
        Self {
            dnd,
            ..Self::default()
        }
    }

    /// The do-not-disturb record this service routes through.
    pub fn dnd(&self) -> &Arc<DndService> {
        &self.dnd
    }

    /// Register a newly-opened notify channel. Returns a connection handle (used to
    /// [`deregister`](Self::deregister) on close) and the receiver the connection
    /// task drains to write pushes out to the device.
    pub fn register(
        &self,
        device_id: &str,
        name: &str,
    ) -> (u64, mpsc::UnboundedReceiver<WyomingEvent>) {
        self.register_in_room(device_id, name, "")
    }

    /// [`register`](Self::register), also recording the display's announced room mode
    /// (empty = not announced).
    pub fn register_in_room(
        &self,
        device_id: &str,
        name: &str,
        room_mode: &str,
    ) -> (u64, mpsc::UnboundedReceiver<WyomingEvent>) {
        self.channels.register(
            ConnectedDevice {
                device_id: device_id.to_string(),
                name: name.to_string(),
                room_mode: room_mode.trim().to_ascii_lowercase(),
            },
            None,
        )
    }

    /// Register a display's notify channel from its `anamanti-hello`: its identity,
    /// room mode and do-not-disturb state (`None` = an older display that doesn't report
    /// one). The channel is sent the household quiet time first; then, if the display
    /// isn't in DND, anything held for it as one summary.
    pub fn register_display(
        &self,
        device_id: &str,
        name: &str,
        room_mode: &str,
        dnd: Option<DndState>,
    ) -> (u64, mpsc::UnboundedReceiver<WyomingEvent>) {
        let _route = self.route.lock().unwrap();
        let now = crate::clock::now_millis() as i64;
        let free = match dnd {
            Some(state) => self.dnd.report(device_id, name, state, now),
            None => {
                self.dnd.report_unaware(device_id, name);
                true
            }
        };
        let registered = self.channels.register(
            ConnectedDevice {
                device_id: device_id.to_string(),
                name: name.to_string(),
                room_mode: room_mode.trim().to_ascii_lowercase(),
            },
            Some(self.dnd.quiet_frame(now)),
        );
        if free {
            self.deliver_held_locked(device_id);
        }
        registered
    }

    /// A display reported a new do-not-disturb state (`anamanti-dnd-update`). When it
    /// has left DND, anything held for it is delivered as one summary.
    pub fn update_dnd(&self, device_id: &str, state: DndState) {
        let _route = self.route.lock().unwrap();
        let now = crate::clock::now_millis() as i64;
        if self.dnd.report(device_id, "", state, now) {
            self.deliver_held_locked(device_id);
        }
    }

    /// Send display `device_id` everything held for it as one "While you were busy"
    /// summary. If no channel of that display takes it, the items go back in the queue.
    /// Returns whether a summary was delivered.
    pub fn deliver_held(&self, device_id: &str) -> bool {
        let _route = self.route.lock().unwrap();
        self.deliver_held_locked(device_id)
    }

    /// [`deliver_held`](Self::deliver_held) if display `device_id` isn't in DND now — for
    /// a moment DND may have ended without the display saying so (the household quiet
    /// time running out or ended on the Core).
    pub fn deliver_held_if_free(&self, device_id: &str) -> bool {
        let _route = self.route.lock().unwrap();
        let now = crate::clock::now_millis() as i64;
        !self.dnd.is_busy(device_id, now) && self.deliver_held_locked(device_id)
    }

    /// A frame for display `device_id` that never made it out (its socket write failed,
    /// or the connection closed with it still queued). A "While you were busy" summary
    /// goes back in the hold queue — and straight out again on another live channel of
    /// that display, if there is one — so a dropped connection never loses what was
    /// held. Anything else is dropped. Returns whether it was requeued.
    pub fn requeue_undelivered(&self, device_id: &str, frame: &WyomingEvent) -> bool {
        let items = frame.notify_items();
        let dropped = frame.notify_dropped();
        if device_id.is_empty() || (items.is_empty() && dropped == 0) {
            return false;
        }
        let _route = self.route.lock().unwrap();
        log::info!(
            "summary of {} held notification(s) for {device_id:?} not delivered: requeued",
            items.len() + dropped as usize
        );
        self.dnd.restore_items(device_id, items, dropped);
        let now = crate::clock::now_millis() as i64;
        if !self.dnd.is_busy(device_id, now) {
            self.deliver_held_locked(device_id);
        }
        true
    }

    /// [`deliver_held`](Self::deliver_held) with the routing lock already held.
    fn deliver_held_locked(&self, device_id: &str) -> bool {
        if device_id.is_empty() {
            return false;
        }
        let Some(summary) = self.dnd.take_summary(device_id, &self.new_id()) else {
            return false;
        };
        let sent = self
            .channels
            .send_where(|d| d.device_id == device_id, &summary.frame);
        if sent == 0 {
            self.dnd.restore(device_id, summary);
            return false;
        }
        log::info!(
            "delivered {} held notification(s) to {device_id:?}",
            summary.items.len() + summary.dropped as usize
        );
        true
    }

    /// The connected displays whose room mode is `room_mode` (case-insensitive), in
    /// [`connected_devices`](Self::connected_devices) order — e.g. `"bedroom"` to find
    /// where a wake-up alarm should ring.
    pub fn devices_in_room(&self, room_mode: &str) -> Vec<ConnectedDevice> {
        let want = room_mode.trim().to_ascii_lowercase();
        self.connected_devices()
            .into_iter()
            .filter(|d| d.room_mode == want)
            .collect()
    }

    /// Drop a channel from the registry (its task is ending / the device closed).
    pub fn deregister(&self, conn_id: u64) {
        self.channels.deregister(conn_id);
    }

    /// How many notify channels are currently connected.
    pub fn connected(&self) -> usize {
        self.channels.len()
    }

    /// The identities (device_id + name) of every connected display, de-duplicated by
    /// `device_id` and sorted by name then id — for the config page's device list. A
    /// device holds one notify channel, so this is the canonical "who's connected" view.
    pub fn connected_devices(&self) -> Vec<ConnectedDevice> {
        let mut seen = std::collections::BTreeMap::new();
        for dev in self.channels.list(ConnectedDevice::clone) {
            seen.entry(dev.device_id.clone()).or_insert(dev);
        }
        let mut out: Vec<ConnectedDevice> = seen.into_values().collect();
        out.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        out
    }

    /// Push `note` to every connected display, display by display: one in
    /// do-not-disturb holds it (unless it is an `alert`, which always gets through); one
    /// that isn't is first sent anything still held for it, then the note. Dead channels
    /// are pruned.
    pub fn notify(&self, note: &Notification) -> NotifyOutcome {
        let _route = self.route.lock().unwrap();
        let now = crate::clock::now_millis() as i64;
        let event = note.to_event();
        let mut ids: Vec<String> = self.channels.list(|d| d.device_id.clone());
        ids.sort();
        ids.dedup();
        let mut out = NotifyOutcome::default();
        for id in ids {
            let busy = !id.is_empty() && self.dnd.is_busy(&id, now);
            if busy && self.dnd.should_hold(&id, note, now) {
                self.dnd.hold(&id, note, now);
                out.held += 1;
                continue;
            }
            // An alert reaches a busy display on its own; held ones wait for DND to end.
            if !busy {
                self.deliver_held_locked(&id);
            }
            out.delivered += self.channels.send_where(|d| d.device_id == id, &event);
        }
        out
    }

    /// Mint a unique notification id: milliseconds since the epoch plus a
    /// process-local sequence, so ids are unique even within the same millisecond.
    pub fn new_id(&self) -> String {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("{ms}-{n}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wyoming::protocol::types;

    fn note() -> Notification {
        Notification {
            id: "1-0".into(),
            priority: "info".into(),
            title: "Hi".into(),
            body: "there".into(),
        }
    }

    #[test]
    fn delivers_to_registered_channels_and_prunes_dead_ones() {
        let svc = NotificationService::new();
        assert_eq!(svc.connected(), 0);
        assert_eq!(svc.notify(&note()).delivered, 0); // nobody connected

        let (id_a, mut rx_a) = svc.register("dev-a", "Kitchen");
        let (_id_b, rx_b) = svc.register("dev-b", "Bedroom");
        assert_eq!(svc.connected(), 2);

        // The connected-devices list reports both identities, sorted by name.
        assert_eq!(
            svc.connected_devices(),
            vec![
                ConnectedDevice {
                    device_id: "dev-b".into(),
                    name: "Bedroom".into(),
                    ..Default::default()
                },
                ConnectedDevice {
                    device_id: "dev-a".into(),
                    name: "Kitchen".into(),
                    ..Default::default()
                },
            ]
        );

        // Drop one receiver → it is pruned on the next push, and only the live one
        // receives the frame.
        drop(rx_b);
        assert_eq!(svc.notify(&note()).delivered, 1);
        assert_eq!(svc.connected(), 1);

        let got = rx_a.try_recv().expect("live channel received the push");
        assert_eq!(got.event_type, types::ANAMANTI_NOTIFY);
        assert_eq!(got.data["title"], serde_json::json!("Hi"));

        svc.deregister(id_a);
        assert_eq!(svc.connected(), 0);
        assert!(svc.connected_devices().is_empty());
    }

    #[test]
    fn registry_queues_the_initial_frame_first_and_lists_metadata() {
        let reg: ChannelRegistry<&'static str> = ChannelRegistry::new();
        let (_id, mut rx) = reg.register("kitchen", Some(note().to_event()));
        assert_eq!(reg.broadcast(&WyomingEvent::audio_stop(0)), 1);
        assert_eq!(rx.try_recv().unwrap().event_type, types::ANAMANTI_NOTIFY);
        assert_eq!(rx.try_recv().unwrap().event_type, types::AUDIO_STOP);
        assert_eq!(reg.list(|m| m.to_string()), vec!["kitchen".to_string()]);
        drop(rx);
        assert_eq!(reg.broadcast(&WyomingEvent::audio_stop(0)), 0);
        assert!(reg.is_empty(), "dead channel pruned on broadcast");
    }

    #[test]
    fn records_room_mode_and_finds_a_rooms_displays() {
        let svc = NotificationService::new();
        let (_k, _rk) = svc.register("dev-k", "Kitchen");
        let (_b, _rb) = svc.register_in_room("dev-b", "Main bedroom", " Bedroom ");
        let (_o, _ro) = svc.register_in_room("dev-o", "Study", "office");
        let bedroom = svc.devices_in_room("bedroom");
        assert_eq!(bedroom.len(), 1);
        assert_eq!(bedroom[0].device_id, "dev-b");
        assert_eq!(bedroom[0].room_mode, "bedroom");
        // A display that predates the field reports no room.
        let kitchen = svc
            .connected_devices()
            .into_iter()
            .find(|d| d.device_id == "dev-k")
            .unwrap();
        assert_eq!(kitchen.room_mode, "");
        assert!(svc.devices_in_room("kitchen").is_empty());
    }

    #[test]
    fn registry_queues_several_initial_frames_in_order() {
        let reg: ChannelRegistry<()> = ChannelRegistry::new();
        let (_id, mut rx) = reg.register_with((), [note().to_event(), WyomingEvent::agenda(None)]);
        assert_eq!(rx.try_recv().unwrap().event_type, types::ANAMANTI_NOTIFY);
        assert_eq!(rx.try_recv().unwrap().event_type, types::ANAMANTI_AGENDA);
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<WyomingEvent>) -> Vec<WyomingEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn titled(id: &str, priority: &str) -> Notification {
        Notification {
            id: id.into(),
            priority: priority.into(),
            title: format!("T{id}"),
            body: String::new(),
        }
    }

    #[test]
    fn a_new_channel_gets_the_quiet_time_first() {
        let svc = NotificationService::new();
        let (_id, mut rx) = svc.register_display("dev", "Office", "office", None);
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].quiet_time_until(), Some(None));
    }

    #[test]
    fn holds_for_a_display_in_dnd_and_delivers_a_summary_when_it_ends() {
        use crate::wyoming::protocol::dnd::reason;
        let svc = NotificationService::new();
        let (_o, mut office) = svc.register_display(
            "dev-o",
            "Office",
            "office",
            Some(DndState::on(reason::MEETING, None)),
        );
        let (_k, mut kitchen) = svc.register_display("dev-k", "Kitchen", "kitchen", None);
        drain(&mut office);
        drain(&mut kitchen);

        // An info push: the kitchen shows it, the office holds it.
        let out = svc.notify(&titled("1", "info"));
        assert_eq!(
            out,
            NotifyOutcome {
                delivered: 1,
                held: 1
            }
        );
        assert!(drain(&mut office).is_empty(), "nothing shows while in DND");
        assert_eq!(drain(&mut kitchen).len(), 1);

        // An alert always gets through.
        let out = svc.notify(&titled("2", "alert"));
        assert_eq!(
            out,
            NotifyOutcome {
                delivered: 2,
                held: 0
            }
        );
        let got = drain(&mut office);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data["priority"], "alert");
        drain(&mut kitchen);

        svc.notify(&titled("3", "reminder"));
        drain(&mut kitchen);
        assert_eq!(svc.dnd().held_count("dev-o"), 2);

        // Still busy: an update that stays in DND delivers nothing.
        svc.update_dnd("dev-o", DndState::on(reason::MEETING, None));
        assert!(drain(&mut office).is_empty());

        // DND ends: one summary with both held items, oldest first.
        svc.update_dnd("dev-o", DndState::off());
        let got = drain(&mut office);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data["title"], "While you were busy: 2 notifications");
        let ids: Vec<_> = got[0].notify_items().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["1", "3"]);
        assert_eq!(svc.dnd().held_count("dev-o"), 0);
        assert!(
            drain(&mut kitchen).is_empty(),
            "only the office gets its summary"
        );

        // Next push shows at once.
        assert_eq!(svc.notify(&titled("4", "info")).delivered, 2);
    }

    #[test]
    fn a_summary_nobody_receives_stays_queued_for_the_next_connection() {
        use crate::wyoming::protocol::dnd::reason;
        let svc = NotificationService::new();
        let (id, rx) = svc.register_display(
            "dev",
            "Office",
            "",
            Some(DndState::on(reason::MANUAL, None)),
        );
        svc.notify(&titled("1", "info"));
        drop(rx);
        svc.deregister(id);
        // DND ends while the display is away: the summary has nowhere to go.
        svc.update_dnd("dev", DndState::off());
        assert_eq!(svc.dnd().held_count("dev"), 1);
        // It reconnects out of DND: quiet time first, then the summary.
        let (_id, mut rx) = svc.register_display("dev", "Office", "", Some(DndState::off()));
        let got = drain(&mut rx);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].event_type, types::QUIET_TIME);
        assert_eq!(got[1].notify_items().len(), 1);
    }

    #[test]
    fn an_undelivered_summary_is_requeued_and_redelivered() {
        use crate::wyoming::protocol::dnd::reason;
        let svc = NotificationService::new();
        let (id, mut rx) = svc.register_display(
            "dev",
            "Office",
            "",
            Some(DndState::on(reason::MANUAL, None)),
        );
        svc.notify(&titled("1", "info"));
        svc.notify(&titled("2", "info"));
        svc.update_dnd("dev", DndState::off());
        let summary = drain(&mut rx).pop().expect("summary");
        assert_eq!(summary.notify_items().len(), 2);
        assert_eq!(svc.dnd().held_count("dev"), 0);
        // Its socket write failed: the connection closes and the summary goes back.
        svc.deregister(id);
        assert!(svc.requeue_undelivered("dev", &summary));
        assert_eq!(svc.dnd().held_count("dev"), 2);
        // An ordinary banner isn't requeued.
        assert!(!svc.requeue_undelivered("dev", &titled("3", "info").to_event()));
        // The next connection gets it.
        let (_id, mut rx) = svc.register_display("dev", "Office", "", Some(DndState::off()));
        let got = drain(&mut rx);
        assert_eq!(got.last().unwrap().notify_items().len(), 2);
        // With another live channel, a requeued summary goes straight out on it.
        assert!(svc.requeue_undelivered("dev", got.last().unwrap()));
        assert_eq!(drain(&mut rx).len(), 1);
        assert_eq!(svc.dnd().held_count("dev"), 0);
    }

    #[test]
    fn quiet_time_holds_at_once_and_releases_when_it_ends() {
        let svc = NotificationService::new();
        let (_n, mut newer) = svc.register_display("new", "Office", "", Some(DndState::off()));
        let (_o, mut older) = svc.register_display("old", "Kitchen", "", None);
        drain(&mut newer);
        drain(&mut older);
        let now = crate::clock::now_millis() as i64;
        svc.dnd().set_quiet_time(Some(30), now);
        // Before the newer display has answered with its own update: held there; the
        // older display, which knows nothing of quiet time, shows it as before.
        let out = svc.notify(&titled("1", "info"));
        assert_eq!(
            out,
            NotifyOutcome {
                delivered: 1,
                held: 1
            }
        );
        assert!(drain(&mut newer).is_empty());
        // Nothing released while it lasts, even if the display says it is free.
        assert!(!svc.deliver_held_if_free("new"));
        svc.update_dnd("new", DndState::off());
        assert!(drain(&mut newer).is_empty());
        // Ended on the Core: the summary goes out.
        svc.dnd().set_quiet_time(None, now);
        assert!(svc.deliver_held_if_free("new"));
        assert_eq!(drain(&mut newer)[0].notify_items().len(), 1);
    }

    #[test]
    fn a_push_racing_the_end_of_dnd_is_never_stranded() {
        use crate::wyoming::protocol::dnd::reason;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        // A push waits for a DND change in progress (and the reverse): routing is one
        // critical section, so a push can't be held after the summary was taken.
        let svc = Arc::new(NotificationService::new());
        let (_id, mut rx) = svc.register_display(
            "dev",
            "Office",
            "",
            Some(DndState::on(reason::MANUAL, None)),
        );
        let done = Arc::new(AtomicBool::new(false));
        let pusher = {
            let route = svc.route.lock().unwrap();
            let (svc2, done2) = (svc.clone(), done.clone());
            let pusher = std::thread::spawn(move || {
                svc2.notify(&titled("1", "info"));
                done2.store(true, Ordering::SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!done.load(Ordering::SeqCst), "the push waited");
            // (Here a DND change would run in full: report, summary, send.)
            assert_eq!(svc.dnd().held_count("dev"), 0);
            drop(route);
            pusher
        };
        pusher.join().unwrap();
        assert_eq!(svc.dnd().held_count("dev"), 1);
        svc.update_dnd("dev", DndState::off());
        assert_eq!(drain(&mut rx).last().unwrap().notify_items().len(), 1);

        // Toggle DND on and off while another thread pushes: every push reaches the
        // display (on its own or inside a summary) and nothing is left in the queue.
        for round in 0..5 {
            let svc = Arc::new(NotificationService::new());
            let (_id, mut rx) = svc.register_display(
                "dev",
                "Office",
                "",
                Some(DndState::on(reason::MANUAL, None)),
            );
            let pusher = {
                let svc = svc.clone();
                std::thread::spawn(move || {
                    for i in 0..200 {
                        svc.notify(&titled(&format!("{round}-{i}"), "info"));
                    }
                })
            };
            for _ in 0..200 {
                svc.update_dnd("dev", DndState::off());
                {
                    // Out of DND, nothing may be waiting: a push that saw it busy has
                    // either been held and released with the summary, or not held.
                    let _route = svc.route.lock().unwrap();
                    assert_eq!(svc.dnd().held_count("dev"), 0, "round {round}");
                }
                svc.update_dnd("dev", DndState::on(reason::MANUAL, None));
            }
            pusher.join().unwrap();
            svc.update_dnd("dev", DndState::off());
            assert_eq!(svc.dnd().held_count("dev"), 0, "round {round}");
            // Each push arrived once: on its own, inside a summary, or counted in a
            // summary's `dropped` (past the per-display cap).
            let mut arrived = 0;
            for frame in drain(&mut rx) {
                let items = frame.notify_items();
                let dropped = frame.notify_dropped() as usize;
                if items.is_empty() && dropped == 0 {
                    arrived += usize::from(frame.event_type == types::ANAMANTI_NOTIFY);
                } else {
                    arrived += items.len() + dropped;
                }
            }
            assert_eq!(arrived, 200, "round {round}");
        }
    }

    #[test]
    fn a_dnd_that_ran_out_delivers_on_the_next_push() {
        let svc = NotificationService::new();
        let (_id, mut rx) = svc.register_display(
            "dev",
            "Office",
            "",
            // Ended a moment ago, and the display hasn't said so yet.
            Some(DndState::on(
                "manual",
                Some(crate::clock::now_millis() as i64 + 60_000),
            )),
        );
        drain(&mut rx);
        svc.notify(&titled("1", "info"));
        assert!(drain(&mut rx).is_empty());
        svc.update_dnd("dev", DndState::on("manual", Some(1)));
        // `update_dnd` saw it over and delivered at once.
        let got = drain(&mut rx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].notify_items().len(), 1);
    }

    #[test]
    fn displays_without_an_id_are_never_held_for() {
        let svc = NotificationService::new();
        let (_id, mut rx) = svc.register_display("", "", "", None);
        drain(&mut rx);
        assert_eq!(svc.notify(&titled("1", "info")).delivered, 1);
    }

    #[test]
    fn ids_are_unique() {
        let svc = NotificationService::new();
        let a = svc.new_id();
        let b = svc.new_id();
        assert_ne!(a, b);
    }
}
