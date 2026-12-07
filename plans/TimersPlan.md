# TimersPlan — timers owned by the Core

Status: **implemented 2026-12-05.** Replaces the Phase-2 design in which each display
owned its own timers and the Core only saw a per-turn summary.

## Why

The Core had no real view of timers. The LLM was never told what was running, so
"which timers are up?" was answered from conversation memory. A timer also lived only on
the display that set it, so no other display could ask about it, change it, or turn it off.

## Decisions (owner, 2026-12-05)

1. **Where a timer rings:** on the display it was set from, unless the request names
   another display ("set a timer on the kitchen display").
2. **Mac offline:** a display still rings its timers from the last list it received.
3. **Core restart:** timers are saved and resumed. A timer that came due while the Core
   was down rings once its display reconnects.
4. **Dismissing:** turning a timer off anywhere — by voice from any display, or the
   ringing display's "Cancel timer" button — stops it everywhere.

## Design

- **Core: `timer::TimerService`** (one per Core, held in `LlmFactory`, reached through
  `SharedSettings::timers()`). Each timer has an id, an optional label, the `device_id`
  of the display that rings it, a duration and an end time (Core wall clock). A timer
  is *ringing* once its end time has passed. It stays in the list until it is cancelled
  or dismissed; nothing expires automatically.
  - Saved to `timers_path` (default `anamanti_timers.json`; `"off"`/`"none"` keeps it
    in memory only), written to a temp file and renamed. It also records every
    display's friendly name (from its timers-channel `anamanti-hello`; at most 64 are
    kept, and an idle one makes room for a new one, since the channel is open to the LAN) so a timer can target a
    display by name and an offline display's name is kept.
  - **Picking timers by id (2026-12-06):** every timer has an id, shown in the
    System-2 prompt's timer list with its name, length, time left and display.
    `cancel_timer` / `adjust_timer` take `ids`, so the model works out which timers the user
    means ("the egg timer", "the ten-minute one", "the eggs and the bread", "all of them")
    and only those change. Ids win over a label. A request with neither, which would
    cancel or adjust several countdowns, changes nothing: the tool returns the list so the
    model asks which one. Several *ringing* timers can still be turned off together.
  - **Which timers a request means:** a labelled cancel or adjust matches that name on
    any display ("the pasta timer" also matches "pasta"). An unlabelled cancel (or a bare
    "stop") turns off whatever is ringing anywhere; if nothing is ringing, it cancels the
    speaking display's timers — **never another display's countdown**, which takes its
    name. An unlabelled adjust applies to the speaking display's countdowns, else to all
    countdowns; a ringing timer is never adjusted (but if the display is already ringing
    when time is added, it counts down again from the new time).
  - A display that hasn't sent its `device_id` can't ring a timer, so `set_timer` refuses
    (spoken) and the System-1 timer fast path defers, rather than setting a timer that
    would never ring.
- **Voice paths.** The `set_timer` / `cancel_timer` / `adjust_timer` tools and the
  System-1 timer fast paths still emit `DeviceAction::{StartTimer, CancelTimer,
  AdjustTimer}`. `orchestrator::speech_out::apply_device_action` now applies them to the
  `TimerService` (like `SetPersonality`), not as a turn-socket frame. `set_timer` takes
  an optional `display` name. The tools check the live list first, so a cancel or adjust
  of a timer that doesn't exist says so instead of confirming.
- **What the LLM sees.** Every System-2 prompt carries a `# Timers right now` block
  listing every timer (name, time left or "ringing now", and which display), or "No
  timers are running." The timer-tool guidance tells the model to answer timer
  questions only from that block.
- **System-1** reads the same list (`TimerService::context_for`), so "how much time is
  left?" works from any display. With no timers, `timer_query` answers "You don't have
  any timers running."; with more than one it defers to the LLM, which lists them all.
  The `timer_cancel` fast path only acts on a bare "stop / cancel the timer" (no name or
  description — `is_bare_timer_cancel`), and only when that means the ringing timers or
  this display's only timer. Anything else ("cancel the egg timer", several countdowns
  here) defers to the LLM, which cancels by id.
- **Wire — a dedicated persistent `role=timers` channel** (`anamanti-hello` with
  `role="timers"`), opened by the display beside its notify channel (`start_notify_channel`
  starts and stops both, so the Dart API is unchanged). It is separate so the locked
  "notifications are visual-only" decision stays true. The old turn-socket
  `anamanti-timer` frame is gone.
  - `anamanti-timers` (Core → display): the full list (`SharedTimer {id, label,
    duration_secs, remaining_ms, ringing, device_id, display, own}`). Sent when the
    channel opens and on every change; `own` marks the timers that display rings.
  - `anamanti-timer-dismiss` (display → Core): ids the "Cancel timer" button turned off.
    The display keeps them pending and resends them after every reconnect until the
    Core's list no longer carries them.
- **Display** (`anamanti-display/rust/src/engine/timer.rs`): it keeps a local countdown
  per `own` timer, anchored to its monotonic clock from `remaining_ms`. A pushed list
  starts new countdowns, re-arms one whose end time moved by more than 1.5 s, and stops
  the ones that are gone. The bell, the Piper "Time's up" announcement and the 5-second
  repeat are unchanged. The audio-start `screen.timers` summary is no longer sent. The
  Flutter UI is unchanged and still shows only this display's own timers.
- **Companion:** `/timers.json` has the same shape, now built from the Core's list
  (grouped by display).

## Follow-ups

- Show other displays' timers on a display (the list already carries them, with
  `own = false` and the display's name).
- A timer for a display that never comes back keeps ringing in the list until cancelled
  by voice or from another display; add an expiry if that becomes a nuisance.
