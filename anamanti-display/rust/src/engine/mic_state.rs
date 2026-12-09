//! Whether Android has cut the microphone, and presses of the hardware Mute button
//! (issue #206).
//!
//! Three OS-side signals arrive from Kotlin as wake-trace event codes
//! (`MicBridge.nativeTraceEvent`, see `wake_trace::event_name`):
//!
//! - `12` `mic_silenced`: Android silenced this app's `AudioRecord` (it keeps running
//!   but delivers zeros). `value` 1/0.
//! - `14` `mic_muted`: the system microphone mute (`AudioManager.isMicrophoneMute`)
//!   changed — on stock Android the `KEYCODE_MUTE` key toggles it inside the window
//!   manager, so this is how a hardware Mute button usually shows up. `value` 1/0.
//! - `13` `mute_key`: the app itself received a `KEYCODE_MUTE` press (some builds pass
//!   the key through instead of muting the mic). `value` = the key code.
//!
//! The JNI handler records them here (lock-free atomics); the engine loop polls a
//! [`MicWatch`] each pass and turns changes into `MicMuted` / `MuteButton` events for
//! the UI, which shows the mic-off state and switches the wake word off.
//!
//! **Echo Show 8 (crown) hardware spike, 2026-12-09.** The top Mute button is not an
//! Android key at all: it belongs to Amazon's `amazon-gating` driver, which cuts the
//! mic (and camera) in hardware. Its device-tree `input_event` child (label `mute`,
//! GPIO 47, 50 ms debounce, `wakeup-source`) reports `linux,code = 116` = `KEY_POWER`,
//! which `Generic.kl` maps to Android `POWER` — never `KEYCODE_MUTE`. The driver also
//! exposes the gate as a world-readable sysfs file, [`AMAZON_GATING_STATE`] (`0` with
//! the mic live). So on this device the watch also polls that file about once a second
//! ([`GATE_POLL`]); a non-zero value counts as muted. Whether it reads `1` while the
//! red light is on is still to be confirmed by pressing the button
//! (plans/TouchToTalkPlan.md).

// The JNI handler that feeds this module is Android-only; host builds only test it.
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The Echo Show's hardware mic/camera gate (`amazon-gating` driver), `0` = live.
pub const AMAZON_GATING_STATE: &str = "/sys/devices/platform/amazon-gating/state";

/// How often [`MicWatch`] re-reads the gate file (a tiny sysfs read).
const GATE_POLL: Duration = Duration::from_secs(1);

/// Wake-trace event codes (keep in step with `MicBridge.kt` + `wake_trace::event_name`).
pub const EVENT_MIC_SILENCED: i32 = 12;
pub const EVENT_MUTE_KEY: i32 = 13;
pub const EVENT_MIC_MUTED: i32 = 14;

static SILENCED: AtomicBool = AtomicBool::new(false);
static SYSTEM_MUTED: AtomicBool = AtomicBool::new(false);
static MUTE_KEY_PRESSES: AtomicU32 = AtomicU32::new(0);

/// Record one OS-side event. Codes other than the three above are ignored.
pub fn on_os_event(code: i32, value: i32) {
    match code {
        EVENT_MIC_SILENCED => SILENCED.store(value != 0, Ordering::SeqCst),
        EVENT_MIC_MUTED => SYSTEM_MUTED.store(value != 0, Ordering::SeqCst),
        EVENT_MUTE_KEY => {
            MUTE_KEY_PRESSES.fetch_add(1, Ordering::SeqCst);
        }
        _ => {}
    }
}

/// The capture session ended, so its "silenced" flag no longer applies (the next
/// session reports its own). The system mute is device-wide and is kept.
pub fn clear_silenced() {
    SILENCED.store(false, Ordering::SeqCst);
}

/// Whether the mic is cut right now (silenced for this app, or muted system-wide).
pub fn muted() -> bool {
    SILENCED.load(Ordering::SeqCst) || SYSTEM_MUTED.load(Ordering::SeqCst)
}

/// What changed since the last [`MicWatch::poll`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MicChange {
    /// `Some(muted)` when the muted state flipped.
    pub muted: Option<bool>,
    /// Hardware Mute key presses the app received since the last poll.
    pub key_presses: u32,
}

/// The engine loop's view of the mic state: remembers what it last reported so it
/// emits only changes. A fresh watch always reports the current state on its first
/// poll (muted *or* live): the UI keeps the last state it was told across an engine
/// restart, and the mic may have come back while no engine was running (for example
/// `clear_silenced` when capture stops), so a new engine must not assume "live" was
/// already shown.
pub struct MicWatch {
    /// The state last reported; `None` until the first poll.
    last_muted: Option<bool>,
    last_presses: u32,
    /// The hardware gate file to poll, if this device has one.
    gate: Option<PathBuf>,
    gated: bool,
    next_gate_read: Option<Instant>,
}

impl Default for MicWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl MicWatch {
    /// A watch that also polls the Echo Show's hardware gate on Android.
    pub fn new() -> Self {
        let gate = cfg!(target_os = "android")
            .then(|| PathBuf::from(AMAZON_GATING_STATE))
            .filter(|p| p.exists());
        Self::with_gate(gate)
    }

    /// A watch polling `gate` (a file holding `0` / `1`) for a hardware mic gate.
    pub fn with_gate(gate: Option<PathBuf>) -> Self {
        Self {
            last_muted: None,
            // Presses before this engine started were for an older one; don't replay.
            last_presses: MUTE_KEY_PRESSES.load(Ordering::SeqCst),
            gate,
            gated: false,
            next_gate_read: None,
        }
    }

    /// Re-read the gate file when due. An unreadable file counts as not gated.
    fn read_gate(&mut self) {
        let Some(path) = &self.gate else {
            return;
        };
        let now = Instant::now();
        if self.next_gate_read.is_some_and(|t| now < t) {
            return;
        }
        self.next_gate_read = Some(now + GATE_POLL);
        self.gated = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .is_some_and(|v| v != 0);
    }

    pub fn poll(&mut self) -> MicChange {
        self.read_gate();
        let now = muted() || self.gated;
        let muted = (self.last_muted != Some(now)).then_some(now);
        self.last_muted = Some(now);
        let presses = MUTE_KEY_PRESSES.load(Ordering::SeqCst);
        let key_presses = presses.wrapping_sub(self.last_presses);
        self.last_presses = presses;
        MicChange { muted, key_presses }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test: the state is process-global, so separate tests would race.
    #[test]
    fn watch_reports_mute_changes_and_key_presses_once() {
        let mut watch = MicWatch::new();
        // The first poll always reports the current state, even when it is "live".
        assert_eq!(watch.poll().muted, Some(false));
        assert_eq!(watch.poll(), MicChange::default());

        on_os_event(EVENT_MIC_MUTED, 1);
        assert_eq!(watch.poll().muted, Some(true));
        assert_eq!(watch.poll().muted, None);

        // Silenced on top of muted: still muted, no change.
        on_os_event(EVENT_MIC_SILENCED, 1);
        on_os_event(EVENT_MIC_MUTED, 0);
        assert_eq!(watch.poll().muted, None);
        clear_silenced();
        assert_eq!(watch.poll().muted, Some(false));

        on_os_event(EVENT_MUTE_KEY, 91);
        on_os_event(EVENT_MUTE_KEY, 91);
        assert_eq!(watch.poll().key_presses, 2);
        assert_eq!(watch.poll().key_presses, 0);

        // Unrelated trace events change nothing.
        on_os_event(1, 0);
        assert_eq!(watch.poll(), MicChange::default());

        // The hardware gate file (Echo Show `amazon-gating`).
        let dir = std::env::temp_dir().join(format!("mic_gate_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state");
        std::fs::write(&file, "1\n").unwrap();
        let mut gated = MicWatch::with_gate(Some(file.clone()));
        assert_eq!(gated.poll().muted, Some(true));
        std::fs::write(&file, "1\n").unwrap();
        gated.next_gate_read = None;
        assert_eq!(gated.poll().muted, None);
        std::fs::write(&file, "0\n").unwrap();
        gated.next_gate_read = None; // skip the 1 s poll interval
        assert_eq!(gated.poll().muted, Some(false));
        // The engine restarts while the mic is cut and it comes back in between (the
        // capture stop clears `silenced`, or the gate opens): the new engine's watch
        // must still report "live", or the UI would keep "Mic off" and block touch to
        // talk.
        std::fs::write(&file, "1\n").unwrap();
        gated.next_gate_read = None;
        assert_eq!(gated.poll().muted, Some(true));
        drop(gated);
        std::fs::write(&file, "0\n").unwrap();
        let mut restarted = MicWatch::with_gate(Some(file.clone()));
        assert_eq!(restarted.poll().muted, Some(false));
        // A missing file is "not gated".
        std::fs::remove_dir_all(&dir).ok();
        restarted.next_gate_read = None;
        assert_eq!(restarted.poll().muted, None);
    }
}
