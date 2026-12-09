# TimersPlan — timers and alarms owned by the Core

Status: **timers implemented 2026-12-05; alarms (issue #212) implemented 2026-12-09** — see
[Alarms](#alarms-issue-212) below. Replaces the Phase-2 design in which each display
owned its own timers and the Core only saw a per-turn summary. How alarms interact with
sleep hours, the wake word and do not disturb: [`DisplayModes.md`](./DisplayModes.md).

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
  repeat are unchanged, except that a display in do-not-disturb (issue #213,
  `engine/dnd.rs`) rings the bell but skips the spoken announcement. The audio-start `screen.timers` summary is no longer sent. The
  Flutter UI is unchanged and still shows only this display's own timers.
- **Companion:** `/timers.json` has the same shape, now built from the Core's list
  (grouped by display).

## Alarms (issue #212)

An alarm is a timer with a wall-clock time and a repeat rule instead of a duration, so it
is built on the timer design: the Core owns the list, every display is told about it, and
the display that rings an alarm schedules and rings it itself, so it rings with the Mac
off overnight.

### Decisions (owner / issue, 2026-12-09)

1. **Where it rings:** the display named in the request; else the display spoken to when
   it is in **Bedroom** mode; else the household's Bedroom display ("set an alarm for 7"
   in the kitchen rings in the bedroom); else the display spoken to. The confirmation says
   which display. Rooms come from the `room_mode` each display announces on its notify
   hello (#211, `NotificationService`); the Core also remembers them in the timers file
   (`TimerService::display_room_seen`), so the bedroom display is found while it is
   offline. The display's own Alarms screen adds alarms to *that* display.
2. **Core offline:** the display keeps the list on disk and computes each next occurrence
   itself, in its own time zone. Snoozes and stops made offline reach the Core when it is
   back.
3. **Daylight saving:** an alarm rings at its local wall-clock time. A time that doesn't
   exist (spring forward) rings at the next valid instant — the moment the clocks jump; a
   time that happens twice (fall back) rings once, the first time.
4. **Snooze / stop:** an unanswered alarm rings for at most 30 minutes
   (`RING_LIMIT_MS`), then the occurrence is over. Snooze rings again after the alarm's
   snooze length (default 10 min; a voice "snooze for five minutes" overrides it) and can
   be repeated; snoozing a snoozed alarm only ever moves its ring later, so snoozes
   replayed out of order (a display's queued slap after a voice snooze) end on the latest.
   Stop ends the occurrence: a repeating alarm keeps its next one, a one-off
   switches off (kept in the list, switch it back on). Setting the same alarm again (same
   display, time and days) switches the existing one back on instead of adding a copy.
5. **Sounds:** built-in Bell (the timer bell), Chime, Beeps, or **Play my music**: the
   display asks the Core to start the household music (Spotify resume, else the current
   or first radio station — the existing Snapcast path; there is no per-display target)
   and rings the Bell if nothing has started within 10 s (`MUSIC_FALLBACK`), including
   with the Core offline.
6. **Gentle wake** (on by default): a tone starts at 12% volume and reaches full over
   45 s; a Spotify alarm starts at 10% Connect volume and steps back up to the listener's
   level (a snooze or stop before it gets there puts the listener's volume back). **Sunrise** (optional): from 10 minutes before the alarm the screen lifts out of
   sleep hours and fades up over those 10 minutes (outside sleep hours it just wakes early) (`kAlarmSunriseLead`, #211's sunrise ramp). The sound plays at
   full volume during sleep hours (it doesn't use the reply gain).
7. **Morning briefing** (optional, per alarm): after a stop the display asks the Core
   (`anamanti-briefing`) for a short **templated** briefing — the time and date, the
   current weather (the System-1 weather line), the first three calendar items today, how many
   timers the household has running, and the alarms still to come today (else this display's next alarm). No
   LLM; each source is bounded to 3 s and left out when off or slow. Like every spoken
   canned reply it comes from `lang::phrases` in en / pt-BR / fr-CA; with no turn behind
   it, it speaks the household's default language (`language.default`) with that
   language's Piper voice (`Pipeline::announce_in`). It speaks unprompted, so the Core
   first asks the do-not-disturb spoken-push gate (`DndService::speech_gate_after_alarm`,
   issue #213, in `timer::briefing::for_display`). A DND that is only the display's sleep
   hours doesn't count (the alarm ended the night; a bedroom alarm is usually stopped
   inside them). While the display is in a manual DND, a meeting or the household quiet
   time the briefing is skipped and the Core answers with a bare `audio-stop` — the alarm
   still rang. The display plays it at the reply gain (lowered
   during sleep hours), like any spoken reply.

### Design

- **Shared rule — `anamanti-protocol/src/alarm.rs`.** `SharedAlarm` (id, label,
  hour/minute, `days` bitmask Mon=bit 0 … Sun=bit 6, optional one-off `date`, enabled,
  sound, gentle, sunrise, briefing, snooze_mins, `after_ms`, `snoozed_until_ms`,
  device_id/display/own) and pure functions generic over `chrono::TimeZone`:
  `next_occurrence`, `status_at` (Off / Scheduled / Ringing / Snoozed), `settle` (moves
  past an occurrence that rang out unanswered), `apply_action` (the snooze/stop state
  machine — idempotent: applying an action twice changes nothing), `skip_next`. The next
  occurrence is the first one strictly after `after_ms`, which a stop, a skip or a pause
  moves forward. Both sides pass `chrono::Local`; tests use `chrono_tz` zones.
- **Core — `timer/alarm.rs`** (`impl TimerService`): the alarms live in the same
  `State` and `timers_path` file as the timers (`alarms`, `next_alarm_id`, `rooms`), and
  the same change signal pushes them. `alarm_place`, `add_alarm`, `save_alarm`,
  `delete_alarms`, `skip_next_alarms`, `pause_alarms`, `apply_alarm_reports`,
  `voice_alarm_targets` / `voice_alarm_action`, `alarm_prompt_block` (every System-2
  prompt gets `# Alarms right now` beside the timers), `alarms_json`.
  `timer/briefing.rs` builds the briefing.
- **Wire.** On the `role=timers` channel the Core sends `anamanti-alarms` (the full list,
  `own` marking this display's) right after `anamanti-timers`, on connect and on every
  change. The display sends `anamanti-alarm-actions` (`{id, action: snooze|stop, at_ms,
  minutes}`), resent after every reconnect until the pushed list reflects them (the push
  channel's `Outbound` can now carry several frames). Control round trips:
  `anamanti-alarm-edit` → `anamanti-alarm-result` (the Alarms screen) and the music
  control's `alarm_start` / `alarm_stop` actions. `anamanti-briefing` is answered with
  audio like `anamanti-speak`, or with a bare `audio-stop` when the display is in DND.
- **Voice.** Tools `set_alarm`, `list_alarms`, `cancel_alarm` (ids or label; a vague
  cancel of several asks which), `skip_next_alarm`, `pause_alarms_until` (a date; one-offs
  before it switch off). Snooze / stop of a **ringing** alarm is the zero-model **alarm
  fast path** (`orchestrator/alarm.rs`, en/pt/fr, run right after the memory command,
  before Home Assistant and System-1): "snooze", "five more minutes", "stop", "turn it
  off", "I'm up" act only when an alarm is ringing (or, for a stop, snoozed on this
  display) — this display's first, else any ringing one; otherwise the turn falls through.
  A **bare** stop ("stop", "turn it off") only reaches an alarm ringing on the display
  spoken to; said in the kitchen while the bedroom alarm rings it is the kitchen's timer,
  music or screen, and falls through. A stop that names the alarm ("stop the alarm", "I'm
  up", "desliga o despertador") reaches any display's ringing alarm or this display's
  snoozed one. System-1's stop ladder rung 1 is live for this display's ringing alarm
  (`TimerContext::alarms_ringing_here`); `timer_cancel`'s "turn off the alarm" reaches any
  display's, and a request that names a timer never stops an alarm.
- **Display — `rust/src/engine/alarm.rs`.** The list is saved in `<app support>/alarms/
  alarms.json` (`set_alarm_store_dir`, called at boot before the engine). A watch loop on
  the engine's runtime re-reads it every second (and on every change): it sends Flutter
  the list with each alarm's status and next ring (`WakeWordEventKind::Alarms`,
  `alarms_json`), sounds a newly ringing own alarm, silences one that was snoozed or
  stopped, and asks for the briefing after a stop. A ringing alarm pauses while a voice
  turn is in flight, and a wake word flushes it, so "snooze" can be heard.
  `snooze_alarm` / `stop_alarm` (FRB, sync) apply at once and queue the report.
- **Flutter.** `AssistantState.alarms` / `ringingAlarm` / `alarmSunrise`; a ringing alarm
  counts in `alarmRinging` (lights the screen, lifts the sleep face and lights-out, so the
  mic reopens, and lets a wake word that is off for sleep hours listen; one set to *Off
  (touch only)*, the Bedroom default, stays off: tap to snooze, hold to stop). The ringing screen
  (`AlarmRingingView`) is mostly one big Snooze button — a slap anywhere, even on the Stop
  strip, snoozes — and Stop needs a 1-second hold or a swipe of its knob. A snoozed alarm
  shows `SnoozedAlarmChip` (hold to turn off). Settings → Household → **Alarms** (and a tap
  on the clock face's next alarm) opens `AlarmsScreen`. The clock face's alarm slot shows
  this display's next alarm.
- **Admin page / Companion.** Music & Devices has an **Alarms & timers** card (list,
  on/off, delete, add with a display picker; `GET /alarms.json`, `POST /alarms/save`,
  `POST /alarms/delete`). The Companion `/timers.json` gains an `alarms` array.

## Follow-ups

- Show other displays' timers on a display (the list already carries them, with
  `own = false` and the display's name).
- A timer for a display that never comes back keeps ringing in the list until cancelled
  by voice or from another display; add an expiry if that becomes a nuisance.
