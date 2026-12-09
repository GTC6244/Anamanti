//! Per-display **Do Not Disturb** on the Core (issue #213).
//!
//! Each display works out whether it is in do-not-disturb (its manual setting, its sleep
//! hours, a meeting, and the household quiet time this service pushes it) and reports
//! the result on its notify channel: in the `dnd` field of its `anamanti-hello`, then an
//! `anamanti-dnd-update` whenever it changes. This service is the Core's record of those
//! reports, and the one place every interruption asks "may I reach this display now?":
//!
//! * **Banners** ([`crate::notify::NotificationService::notify`]): a non-`alert`
//!   notification for a display in DND is **held** here, saved to `dnd_path` so a Core
//!   restart doesn't lose it. When the display leaves DND it gets one summary banner,
//!   "While you were busy: N notifications", that expands to the held items. `alert`
//!   pushes (a smoke or leak alarm) always go straight through.
//! * **Speech** ([`DndService::speech_gate`]): anything spoken on a display unprompted
//!   calls the gate first. Today that is the alarm's morning briefing
//!   ([`crate::timer::briefing::for_display`], through
//!   [`DndService::speech_gate_after_alarm`]), which is skipped silently since its only
//!   listener is the display in DND. Later spoken notifications and display-to-display
//!   announcements (issue #214) speak the refusal ("Office is in do-not-disturb", in the
//!   turn's language) to whoever asked.
//! * **Household quiet time** (e.g. a baby's nap): set here from the admin page or by
//!   voice, saved with the held notifications, and pushed to every display
//!   (`anamanti-quiet-time`), which folds it into its own state. The Core applies it
//!   itself, at once, to every display that reports DND (so nothing slips through while
//!   the displays catch up, or on a reconnect before one has heard of it), and releases
//!   what it held when it ends.
//!
//! Held items are capped at [`MAX_HELD`] per display and dropped after
//! [`MAX_HELD_AGE_MS`]. A summary that never reaches the display (a failed write, a
//! dropped connection) goes back in the queue. The one remaining window is a display's
//! own change travelling up its socket: a banner the Core sends in that moment shows.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::lang::{phrases, Lang};
use crate::notify::Notification;
use crate::wyoming::protocol::{dnd::reason, DndState, HeldItem, WyomingEvent};

/// Held notifications kept per display; past this the oldest are dropped (and counted).
pub const MAX_HELD: usize = 50;

/// The longest household quiet time that can be set (12 hours).
pub const MAX_QUIET_MINUTES: u32 = 12 * 60;

/// How long a held notification waits before it is dropped (7 days): a display that
/// never comes back (retired, or reinstalled under a new device id) doesn't keep its
/// queue in `dnd_path` and on the admin page forever.
pub const MAX_HELD_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The `priority` that always gets through.
pub const ALERT: &str = "alert";

/// What is saved to `dnd_path`.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Saved {
    /// When the household quiet time ends (epoch ms), if one is set.
    #[serde(default)]
    quiet_until_ms: Option<i64>,
    /// Held notifications per `device_id`, oldest first.
    #[serde(default)]
    held: BTreeMap<String, Vec<HeldItem>>,
    /// How many older held notifications were dropped per display (past [`MAX_HELD`]).
    #[serde(default)]
    dropped: BTreeMap<String, u32>,
}

/// One display's last report.
#[derive(Debug, Clone, Default)]
struct Reported {
    name: String,
    state: DndState,
    /// Whether the display reports its do-not-disturb (its hello carried `dnd`). Only
    /// such a display folds the household quiet time into its state, so only for it does
    /// the Core apply the quiet time itself (see [`DndService::is_busy`]).
    reports: bool,
}

/// Whether a spoken push may go to a display (see [`DndService::speech_gate`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DndGate {
    /// Go ahead.
    Allow,
    /// The display is in do-not-disturb: don't speak there. `message` is the speakable
    /// refusal for whoever asked ("Office is in do-not-disturb.").
    Busy {
        message: String,
        until_ms: Option<i64>,
    },
}

/// One display's DND as the admin page shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DisplayDnd {
    pub device_id: String,
    pub name: String,
    pub dnd: DndState,
    /// Notifications waiting for this display to leave DND.
    pub held: usize,
}

/// The Core's do-not-disturb record (see the module docs). Cheap to share behind an
/// `Arc`; one per Core.
pub struct DndService {
    saved: Mutex<Saved>,
    reported: Mutex<HashMap<String, Reported>>,
    /// Where [`Saved`] goes; `None` keeps it in memory only (tests, `dnd_path: "off"`).
    path: Mutex<Option<PathBuf>>,
    /// Signalled when the household quiet time changes, so every notify channel re-sends
    /// it.
    quiet_changes: watch::Sender<()>,
}

impl Default for DndService {
    fn default() -> Self {
        Self {
            saved: Mutex::new(Saved::default()),
            reported: Mutex::new(HashMap::new()),
            path: Mutex::new(None),
            quiet_changes: watch::channel(()).0,
        }
    }
}

impl std::fmt::Debug for DndService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DndService").finish_non_exhaustive()
    }
}

impl DndService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load the saved quiet time and held notifications from `path` (a missing file is
    /// empty) and save every later change there.
    pub fn open(&self, path: &Path) -> Result<()> {
        let mut loaded = match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str::<Saved>(&text)
                .with_context(|| format!("parsing do-not-disturb file {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("reading do-not-disturb file {}", path.display()))
            }
        };
        let aged = prune_aged(&mut loaded, crate::clock::now_millis() as i64);
        *self.saved.lock().unwrap() = loaded;
        *self.path.lock().unwrap() = Some(path.to_path_buf());
        if aged {
            self.save(&self.saved.lock().unwrap());
        }
        self.quiet_changes.send_replace(());
        Ok(())
    }

    // ------------------------------------------------------------ display reports

    /// Record what display `device_id` (named `name`) reported. Returns whether it is
    /// free (not in DND, the household quiet time included) at `now_ms` — the caller
    /// then delivers anything held for it.
    pub fn report(&self, device_id: &str, name: &str, state: DndState, now_ms: i64) -> bool {
        if device_id.is_empty() {
            return !state.busy_at(now_ms);
        }
        if state.active {
            log::info!(
                "{device_id:?} is in do-not-disturb ({}, until {:?})",
                state.reason,
                state.until_ms
            );
        } else {
            log::debug!("{device_id:?} is not in do-not-disturb");
        }
        let mut reported = self.reported.lock().unwrap();
        let entry = reported.entry(device_id.to_string()).or_default();
        if !name.is_empty() {
            entry.name = name.to_string();
        }
        entry.state = state;
        entry.reports = true;
        let entry = entry.clone();
        drop(reported);
        !self.busy(&entry, now_ms)
    }

    /// Record a display that doesn't report do-not-disturb (an older build: no `dnd` on
    /// its hello). It is never busy; its name still shows on the admin page.
    pub fn report_unaware(&self, device_id: &str, name: &str) {
        if device_id.is_empty() {
            return;
        }
        let mut reported = self.reported.lock().unwrap();
        let entry = reported.entry(device_id.to_string()).or_default();
        if !name.is_empty() {
            entry.name = name.to_string();
        }
        entry.state = DndState::off();
        entry.reports = false;
    }

    /// Whether `r` is busy at `now_ms`: its own report, or — for a display that reports
    /// DND — the household quiet time, which the Core applies itself the moment it
    /// starts (and on a reconnect before the display has heard of it), so nothing slips
    /// through while the display is still catching up. The display's own rule puts it
    /// in DND for the whole quiet time anyway (a manual "off" doesn't end it).
    fn busy(&self, r: &Reported, now_ms: i64) -> bool {
        r.state.busy_at(now_ms) || (r.reports && self.quiet_until(now_ms).is_some())
    }

    /// Whether display `device_id` is in do-not-disturb at `now_ms`: its last report,
    /// or the household quiet time for a display that reports DND. A display that never
    /// reported (an older build) is never busy.
    pub fn is_busy(&self, device_id: &str, now_ms: i64) -> bool {
        let r = self.reported.lock().unwrap().get(device_id).cloned();
        r.is_some_and(|r| self.busy(&r, now_ms))
    }

    /// The last state display `device_id` reported, if any.
    pub fn state_of(&self, device_id: &str) -> Option<DndState> {
        self.reported
            .lock()
            .unwrap()
            .get(device_id)
            .map(|r| r.state.clone())
    }

    // ------------------------------------------------------------ routing

    /// Whether `note` should be held for display `device_id` instead of shown now:
    /// the display is in DND and the note isn't an `alert`.
    pub fn should_hold(&self, device_id: &str, note: &Notification, now_ms: i64) -> bool {
        !is_alert(&note.priority) && self.is_busy(device_id, now_ms)
    }

    /// Hold `note` for display `device_id` (once: a repeat of the same id is ignored).
    pub fn hold(&self, device_id: &str, note: &Notification, now_ms: i64) {
        if device_id.is_empty() {
            return;
        }
        let mut saved = self.saved.lock().unwrap();
        prune_aged(&mut saved, now_ms);
        let held = saved.held.entry(device_id.to_string()).or_default();
        if held.iter().any(|h| h.id == note.id) {
            return;
        }
        held.push(HeldItem {
            id: note.id.clone(),
            priority: note.priority.clone(),
            title: note.title.clone(),
            body: note.body.clone(),
            at_ms: now_ms,
        });
        let over = held.len().saturating_sub(MAX_HELD);
        if over > 0 {
            held.drain(..over);
            *saved.dropped.entry(device_id.to_string()).or_default() += over as u32;
        }
        log::info!(
            "holding notification {:?} for {device_id:?} (do-not-disturb)",
            note.id
        );
        self.save(&saved);
    }

    /// How many notifications are waiting for display `device_id`.
    pub fn held_count(&self, device_id: &str) -> usize {
        let saved = self.saved.lock().unwrap();
        saved.held.get(device_id).map_or(0, Vec::len)
            + saved.dropped.get(device_id).copied().unwrap_or(0) as usize
    }

    /// Take everything held for display `device_id` as one "While you were busy"
    /// summary frame, or `None` when nothing is held. The held items are removed; give
    /// them back with [`restore`](Self::restore) if the frame can't be delivered.
    pub fn take_summary(&self, device_id: &str, summary_id: &str) -> Option<HeldSummary> {
        let mut saved = self.saved.lock().unwrap();
        let items = saved.held.remove(device_id).unwrap_or_default();
        let dropped = saved.dropped.remove(device_id).unwrap_or(0);
        if items.is_empty() && dropped == 0 {
            return None;
        }
        self.save(&saved);
        let frame = summary_frame(summary_id, &items, dropped).with_dropped(dropped);
        Some(HeldSummary {
            frame,
            items,
            dropped,
        })
    }

    /// Put a summary that couldn't be delivered back in front of anything held since.
    pub fn restore(&self, device_id: &str, summary: HeldSummary) {
        self.restore_items(device_id, summary.items, summary.dropped);
    }

    /// Put held `items` (and a `dropped` count) back in front of anything held since —
    /// a summary that couldn't be delivered, recovered from its frame. A repeat id is
    /// kept once.
    pub fn restore_items(&self, device_id: &str, items: Vec<HeldItem>, dropped: u32) {
        if device_id.is_empty() || (items.is_empty() && dropped == 0) {
            return;
        }
        let mut saved = self.saved.lock().unwrap();
        let held = saved.held.entry(device_id.to_string()).or_default();
        let mut items = items;
        items.retain(|i| !held.iter().any(|h| h.id == i.id));
        items.append(held);
        let over = items.len().saturating_sub(MAX_HELD);
        items.drain(..over);
        *held = items;
        let dropped = dropped + over as u32;
        if dropped > 0 {
            *saved.dropped.entry(device_id.to_string()).or_default() += dropped;
        }
        self.save(&saved);
    }

    // ------------------------------------------------------------ speech

    /// The one check every spoken push must make before speaking on display
    /// `device_id` (the alarm's morning briefing, through [`Self::speech_gate_after_alarm`];
    /// later a spoken notification or an announcement from another display, issue #214):
    /// [`DndGate::Allow`], or [`DndGate::Busy`] with a refusal in `lang` for whoever
    /// asked (a caller with no one to answer just skips). `alert` always gets through;
    /// so does a display that never reported (an older build).
    pub fn speech_gate(&self, device_id: &str, priority: &str, lang: Lang, now_ms: i64) -> DndGate {
        if is_alert(priority) {
            return DndGate::Allow;
        }
        let Some(r) = self.reported.lock().unwrap().get(device_id).cloned() else {
            return DndGate::Allow;
        };
        if !self.busy(&r, now_ms) {
            return DndGate::Allow;
        }
        let until_ms = if r.state.busy_at(now_ms) {
            r.state.until_ms
        } else {
            self.quiet_until(now_ms)
        };
        DndGate::Busy {
            message: phrases::dnd_busy(lang, &r.name),
            until_ms,
        }
    }

    /// [`Self::speech_gate`] for speech that follows an alarm the listener has just
    /// stopped on display `device_id` (the morning briefing). A do-not-disturb that is
    /// **only** the display's sleep hours doesn't count: the alarm ended the night there,
    /// as it does for the display's wake word and screen, and the person asked for the
    /// briefing on that alarm. A manual DND, a meeting and the household quiet time
    /// still refuse.
    pub fn speech_gate_after_alarm(
        &self,
        device_id: &str,
        priority: &str,
        lang: Lang,
        now_ms: i64,
    ) -> DndGate {
        // Cloned first, so the quiet-time lock is never taken under this one.
        let r = self.reported.lock().unwrap().get(device_id).cloned();
        let only_sleep_hours = r.is_some_and(|r| {
            r.state.busy_at(now_ms)
                && r.state.reason == reason::SLEEP_HOURS
                && !(r.reports && self.quiet_until(now_ms).is_some())
        });
        if only_sleep_hours {
            return DndGate::Allow;
        }
        self.speech_gate(device_id, priority, lang, now_ms)
    }

    // ------------------------------------------------------------ quiet time

    /// When the household quiet time ends, if one is on at `now_ms`.
    pub fn quiet_until(&self, now_ms: i64) -> Option<i64> {
        self.saved
            .lock()
            .unwrap()
            .quiet_until_ms
            .filter(|until| now_ms < *until)
    }

    /// Start a household quiet time of `minutes` (clamped to 1..=[`MAX_QUIET_MINUTES`])
    /// from `now_ms`, or end it with `None`. Every display hears about it. Returns the
    /// new end time.
    pub fn set_quiet_time(&self, minutes: Option<u32>, now_ms: i64) -> Option<i64> {
        let until = minutes.map(|m| now_ms + i64::from(m.clamp(1, MAX_QUIET_MINUTES)) * 60_000);
        {
            let mut saved = self.saved.lock().unwrap();
            saved.quiet_until_ms = until;
            self.save(&saved);
        }
        log::info!("household quiet time: {until:?}");
        self.quiet_changes.send_replace(());
        until
    }

    /// The `anamanti-quiet-time` frame for the current household quiet time.
    pub fn quiet_frame(&self, now_ms: i64) -> WyomingEvent {
        WyomingEvent::quiet_time(self.quiet_until(now_ms))
    }

    /// A receiver signalled whenever the household quiet time changes.
    pub fn subscribe_quiet(&self) -> watch::Receiver<()> {
        self.quiet_changes.subscribe()
    }

    // ------------------------------------------------------------ admin

    /// Every display that reported a state or has notifications waiting, sorted by name
    /// then id. `names` fills in names for displays that haven't reported one.
    pub fn displays(&self, names: &HashMap<String, String>) -> Vec<DisplayDnd> {
        let reported = self.reported.lock().unwrap().clone();
        let mut ids: Vec<String> = reported.keys().cloned().collect();
        ids.extend(self.saved.lock().unwrap().held.keys().cloned());
        ids.sort();
        ids.dedup();
        let mut out: Vec<DisplayDnd> = ids
            .into_iter()
            .map(|id| {
                let r = reported.get(&id).cloned().unwrap_or_default();
                let name = if r.name.is_empty() {
                    names.get(&id).cloned().unwrap_or_default()
                } else {
                    r.name
                };
                DisplayDnd {
                    held: self.held_count(&id),
                    device_id: id,
                    name,
                    dnd: r.state,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        out
    }

    /// Save to `dnd_path` (best effort: a failed write is logged; memory stays
    /// authoritative). Written to a temp file and renamed.
    fn save(&self, saved: &Saved) {
        let Some(path) = self.path.lock().unwrap().clone() else {
            return;
        };
        let write = || -> Result<()> {
            let text = serde_json::to_string_pretty(saved)?;
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, text)?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        };
        if let Err(e) = write() {
            log::warn!(
                "could not save do-not-disturb state to {}: {e:#}",
                path.display()
            );
        }
    }
}

/// A "While you were busy" summary taken from the hold queue: the frame to send, and the
/// items it covers (to [`DndService::restore`] if it can't be delivered).
#[derive(Debug, Clone)]
pub struct HeldSummary {
    pub frame: WyomingEvent,
    pub items: Vec<HeldItem>,
    pub dropped: u32,
}

/// Drop held items older than [`MAX_HELD_AGE_MS`] at `now_ms`, and the entries (with
/// their dropped counts) of displays left with nothing. Returns whether anything went.
fn prune_aged(saved: &mut Saved, now_ms: i64) -> bool {
    let cutoff = now_ms.saturating_sub(MAX_HELD_AGE_MS);
    let mut emptied = Vec::new();
    let mut changed = false;
    saved.held.retain(|device_id, items| {
        let before = items.len();
        items.retain(|i| i.at_ms >= cutoff);
        if items.len() != before {
            changed = true;
            log::info!(
                "dropped {} held notification(s) for {device_id:?}: older than a week",
                before - items.len()
            );
            if items.is_empty() {
                emptied.push(device_id.clone());
            }
        }
        !items.is_empty()
    });
    // A display whose whole queue aged out has nothing left to summarize.
    for device_id in emptied {
        saved.dropped.remove(&device_id);
    }
    changed
}

/// Whether `priority` always gets through.
pub fn is_alert(priority: &str) -> bool {
    priority.trim().eq_ignore_ascii_case(ALERT)
}

/// The summary banner: "While you were busy: N notifications", the newest titles as
/// the body (for a display that can't expand it), and the items.
fn summary_frame(id: &str, items: &[HeldItem], dropped: u32) -> WyomingEvent {
    let n = items.len() + dropped as usize;
    let title = format!(
        "While you were busy: {n} notification{}",
        if n == 1 { "" } else { "s" }
    );
    let body = items
        .iter()
        .rev()
        .map(|i| i.title.trim())
        .filter(|t| !t.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" · ");
    WyomingEvent::notify_summary(id, title, body, items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wyoming::protocol::dnd::reason;

    fn note(id: &str, priority: &str) -> Notification {
        Notification {
            id: id.into(),
            priority: priority.into(),
            title: format!("T{id}"),
            body: "b".into(),
        }
    }

    #[test]
    fn a_display_that_never_reported_is_never_busy() {
        let svc = DndService::new();
        assert!(!svc.is_busy("dev", 0));
        assert!(!svc.should_hold("dev", &note("1", "info"), 0));
        assert_eq!(svc.speech_gate("dev", "info", Lang::En, 0), DndGate::Allow);
    }

    #[test]
    fn holds_non_alert_notifications_while_busy_and_honours_the_end_time() {
        let svc = DndService::new();
        assert!(!svc.report(
            "dev",
            "Office",
            DndState::on(reason::MANUAL, Some(1_000)),
            0
        ));
        assert!(svc.should_hold("dev", &note("1", "info"), 10));
        assert!(svc.should_hold("dev", &note("1", "reminder"), 10));
        assert!(
            !svc.should_hold("dev", &note("1", "alert"), 10),
            "alert gets through"
        );
        assert!(!svc.should_hold("dev", &note("1", " ALERT "), 10));
        assert!(
            !svc.should_hold("dev", &note("1", "info"), 1_000),
            "until passed"
        );
        assert!(svc.report("dev", "", DndState::off(), 20));
        assert!(!svc.should_hold("dev", &note("1", "info"), 20));
        assert_eq!(svc.state_of("dev"), Some(DndState::off()));
    }

    #[test]
    fn summary_covers_every_held_item_once_and_empties_the_queue() {
        let svc = DndService::new();
        svc.hold("dev", &note("1", "info"), 5);
        svc.hold("dev", &note("1", "info"), 6); // repeat: ignored
        svc.hold("dev", &note("2", "reminder"), 7);
        assert_eq!(svc.held_count("dev"), 2);
        let s = svc.take_summary("dev", "s-1").expect("summary");
        assert_eq!(
            s.frame.data["title"],
            "While you were busy: 2 notifications"
        );
        assert_eq!(s.frame.data["body"], "T2 · T1");
        let items = s.frame.notify_items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "1");
        assert_eq!(items[0].at_ms, 5);
        assert_eq!(svc.held_count("dev"), 0);
        assert!(svc.take_summary("dev", "s-2").is_none());
        // A single item reads in the singular.
        svc.hold("dev", &note("3", "info"), 8);
        let one = svc.take_summary("dev", "s-3").unwrap();
        assert_eq!(
            one.frame.data["title"],
            "While you were busy: 1 notification"
        );
    }

    #[test]
    fn the_queue_is_bounded_and_counts_what_it_dropped() {
        let svc = DndService::new();
        for i in 0..(MAX_HELD + 3) {
            svc.hold("dev", &note(&i.to_string(), "info"), i as i64);
        }
        assert_eq!(svc.held_count("dev"), MAX_HELD + 3);
        let s = svc.take_summary("dev", "s").unwrap();
        assert_eq!(s.items.len(), MAX_HELD);
        assert_eq!(s.items[0].id, "3", "oldest dropped first");
        assert_eq!(
            s.frame.data["title"],
            format!("While you were busy: {} notifications", MAX_HELD + 3)
        );
    }

    #[test]
    fn an_undelivered_summary_goes_back_in_front() {
        let svc = DndService::new();
        svc.hold("dev", &note("1", "info"), 1);
        let s = svc.take_summary("dev", "s").unwrap();
        svc.hold("dev", &note("2", "info"), 2);
        svc.restore("dev", s);
        let again = svc.take_summary("dev", "s").unwrap();
        let ids: Vec<_> = again.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
    }

    #[test]
    fn held_notifications_and_quiet_time_survive_a_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("anamanti-dnd-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("anamanti_dnd.json");
        let now = crate::clock::now_millis() as i64;
        {
            let svc = DndService::new();
            svc.open(&path).unwrap();
            svc.hold("dev", &note("1", "info"), now);
            svc.set_quiet_time(Some(30), now);
        }
        let svc = DndService::new();
        svc.open(&path).unwrap();
        assert_eq!(svc.held_count("dev"), 1);
        assert_eq!(svc.quiet_until(now), Some(now + 30 * 60_000));
        let s = svc.take_summary("dev", "s").unwrap();
        assert_eq!(s.items[0].title, "T1");
        // Taking it is saved too.
        let svc2 = DndService::new();
        svc2.open(&path).unwrap();
        assert_eq!(svc2.held_count("dev"), 0);
        // A missing file is empty; a corrupt one is an error.
        let fresh = DndService::new();
        fresh.open(&dir.join("none.json")).unwrap();
        std::fs::write(dir.join("bad.json"), "{").unwrap();
        assert!(fresh.open(&dir.join("bad.json")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quiet_time_is_clamped_expires_and_signals_every_channel() {
        let svc = DndService::new();
        let mut rx = svc.subscribe_quiet();
        rx.borrow_and_update();
        assert_eq!(svc.quiet_until(0), None);
        assert_eq!(
            svc.set_quiet_time(Some(0), 0),
            Some(60_000),
            "at least a minute"
        );
        assert!(rx.has_changed().unwrap());
        let until = svc.set_quiet_time(Some(100_000), 0).unwrap();
        assert_eq!(until, i64::from(MAX_QUIET_MINUTES) * 60_000);
        assert_eq!(svc.quiet_until(until - 1), Some(until));
        assert_eq!(svc.quiet_until(until), None, "over");
        assert_eq!(svc.quiet_frame(0).quiet_time_until(), Some(Some(until)));
        svc.set_quiet_time(None, 0);
        assert_eq!(svc.quiet_frame(0).quiet_time_until(), Some(None));
    }

    #[test]
    fn speech_gate_refuses_in_every_language_but_lets_alerts_through() {
        let svc = DndService::new();
        svc.report("dev", "Office", DndState::on(reason::MEETING, Some(9)), 0);
        let busy = |lang| match svc.speech_gate("dev", "info", lang, 0) {
            DndGate::Busy { message, until_ms } => {
                assert_eq!(until_ms, Some(9));
                message
            }
            DndGate::Allow => panic!("should refuse"),
        };
        assert_eq!(busy(Lang::En), "Office is in do-not-disturb.");
        assert_eq!(busy(Lang::PtBr), "Office está no modo não perturbe.");
        assert_eq!(busy(Lang::FrCa), "Office est en mode ne pas déranger.");
        assert_eq!(svc.speech_gate("dev", "alert", Lang::En, 0), DndGate::Allow);
        assert_eq!(
            svc.speech_gate("dev", "info", Lang::En, 9),
            DndGate::Allow,
            "ended"
        );
        // An unnamed display.
        svc.report("anon", "", DndState::on(reason::MANUAL, None), 0);
        assert!(matches!(
            svc.speech_gate("anon", "info", Lang::En, 0),
            DndGate::Busy { message, .. } if message == "That display is in do-not-disturb."
        ));
    }

    #[test]
    fn after_an_alarm_only_sleep_hours_dnd_lets_speech_through() {
        let svc = DndService::new();
        let gate = |now| svc.speech_gate_after_alarm("bed", "info", Lang::En, now);
        // Never reported (an older display): allowed.
        assert_eq!(gate(0), DndGate::Allow);
        // Sleep hours alone: the alarm ended the night.
        svc.report(
            "bed",
            "Bedroom",
            DndState::on(reason::SLEEP_HOURS, Some(100)),
            0,
        );
        assert_eq!(gate(0), DndGate::Allow);
        // ...while the ordinary gate still refuses.
        assert!(matches!(
            svc.speech_gate("bed", "info", Lang::En, 0),
            DndGate::Busy { .. }
        ));
        // The household quiet time on top of sleep hours still refuses.
        svc.set_quiet_time(Some(10), 0);
        assert!(matches!(gate(0), DndGate::Busy { .. }));
        svc.set_quiet_time(None, 0);
        assert_eq!(gate(0), DndGate::Allow);
        // Manual DND, a meeting and the quiet time as the reason refuse.
        for why in [reason::MANUAL, reason::MEETING, reason::QUIET_TIME] {
            svc.report("bed", "Bedroom", DndState::on(why, None), 0);
            assert!(matches!(gate(0), DndGate::Busy { .. }), "{why}");
        }
        // Out of DND: allowed.
        svc.report("bed", "Bedroom", DndState::off(), 0);
        assert_eq!(gate(0), DndGate::Allow);
    }

    #[test]
    fn quiet_time_holds_at_once_for_displays_that_report_dnd_but_not_older_ones() {
        let svc = DndService::new();
        // A newer display, not (yet) in DND by its own account; an older one.
        assert!(svc.report("new", "Office", DndState::off(), 0));
        svc.report_unaware("old", "Kitchen");
        svc.set_quiet_time(Some(10), 0);
        // The Core applies the quiet time itself before the display reports it back.
        assert!(svc.should_hold("new", &note("1", "info"), 1));
        assert!(!svc.should_hold("new", &note("1", "alert"), 1));
        assert!(!svc.should_hold("old", &note("1", "info"), 1));
        // A (re)connecting display that hasn't heard of it yet isn't free either.
        assert!(!svc.report("new", "", DndState::off(), 2));
        match svc.speech_gate("new", "info", Lang::En, 2) {
            DndGate::Busy { until_ms, .. } => assert_eq!(until_ms, Some(10 * 60_000)),
            DndGate::Allow => panic!("quiet time should refuse"),
        }
        assert_eq!(svc.speech_gate("old", "info", Lang::En, 2), DndGate::Allow);
        // Over (by the clock, or ended early).
        assert!(!svc.is_busy("new", 10 * 60_000));
        svc.set_quiet_time(Some(10), 0);
        svc.set_quiet_time(None, 3);
        assert!(!svc.is_busy("new", 4));
        // An older display stays unaware after a newer build of it has reported before.
        svc.report_unaware("new", "");
        svc.set_quiet_time(Some(10), 5);
        assert!(!svc.is_busy("new", 6));
    }

    #[test]
    fn held_notifications_age_out_after_a_week() {
        let svc = DndService::new();
        svc.hold("gone", &note("1", "info"), 0);
        svc.hold("here", &note("2", "info"), MAX_HELD_AGE_MS - 1);
        // A later hold prunes everything older than a week, with its dropped count.
        svc.saved.lock().unwrap().dropped.insert("gone".into(), 3);
        svc.hold("here", &note("3", "info"), MAX_HELD_AGE_MS + 1);
        assert_eq!(svc.held_count("gone"), 0);
        assert_eq!(svc.held_count("here"), 2);
        assert!(svc
            .displays(&HashMap::new())
            .iter()
            .all(|d| d.device_id != "gone"));
    }

    #[test]
    fn items_recovered_from_an_undelivered_frame_go_back_with_their_dropped_count() {
        let svc = DndService::new();
        for i in 0..(MAX_HELD + 2) {
            svc.hold("dev", &note(&i.to_string(), "info"), i as i64);
        }
        let s = svc.take_summary("dev", "s").unwrap();
        assert_eq!(s.frame.notify_dropped(), 2);
        svc.restore_items("dev", s.frame.notify_items(), s.frame.notify_dropped());
        assert_eq!(svc.held_count("dev"), MAX_HELD + 2);
        // Nothing to put back is a no-op.
        svc.restore_items("other", Vec::new(), 0);
        assert_eq!(svc.held_count("other"), 0);
    }

    #[test]
    fn admin_view_lists_reported_displays_and_waiting_counts() {
        let svc = DndService::new();
        svc.report("b", "Bedroom", DndState::on(reason::SLEEP_HOURS, None), 0);
        svc.hold("b", &note("1", "info"), 0);
        svc.hold("k", &note("2", "info"), 0);
        let names = HashMap::from([("k".to_string(), "Kitchen".to_string())]);
        let list = svc.displays(&names);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "Bedroom");
        assert!(list[0].dnd.active);
        assert_eq!(list[0].held, 1);
        assert_eq!(list[1].name, "Kitchen");
        assert!(!list[1].dnd.active);
    }
}
