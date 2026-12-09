# DisplayModes — how the per-display modes fit together

Status: **shipped in display 1.0.36+37 (2026-12-09)**, epic #217. Four merged PRs:
#218 (issue #211: room, idle screen, sleep hours, sunrise), #220 (issue #206: touch to
talk, wake-word setting, Mute-button spike, "In the dark"), #223 (issue #212: alarms) and
#225 (issue #213: do not disturb). Review findings: #219, #221, #222, #224, #226.

This page is the overview. The detail lives in the feature plans:
[`TouchToTalkPlan.md`](./TouchToTalkPlan.md) (wake word, touch, mic, darkness
measurements), [`TimersPlan.md`](./TimersPlan.md) § Alarms,
[`DisplayUI.md`](./DisplayUI.md) §4c, §5, §6 and §8 (screens and settings), and
[`architecture.md`](./architecture.md) §4 *Do not disturb* (the wire design).

## 1. Overview

- A display's **mode** is its **Room**: Kitchen (default), Office or Bedroom
  (`RoomMode`, `lib/src/engine/room_mode.dart`). The room is a bundle of defaults, not a
  runtime switch: picking one **overwrites** five settings (§2), and after that each
  setting stands on its own and can be changed.
- Stored on the display only, in `<app support>/settings.json` (`SettingsStore`), key
  `roomMode`. An unknown value reads as Kitchen. Settings → Device → Connection → **Room**.
- Changing the room restarts the engine, which reopens its channels.
- **How the Core learns it:** the notify-channel `anamanti-hello` carries the optional
  `data.room_mode` (`kitchen|office|bedroom`, omitted when empty) and `data.dnd`
  (`{active, reason?, until_ms?}`, stamped fresh on every connect). DND changes after
  that go up as `anamanti-dnd-update`. The Core keeps the room on
  `ConnectedDevice.room_mode` and in the timers file (`TimerService::display_room_seen`),
  so the alarm clock can find the bedroom display while it is offline.
- The Core uses the room for one thing today: **where an alarm rings by default** (§5).
  Everything else a room changes is decided on the display.

## 2. Room defaults

Applied by `AppSettings.withRoomMode` (`lib/src/settings/app_settings.dart`) when the
room is picked.

| Setting | Kitchen | Office | Bedroom | Where to change it |
|---|---|---|---|---|
| Idle screen | Photos | Photos | **Clock** | Display → Photos → Idle screen (Photos / Clock / Photos by day, clock by night) |
| Sleep hours | off | off | **on** | Display → Night → Sleep hours |
| In the dark: turn screen and mic off | off | off | **on** | Display → Night → Sleep hours (needs sleep hours on + Blackout) |
| Listen for the wake word | Always on | **Off during meetings** | **Off (touch only)**, at all hours | Listening → Wake word |
| Calendar events are meetings | off | **on** | off | Display → Do not disturb |
| Alarms ring here by default | no | no | **yes** (Core side, §5) | per alarm: the display picker / "on the kitchen display" |

Not set by the room (same default everywhere, user-changeable):

| Setting | Default | Where |
|---|---|---|
| Night hours window | 21:00 – 07:00 | Display → Night (one window shared by sleep hours, the clock-by-night idle screen and the covered-camera schedule) |
| Sleep style | Blackout | Display → Night → Sleep hours (Blackout / Dim red clock) |
| Manual do not disturb, "I'm in a meeting" | off | moon button beside the gear, Display → Do not disturb, or voice |

Notes:

- "Clock face" is the **Clock** idle screen (time, date, next alarm, temperature, next
  calendar event within 3 h). There is no separate clock-face setting.
- Re-picking a room resets all five fields, so it discards changes made to them. Picking
  the same room again does nothing.
- Settings files saved before a field existed: `sleepDarkOff`, `calendarMeetings` and
  `wakeWordMode` take the saved room's default (so a Bedroom file with no wake setting, or
  one this build doesn't know, is touch only, never Always on); `idleScreen` and sleep
  hours take the global default (Photos, off).
- **Bedroom is touch only** (after display 1.0.36): the wake word is off at all hours, so
  the mic never starts a turn unless someone touches the screen. Until then the Bedroom
  default was *Off during sleep hours*, and a Bedroom display ("Office") caught room talk
  as wake words (scores 0.41–0.52) in the afternoon, outside sleep hours. A household that
  wants the wake word by day picks *Off during sleep hours* (or *Always on*) under
  Listening → Wake word.
- **Settings version and the one-time upgrade.** The settings file doesn't record whether
  a value was picked by the user or written by a room default, so `settings.json` now
  carries `settingsVersion` (`kSettingsVersion`, written by `SettingsStore.save`; a file
  without it is version 1, display 1.0.36 and earlier). `migrateSettingsJson`
  (`app_settings.dart`) upgrades a version-1 file once on load and `SettingsStore.load`
  saves it back at once: **Bedroom + *Off during sleep hours*** becomes **Off (touch
  only)**, because that pair is what the room picker wrote and nobody had a reason to
  choose the value the room had just set. Any other wake setting in a Bedroom (*Always
  on*, *Off during meetings*, *Off*) was a choice and is kept, as is every other room.
  From version 2 on, choosing *Off during sleep hours* in a Bedroom is never changed. If
  the save-back fails the same step runs again on the next load (same result). A display
  downgraded to 1.0.36 drops the marker, so upgrading again would re-run the step. A file
  from a *newer* version is not migrated, and `SettingsStore` keeps the highest version it
  loaded when it saves, so a later build's steps never re-run after a downgrade.
- **A bad settings file fails closed** (issue #231). `SettingsStore.save` writes a temp
  file and renames it over `settings.json`, so a power cut mid-save leaves the previous
  settings, not a truncated file. A file that is there but can't be read (corrupt, empty,
  not an object) loads as `SettingsStore.unreadable`: the defaults with the wake word
  **off** (touch only), because the room isn't known and it may have been a Bedroom. The
  bad file is kept as `settings.json.corrupt`. No file at all is a first boot: Kitchen
  defaults, and picking Bedroom applies its touch-only default.
- Every `AppSettings` field takes part in `==`/`hashCode`: Settings skips a commit that
  compares equal to the last one (`SettingsController._commitLocal`), so a field left out
  is never saved or applied (this once hit *Calendar events are meetings*).
  `test/app_settings_test.dart` fails if a saved field is left out.

## 3. Sleep hours (#211)

- **Window:** `sleepActive = sleepHoursEnabled && scheduledNight`, over the display's one
  `NightWindow` (`lib/src/engine/night_schedule.dart`; start == end means never). The same
  window drives the covered-camera "Day & night times" schedule and the clock-by-night
  idle screen. Sleep hours apply whether or not the camera is covered.
- **Look** (`SleepFace`, resolved in `AssistantState.sleepFace`):
  - **Blackout** (default): all-black frame, window brightness `kSleepDarkBrightness` 0.0.
  - **Dim red clock**: the same backlight with a warm red time.
  - **Peek**: a touch shows the red clock for `kSleepPeekFor` (10 s) at
    `kSleepPeekBrightness` (0.02), with a dim settings button (the normal gear is hidden).
    The peek starts on pointer-down; each touch restarts it.
- **What sleep hours suppress:**

  | Thing | During sleep hours |
  |---|---|
  | Camera motion | never wakes the screen (`effectivePresent` is false) |
  | Banners | held on the Core: sleep hours put the display in DND (§6); `alert` still shows |
  | Update banner | hidden |
  | Listening ring | hidden; a voice turn shows at the peek backlight |
  | Spoken replies | played at `kSleepReplyGain` 0.35 (the alarm's morning briefing too); timer bells and alarms are not lowered |
  | Audible cues | none exist (there is no wake chime), so nothing to mute |
  | Photo slideshow | paused while the screen is hidden (`photosHidden`) |
  | Wake word | off in a Bedroom at all hours (*Off (touch only)*, its default); otherwise only if its mode is *Off during sleep hours* (§4) |

- **Sunrise:** when the sleep override ends (sleep hours end, an alarm rings, an `alert`
  shows) the backlight fades up from where it was over `kSunriseDuration` (3 min, eased
  `t²`). An alarm with Sunrise lifts the sleep face 10 min ahead (`kAlarmSunriseLead`) and
  fades over those 10 min. The screen content changes at once; only the backlight ramps.
  The fade only runs when the sleep backlight is lifted: outside sleep hours a Sunrise
  alarm just wakes the screen 10 min early.
- **Darkness limit (measured on the Echo Show, `TouchToTalkPlan.md`):** the darkest an
  installed app can reach is **backlight step 1/255 with a black frame**. Android maps
  brightness 0.0 to 1 (0 means display off), the sysfs node
  `/sys/class/leds/lcd-backlight/brightness` is writable by `system` only, and screen-off
  suspends the `fts_ts` touch panel (no touch to wake, the activity stops, the mic dies).
  `FLAG_KEEP_SCREEN_ON` stays set. A truly-off backlight needs the ROM.

## 4. Wake word and touch to talk (#206)

- **Listen for the wake word** (`WakeWordMode`, `lib/src/engine/wake_word_mode.dart`):
  *Always on* / *Off (touch only)* / *Off during meetings* / *Off during sleep hours*.
  Per display, applied live.
- **One resolver:** `AssistantState.wakeWordListening` = `!micMuted && !muteButtonOff &&
  mode.listens(inMeeting, sleepHours: sleepActive && !alarmRinging)`. A ringing alarm
  counts as "not sleep hours", so "snooze" is heard on a display set to *Off during sleep
  hours*. Do not disturb never touches it.
- ***Off (touch only)* is absolute** (the Bedroom default): nothing turns it on except
  changing the setting. **Decision: not even a ringing alarm.** Voice snooze/stop would be
  handy, but listening for up to 30 min of ringing reopens the false-wake window the
  Bedroom default exists to close, and the ringing screen already snoozes on a tap
  anywhere and stops on a 1 s hold or a swipe (a press-and-hold turn can still say "stop
  the alarm"). Also not an `alert`, the end of the dark (`lightsOut` / `micPaused` only
  close the mic), sleep hours ending, an engine restart (the controller is created with
  the saved mode and pushes it before the engine starts, so a restarting engine is never
  told to listen even for a moment), a meeting ending, a muted mic coming back, or the
  Mute key (`muteButtonOff` can only turn listening off). Pinned by
  `test/bedroom_touch_only_test.dart`.
- **Off means no inference:** `set_wake_word_listening(false)` makes the engine skip
  `detector.push_audio` entirely; capture keeps running so a touch streams at once. With
  the wake word off there is no voice barge-in either, only a tap.
- **Follow-ups while the wake word is off** (decision 2026-12-09, issue #231): the Core
  asks the display to listen again after every spoken reply (`anamanti-listen`, 5 s, or
  10 s after a question) and, with `follow_up.max_chain` 0 (its default), never stops
  asking. While the wake word is off (touch only, a meeting, sleep hours, the Mute key)
  the engine reopens the mic for **one** follow-up after a touch turn and no more
  (`engine::net::follow_up_allowed`, `MAX_FOLLOWUP_DEPTH_WAKE_OFF`). That one is part of
  the touch turn: the person just touched the screen and the "listening for your reply"
  cue shows, so "which timer?" can be answered without a second touch. Answering the
  answer needs a new touch, so room talk or a TV heard in a follow-up window can't keep a
  Bedroom conversation going. With the wake word listening the Core's chain is honoured
  as before. No other Core frame opens the mic: `anamanti-listen` is only read on a turn's
  own socket, and the briefing, timer and push channels never start a turn.
- **Gestures** (`lib/src/ui/ambient_screen.dart`): **press and hold** anywhere (500 ms,
  also over the sleep overlay and full-screen modes); the **mic button** beside the gear
  (revealed by a tap, like the gear); **any tap while a reply is audible** barges in.
  A single tap otherwise keeps its meaning (reveal controls, sleep peek) and a swipe still
  pages the slideshow.
- **One turn path:** `start_touch_turn` → `Network::on_wake_word(WakeSource::Touch)`, the
  same call a detection makes. `audio-start` carries `wake: "word"|"touch"` (none on a
  follow-up). The Core only records it (`TurnTiming.wake`, the Conversations chip).
- **Mute button** (Echo Show 8 gen 1): a hardware gate (`amazon-gating`) that cuts mic and
  camera; its input event is `KEY_POWER`, never `KEYCODE_MUTE`. The engine polls
  `/sys/devices/platform/amazon-gating/state` each second (non-zero = muted) →
  `micMuted` → "Mic off" chip, no wake word, no touch turn. The `KEYCODE_MUTE` handler
  (toggles `muteButtonOff`) is kept for other builds.
- **Mic pause in the dark** ("In the dark: turn screen and mic off", `sleepDarkOff`):
  `lightsOut = sleepDarkOff && sleepFace == blackout && effectiveRoomDark` (the camera as a
  lux sensor, or the night window for a covered camera on the schedule); `micPaused =
  lightsOut` → `set_mic_paused`. The engine closes capture only while idle
  (`engine/mic_pause.rs`) and reopens it itself for a touch request or a turn; 3 failed
  reopens in a row restart the engine. A touch reopens the mic on pointer-down (the peek
  ends the blackout), so press-and-hold still talks. The Dim red clock look never pauses
  the mic. `micOff` (muted or paused) is display-only; only `micMuted` blocks a touch turn.

## 5. Alarms (#212)

- **Model:** `SharedAlarm` in `anamanti-protocol/src/alarm.rs`: id, label, hour/minute,
  `days` bitmask (Mon = bit 0) or a one-off `date`, enabled, sound, gentle, sunrise,
  briefing, `snooze_mins`, `after_ms`, `snoozed_until_ms`, device_id/display/own. The pure
  rules (`next_occurrence`, `status_at`, `settle`, `apply_action`, `skip_next`) are shared
  by Core and display.
- **Where it lives:** the Core owns the household list (`timer/alarm.rs`, saved with the
  timers in `timers_path`, max 64). Every display gets it on its `role=timers` channel
  (`anamanti-alarms`); the ringing display saves it to `<app support>/alarms/alarms.json`
  and schedules it itself (`rust/src/engine/alarm.rs`), so it **rings with the Core off**
  and after a reboot. Snoozes/stops made offline go up as `anamanti-alarm-actions` when the
  Core is back (idempotent).
- **Default target** (voice / `set_alarm`, `alarm_place`): the display named in the
  request; else the speaking display if it is a Bedroom; else the household's first
  Bedroom display (by name); else the speaking display. The Alarms screen on a display adds
  alarms to that display; the admin page needs an explicit display.
- **DST:** local wall-clock time. A time that doesn't exist (spring forward) rings at the
  first valid minute after the gap; a repeated time (fall back) rings once, the first time.
- **Ringing:** at most 30 min unanswered (`RING_LIMIT_MS`). The ringing screen is one big
  Snooze (a slap anywhere snoozes); Stop needs a 1 s hold or a swipe. Snooze length is per
  alarm (default 10 min); snoozing again only moves the ring later. Stop ends the
  occurrence: a repeating alarm keeps its next one, a one-off switches off.
- **Voice** (needs the Core; offline only touch works): the zero-model alarm fast path
  (`orchestrator/alarm.rs`, en/pt-BR/fr-CA) handles snooze/stop **only while an alarm rings** (or, for stop, is snoozed here). A
  **bare** "stop" / "turn it off" only reaches an alarm ringing on the display spoken to;
  "stop the alarm" / "I'm up" reaches any display's. "Snooze" from another display does
  snooze a ringing alarm elsewhere. Tools: `set_alarm`, `list_alarms`, `cancel_alarm`,
  `skip_next_alarm`, `pause_alarms_until`.
- **Sounds:** Bell, Chime, Beeps, or **Play my music** (household Spotify resume or radio;
  the Bell after 10 s without music, `MUSIC_FALLBACK`, also with the Core off).
- **Gentle wake** (default on): a tone starts at 12% and reaches full over 45 s
  (`GENTLE_FLOOR`, `GENTLE_RAMP`); Spotify starts at 10% and steps back to the listener's
  volume (no ramp for radio). Alarm sound never takes the sleep-hours reply gain.
- **Sunrise** (optional): 10 min before, the screen leaves the sleep face and fades up
  (§3).
- **Morning briefing** (optional): after a stop the display sends `anamanti-briefing`; the
  Core speaks a templated briefing (time/date, weather, first 3 calendar items, the
  household's timer count, alarms still to come) in the household's `language.default`
  (en / pt-BR / fr-CA), not the language of the "stop". No LLM. Not after a snooze or a
  30-min give-up. Before speaking, the Core asks the DND spoken-push gate in its
  after-an-alarm form (`DndService::speech_gate_after_alarm`, §6, via
  `timer::briefing::for_display`). A DND that is **only sleep hours doesn't count**: the
  alarm ended the night, and a bedroom alarm is usually stopped inside sleep hours. While
  the display is in a manual DND, a meeting or the household quiet time the briefing is
  **skipped** — the Core answers with a bare `audio-stop`, so nothing plays and nothing is
  held for later. The alarm itself has already rung. When it is spoken, it is played at
  the reply gain, so 0.35 during sleep hours.

## 6. Do not disturb (#213)

**Inputs**, combined only in `resolveDnd` (`lib/src/engine/dnd.dart`) →
`AssistantState.dnd`:

| Input | Source |
|---|---|
| Manual | moon button / Settings → Display → Do not disturb (1 h, 2 h, until off), or voice (`do_not_disturb` tool → `anamanti-dnd`, max 24 h). Saved in settings. |
| Meeting | "I'm in a meeting" toggle (ends after 1 h; by voice default 60 min), or a household calendar event happening now (`anamanti-agenda` `now`, pushed every 5 min when a web calendar is configured; the display also promotes the next event when it starts) when *Calendar events are meetings* is on |
| Sleep hours | `sleepActive` (§3) |
| Household quiet time | set on the Core (admin page Music & Devices → Displays: 30–180 min; or voice `quiet_time_start`, default 60 min), clamped to 12 h, saved in `dnd_path`, pushed to every display as `anamanti-quiet-time` |

**Precedence** (first match wins):

1. Manual **ON** (until its end time or turned off) → DND, reason `manual`.
2. Household quiet time → DND, reason `quiet_time`. A display's manual off can't end it.
3. Manual **OFF** → not in DND, until the schedule next changes (turned off during sleep
   hours = off until they end; the next night is DND again).
4. Meeting → DND, reason `meeting`.
5. Sleep hours → DND, reason `sleep_hours`.
6. Otherwise off. Expired manual settings and meeting toggles are cleared by the controller.

**What DND does:**

- **The Core holds banners** (`crate::dnd::DndService` via `NotificationService::notify`):
  non-`alert` pushes for a display in DND go to a queue saved in `dnd_path`
  (`anamanti_dnd.json`), max 50 per display (oldest dropped and counted), items older than
  7 days dropped. Only displays with a live notify channel are routed, so nothing is held
  for a display that is offline. Routing is one critical section, so a push racing a DND change isn't
  stranded. The Core applies the quiet time itself at once.
- **One summary** when DND ends: a visual `info` banner "While you were busy: N
  notifications" with expandable `items` (never spoken), on the display's DND update, a
  reconnect, the end of quiet time, or the next push (the Core has no timer for a
  display's own `until_ms`). Requeued if it can't be delivered. Stays 2 min; ordinary
  banners wait behind it.
- **Alert override:** `priority = "alert"` always goes through at once, never flushes the
  queue, and wakes the screen (`alertShowing` → out of the sleep face and night dimming).
  No real producer sends alerts yet (only the admin test notification).
- **Timers:** the bell still rings; the spoken "Time's up" is skipped
  (`engine/dnd.rs::speaks_announcements`). Alarms have no spoken announcement and their
  sound is unaffected; the optional morning briefing is skipped, unless the DND is only
  sleep hours (it goes through `speech_gate_after_alarm`, below; §5).
- **Wake word:** untouched (its own setting, §4).
- **Spoken-push gate** (the alarm's morning briefing; later #214, spoken notifications,
  announcements):
  `DndService::speech_gate(device_id, priority, lang, now_ms)` → `Allow` or
  `Busy { message, until_ms }` ("Office is in do-not-disturb.", localized via
  `lang::phrases::dnd_busy`). `alert` and displays that never reported are allowed.
  `speech_gate_after_alarm` (the briefing) also allows a DND that is only sleep hours.
- **On screen:** a lavender moon in the status chip; the state line in Settings and the
  moon menu ("In a meeting until 3:30 PM").

**Backward compatibility:**

- Older display (no `dnd`, no `room_mode`): never busy on the Core (quiet time isn't
  applied to it either), banners go straight through, `speech_gate` allows, a summary
  shows as plain title + body; alarms fall back to the speaking display. The voice DND
  tool still confirms, though that display ignores `anamanti-dnd`.
- Older Core (ignores `dnd`/`room_mode`, never sends `anamanti-quiet-time`): the display
  holds non-`alert` banners itself while in DND, until it first hears a quiet-time push.

## 7. What wins when

| Situation | Result |
|---|---|
| Alarm rings during sleep hours + DND + mic paused in the dark | `alarmRinging` wakes the screen: sleep face and blackout end, the mic reopens, the backlight fades up (3 min, or the 10-min sunrise). Tone ramps up (gentle wake), no reply gain. The wake word listens if its mode is *Off during sleep hours*; it stays off for *Off (touch only)* (the Bedroom default: tap to snooze, hold to stop), a meeting or a muted mic. DND stays on: banners are still held. The morning briefing after Stop still plays (at 0.35): sleep-hours DND doesn't block it (`speech_gate_after_alarm`); a manual DND, a meeting or quiet time would. |
| `alert` banner at night (sleep hours, DND, dark) | Goes through the Core's hold, wakes the screen out of the sleep face (backlight fades up), so the mic reopens too. Other banners stay held. |
| `info`/`reminder` banner at night | Held on the Core; one summary when sleep hours (DND) end. |
| Touch during Blackout | Pointer-down: peek clock 10 s at 0.02, mic reopens (if paused). Hold 500 ms: a turn, shown at the peek backlight, ring hidden, reply at 0.35. Then back to Blackout. |
| Wake word in a Bedroom (defaults), day or night | Not heard (inference off; at night in the dark the mic is closed too). Use touch. |
| Room talk sounds like the wake word, Bedroom, afternoon | Nothing: touch only at all hours, so no false wake. |
| Bedroom touch turn, the reply asks a question | The mic reopens once for the answer (the follow-up cue shows). After that answer is replied to, the mic stays closed until the next touch. |
| Timer ends during DND | Bell rings, no "Time's up" voice. Screen wakes (`alarmRinging`). |
| User turns DND off during sleep hours | Off until sleep hours end; next night DND again. |
| User turns DND off during quiet time | Still in DND (quiet time wins over a manual off). |
| Manual DND on, then quiet time ends | Still in DND until the manual setting ends. |
| Office calendar meeting now | DND on (reason meeting); wake word off if *Off during meetings*. |
| Mute button pressed | `micMuted`: no wake word, no touch turn, "Mic off" chip. Alarms still sound (playback is separate). |
| "Stop" said in the kitchen while the bedroom alarm rings | Not the alarm (bare stop is scoped to this display); "stop the alarm" or "I'm up" stops it. |

## 8. Reference

**Protocol** (`anamanti-protocol/src/lib.rs`, `dnd.rs`, `alarm.rs`):

| Frame / field | Direction | Purpose |
|---|---|---|
| `anamanti-hello` `data.room_mode`, `data.dnd` | display → Core (notify channel) | room, DND at connect |
| `anamanti-dnd-update` `data.dnd` | display → Core (notify) | DND changed |
| `anamanti-quiet-time` `data.until_ms` | Core → display (notify) | household quiet time |
| `anamanti-dnd` `data.set` = `dnd`\|`meeting`, `on`, `until_ms?` | Core → display (turn socket) | voice DND / meeting command |
| `anamanti-notify` `data.items[]`, `data.dropped` | Core → display | the "While you were busy" summary |
| `anamanti-agenda` `data.next`, `data.now` | Core → display (weather channel) | clock face event, meeting signal |
| `audio-start` `data.wake` = `word`\|`touch` | display → Core | how a turn started |
| `anamanti-alarms`, `anamanti-timers` | Core → display (timers channel) | the household lists |
| `anamanti-alarm-actions`, `anamanti-timer-dismiss` | display → Core (timers) | snooze/stop, dismissals |
| `anamanti-alarm-edit` → `anamanti-alarm-result` | display ↔ Core | Alarms screen edits |
| `anamanti-briefing` | display → Core | morning briefing (answered with audio, or a bare `audio-stop` in DND other than sleep hours) |

**Display (Flutter)** — `anamanti-display/lib/`:

- `src/engine/room_mode.dart` (room defaults, `IdleScreen`), `src/settings/app_settings.dart`
  (`withRoomMode`), `src/settings/settings_store.dart`
- `src/engine/assistant_controller.dart` (`AssistantState`: `sleepActive`, `sleepFace`,
  `effectivePresent`, `wakeWordListening`, `lightsOut`, `micPaused`, `inMeeting`, `dnd`,
  `alarmRinging`, `alarmSunrise`, `alertShowing`, `screenAwake`)
- `src/engine/sleep_hours.dart`, `src/engine/night_schedule.dart`,
  `src/engine/screen_brightness.dart` (`sleepBacklightFor`, sunrise)
- `src/engine/wake_word_mode.dart`, `src/engine/dnd.dart`, `src/engine/alarm_data.dart`,
  `src/engine/notification_controller.dart`
- `src/ui/ambient_screen.dart` (gestures, sleep overlay), `src/ui/alarm_ringing_view.dart`,
  `src/ui/alarms_screen.dart`, `src/ui/dnd_controls.dart`, `src/ui/settings/*`

**Display (Rust)** — `anamanti-display/rust/src/`:

- `engine/mod.rs` (touch request, `WAKE_LISTEN`, `MIC_PAUSE`), `engine/net.rs`
  (`on_wake_word`, `stamp_turn`), `engine/mic_pause.rs`, `engine/mic_state.rs`
- `engine/alarm.rs`, `engine/timer.rs`, `engine/dnd.rs`, `wyoming/notify.rs`,
  `api/engine.rs` (`start_touch_turn`, `set_wake_word_listening`, `set_mic_paused`,
  `set_do_not_disturb`, `snooze_alarm`, `stop_alarm`, `set_alarm_store_dir`)

**Core** — `anamanti-core/src/`:

- `dnd.rs` (`DndService`, `speech_gate`, `MAX_HELD`, `MAX_HELD_AGE_MS`), `notify.rs`
  (`NotificationService`), `server.rs` (hello handling)
- `timer/alarm.rs` (`alarm_place`, `display_room_seen`), `timer/briefing.rs`,
  `orchestrator/alarm.rs` (fast path), `llm/rig/tools/dnd.rs` (`do_not_disturb` tool)

## 9. Still to check on the device

Tracked in [`TODO.md`](./TODO.md) §6b-touch, §6b-bedroom, §6b-alarms and §6a, and in
[`TouchToTalkPlan.md`](./TouchToTalkPlan.md) ("Still to confirm on the device", "Still to
check at night"):

- Mute button: does the gate file read `1`, and does a press send `KEY_POWER`?
- Long-press feel on hardware; "In the dark" in a real dark bedroom; by-eye darkness at
  step 1/255.
- Reply gain 0.35 and the 3-min sunrise; gentle ramp, tones and briefings (pt-BR, fr-CA);
  "Play my music" with and without the Core.
- DND end to end (held test notification, summary, alert, Core restart).
