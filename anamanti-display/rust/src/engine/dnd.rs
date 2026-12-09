//! This display's **Do Not Disturb** state, as the engine needs it (issue #213).
//!
//! Flutter works out the state (its manual setting, sleep hours, a meeting and the
//! household quiet time, combined in `lib/src/engine/dnd.dart`) and hands it here with
//! [`set`] whenever it changes. The engine uses it in two places:
//!
//! * the notify channel stamps it on its `anamanti-hello` (so the Core never routes a
//!   banner to a fresh connection before it knows) and sends `anamanti-dnd-update` on
//!   every change ([`outbound`]); the Core then holds banners while DND is on;
//! * a ringing timer still rings its bell, but skips the spoken "Time's up" while DND is
//!   on ([`speaks_announcements`]).
//!
//! Survives engine restarts (process-wide); not in DND until Flutter says otherwise.

use std::sync::{Mutex, OnceLock};

use tokio::sync::watch;

use crate::wyoming::protocol::{DndState, WyomingEvent};
use crate::wyoming::push_channel::Outbound;

fn state() -> &'static Mutex<DndState> {
    static STATE: OnceLock<Mutex<DndState>> = OnceLock::new();
    STATE.get_or_init(Default::default)
}

fn changes() -> &'static watch::Sender<()> {
    static CHANGES: OnceLock<watch::Sender<()>> = OnceLock::new();
    CHANGES.get_or_init(|| watch::channel(()).0)
}

/// Record this display's state; the Core hears about a change at once. A repeat of the
/// current state changes nothing.
pub fn set(next: DndState) {
    {
        let mut cur = state().lock().unwrap();
        if *cur == next {
            return;
        }
        log::info!(
            "do not disturb: {} ({}, until {:?})",
            if next.active { "on" } else { "off" },
            next.reason,
            next.until_ms
        );
        *cur = next;
    }
    changes().send_replace(());
}

/// This display's state as last set.
pub fn current() -> DndState {
    state().lock().unwrap().clone()
}

/// Whether timers may speak their "Time's up" now: not while in DND (the bell still
/// rings — the timer was set on purpose).
pub fn speaks_announcements(dnd: &DndState, now_ms: i64) -> bool {
    !dnd.busy_at(now_ms)
}

/// The notify `anamanti-hello` with this display's current state on it.
pub fn stamp_hello(hello: WyomingEvent) -> WyomingEvent {
    hello.with_dnd(&current())
}

/// The notify channel's outbound report: `anamanti-dnd-update`, sent after every
/// (re)connect and on each change.
pub fn outbound() -> Outbound {
    Outbound {
        changes: changes().subscribe(),
        frames: Box::new(|| vec![WyomingEvent::dnd_update(&current())]),
    }
}

/// The wall clock in epoch ms.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wyoming::protocol::dnd::reason;

    #[test]
    fn timers_skip_the_spoken_announcement_only_while_in_dnd() {
        assert!(speaks_announcements(&DndState::off(), 0));
        let meeting = DndState::on(reason::MEETING, Some(1_000));
        assert!(!speaks_announcements(&meeting, 999));
        assert!(speaks_announcements(&meeting, 1_000), "over");
        assert!(!speaks_announcements(
            &DndState::on(reason::MANUAL, None),
            i64::MAX
        ));
    }

    #[test]
    fn set_stamps_the_hello_and_signals_a_change_once() {
        let mut rx = outbound().changes;
        rx.borrow_and_update();
        let on = DndState::on(reason::SLEEP_HOURS, Some(5));
        set(on.clone());
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        set(on.clone());
        assert!(!rx.has_changed().unwrap(), "a repeat changes nothing");
        assert_eq!(
            stamp_hello(WyomingEvent::hello("d", "", "n")).hello_dnd(),
            Some(on.clone())
        );
        let frames = (outbound().frames)();
        assert_eq!(frames[0].dnd_update_state(), Some(on));
        set(DndState::off());
        assert_eq!(current(), DndState::off());
    }
}
