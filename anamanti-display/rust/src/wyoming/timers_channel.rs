//! Persistent timers channel (`role=timers`, `plans/TimersPlan.md`): the Core owns every
//! timer and alarm and sends the household lists (`anamanti-timers`, `anamanti-alarms`)
//! on connect and on every change; this display sends its "Cancel timer" dismissals and
//! its alarm snoozes/stops back up (`anamanti-timer-dismiss`, `anamanti-alarm-actions`,
//! [`Outbound`]s resent after every reconnect until the Core confirms them). The
//! connection, registration and reconnect logic is the shared [`super::push_channel`]
//! driver; this module only picks the lists out.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use super::discovery::EndpointCache;
use super::protocol::{SharedAlarm, SharedTimer, WyomingEvent};
use super::push_channel::{self, Channel, Outbound};

/// One list the Core pushed on the timers channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimersPush {
    Timers(Vec<SharedTimer>),
    Alarms(Vec<SharedAlarm>),
}

/// The household timer or alarm list from an `anamanti-timers` / `anamanti-alarms`
/// frame, or `None` for any other.
pub fn decode(ev: &WyomingEvent) -> Option<TimersPush> {
    ev.shared_timers()
        .map(TimersPush::Timers)
        .or_else(|| ev.shared_alarms().map(TimersPush::Alarms))
}

/// Run the timers channel until `running` is cleared or the consumer goes away. Each
/// list is handed to `on_list`; the `reports` (dismissals, alarm actions) are kept
/// current up the same socket.
#[allow(clippy::too_many_arguments)]
pub async fn run<F>(
    cache: &EndpointCache,
    discovery_timeout: Duration,
    orchestrator_key: Option<String>,
    device_id: String,
    device_name: String,
    running: Arc<AtomicBool>,
    reports: Vec<Outbound>,
    on_list: F,
) where
    F: FnMut(TimersPush) -> bool,
{
    let channel = Channel {
        label: "timers",
        hello: WyomingEvent::hello_timers(device_id, "", device_name),
        stamp_hello: None,
        outbound: Some(Outbound::merge(reports)),
    };
    push_channel::run(
        cache,
        discovery_timeout,
        orchestrator_key,
        channel,
        running,
        decode,
        on_list,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_out_the_timer_list() {
        assert_eq!(
            decode(&WyomingEvent::timers(&[])),
            Some(TimersPush::Timers(vec![]))
        );
        assert_eq!(
            decode(&WyomingEvent::alarms(&[])),
            Some(TimersPush::Alarms(vec![]))
        );
        assert_eq!(decode(&WyomingEvent::notify("1", "info", "Hi", "")), None);
    }
}
