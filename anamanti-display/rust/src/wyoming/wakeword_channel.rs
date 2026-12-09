//! Persistent custom wake-word channel (`role=wakeword`): the household's chosen
//! wake word (`anamanti-wakeword-active`, sent on connect and on every change) and
//! training progress (`anamanti-wakeword-progress`). The connection, registration
//! and reconnect logic is the shared [`super::push_channel`] driver; this module only
//! picks those two frames out and hands their JSON on.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use super::discovery::EndpointCache;
use super::protocol::{types, WyomingEvent};
use super::push_channel::{self, Channel};

/// One push: which frame (`"active"` or `"progress"`) and its data as JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeWordUpdate {
    pub kind: &'static str,
    pub json: String,
}

pub fn decode(ev: &WyomingEvent) -> Option<WakeWordUpdate> {
    let kind = match ev.event_type.as_str() {
        types::WAKEWORD_ACTIVE => "active",
        types::WAKEWORD_PROGRESS => "progress",
        _ => return None,
    };
    Some(WakeWordUpdate {
        kind,
        json: ev.data.to_string(),
    })
}

/// Run the wake-word channel until `running` is cleared or the consumer goes away.
pub async fn run<F>(
    cache: &EndpointCache,
    discovery_timeout: Duration,
    orchestrator_key: Option<String>,
    device_id: String,
    device_name: String,
    running: Arc<AtomicBool>,
    on_update: F,
) where
    F: FnMut(WakeWordUpdate) -> bool,
{
    let channel = Channel {
        label: "wakeword",
        hello: WyomingEvent::hello_wakeword(device_id, "", device_name),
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
        on_update,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn picks_out_the_wake_word_frames() {
        let active = WyomingEvent::with_data(
            types::WAKEWORD_ACTIVE,
            json!({ "id": "okay_brutus-1", "version": 2 }),
        );
        let u = decode(&active).unwrap();
        assert_eq!(u.kind, "active");
        assert!(u.json.contains("okay_brutus-1"));
        let progress =
            WyomingEvent::with_data(types::WAKEWORD_PROGRESS, json!({ "progress": 0.5 }));
        assert_eq!(decode(&progress).unwrap().kind, "progress");
        assert_eq!(decode(&WyomingEvent::interrupt()), None);
    }
}
