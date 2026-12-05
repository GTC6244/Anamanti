//! Persistent timers channel (`role=timers`, `plans/TimersPlan.md`): the Core owns every
//! timer and sends the household list (`anamanti-timers`) on connect and on every
//! change; this display sends its "Cancel timer" dismissals back up
//! (`anamanti-timer-dismiss`, an [`Outbound`] resent after every reconnect until the
//! Core confirms them). The connection, registration and reconnect logic is the shared
//! [`super::push_channel`] driver; this module only picks the list out.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use super::discovery::EndpointCache;
use super::protocol::{SharedTimer, WyomingEvent};
use super::push_channel::{self, Channel, Outbound};

/// The household timer list from an `anamanti-timers` frame, or `None` for any other.
pub fn decode(ev: &WyomingEvent) -> Option<Vec<SharedTimer>> {
    ev.shared_timers()
}

/// Run the timers channel until `running` is cleared or the consumer goes away. Each
/// list is handed to `on_list`; `dismissals` is kept current up the same socket.
#[allow(clippy::too_many_arguments)]
pub async fn run<F>(
    cache: &EndpointCache,
    discovery_timeout: Duration,
    orchestrator_key: Option<String>,
    device_id: String,
    device_name: String,
    running: Arc<AtomicBool>,
    dismissals: Outbound,
    on_list: F,
) where
    F: FnMut(Vec<SharedTimer>) -> bool,
{
    let channel = Channel {
        label: "timers",
        hello: WyomingEvent::hello_timers(device_id, "", device_name),
        outbound: Some(dismissals),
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
        assert_eq!(decode(&WyomingEvent::timers(&[])), Some(vec![]));
        assert_eq!(decode(&WyomingEvent::notify("1", "info", "Hi", "")), None);
    }
}
