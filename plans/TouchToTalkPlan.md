# Touch to talk + per-display wake-word switch (issue #206)

Built 2026-12-09. Office and bedroom displays need to be usable without their wake word:
the desk display must not wake during calls, and the bedside display must not wake from
the TV or from talking in your sleep.

See also [`DisplayModes.md`](./DisplayModes.md): how this fits with the Room setting,
sleep hours, alarms and do not disturb.

## What a user sees

- **Press and hold anywhere** on the ambient screen to talk. It works over the photos, the
  clock face, full-screen modes, and during sleep hours (the turn lifts the sleep face;
  the bright listening ring stays muted at night, as for a wake-word turn).
- A **mic button** appears beside the settings gear after a touch (same reveal and the
  same "hidden behind full-screen widgets" rule as the gear).
- A **single tap keeps its meaning** (reveal the controls; the sleep peek) and a
  **horizontal swipe still pages the slideshow**. The gesture arena decides: a moving
  finger goes to the slideshow's drag, a short touch to the tap, a still hold (500 ms) to
  the long-press. The one exception: while the assistant's reply is audible
  (`audioPlaying` / `speaking`), **any tap barges in**.
- **Touch to stop listening** (2026-12-23): otherwise, while the display is listening
  (the blue listening ring's `AssistantState.listening`: wake word, touch or follow-up
  listen, through end-of-speech), **a tap stops listening**: the ring goes at once and
  the Core acts on nothing it heard (no fast path, memory write or LLM). It works with
  the ring hidden too (ring off, sleep hours). Long-press still starts a turn. For 4 s a
  silent note takes the ring's place (not in sleep hours, like the ring):
  "Stopped listening" over "I'll wake again when you ask." (wake word listening), "Turn
  the microphone back on when you need me." (mic muted) or "Touch and hold the screen
  when you need me." (touch only).
- **Settings → Listening → Wake word → "Listen for the wake word"**: *Always on* /
  *Off (touch only)* / *Off during meetings* / *Off during sleep hours*. Per display, live
  (no engine restart). Picking a room applies a default: Kitchen = Always on, Office =
  Off during meetings, Bedroom = **Off (touch only)** at all hours. (Bedroom was *Off
  during sleep hours* in display 1.0.36; a Bedroom display then caught room talk as wake
  words in the afternoon, so it is touch only now, and a 1.0.36 settings file still on
  that default is upgraded once on load; see `DisplayModes.md` §2.) *Off (touch only)*
  stays off even while an alarm rings.
- A small **mic-off glyph** sits beside the status chip while the wake word is off. While
  Android has cut the mic, the chip says **"Mic off"** instead of the healthy dot, and a
  touch doesn't start a turn (nothing could be heard).
- **In the dark: screen and mic off** (Settings → Display → Night, under Sleep hours; on
  by default in the Bedroom): with the Blackout look, once the room is dark the mic
  closes too and the backlight stays at its lowest. The panel can't go fully dark and
  still feel a touch (measured, below). A touch reopens the mic as the dim clock shows,
  and press-and-hold still talks.
- **No Core:** a touch shows the normal offline state. With no engine running it shows at
  once; otherwise the turn runs discovery like a wake-word turn and ends `Disconnected`
  ("no Wyoming host") → Offline, never stuck listening.

## How it works

- **One path for both starts.** `start_touch_turn()` (FRB, sync) sets a flag the engine
  loop serves on its next pass (before the empty-ring `continue`): it emits `TouchTurn`
  and calls `Network::on_wake_word(WakeSource::Touch)`, the same function a detection
  calls with `WakeSource::Word`. So a touch also barges in exactly like the wake word
  (playback flushed, `anamanti-interrupt`, restart), and a barge-in restart keeps the
  source that triggered it (`pending_wake`). It returns `false` when no engine is running.
- **Stop listening.** `stop_listening()` (FRB, sync; `AssistantController.stopListening`,
  wired as `AmbientScreen.onStopListening`) flushes playback, sends `anamanti-interrupt`
  and closes the turn socket with **no** barge-in restart and no follow-up; the
  controller sets the phase to idle. The Core sees the device close mid-listen and drops
  the turn (`Listen::DeviceClosed` → `TurnOutcome::Disconnected`). If its VAD had
  already finalized STT (it no longer reads the device then), the **device
  acknowledgement handshake** catches it: after relaying the transcript the Core waits
  ≤ `DEVICE_ACK_TIMEOUT` (≈500 ms) for the device's `audio-stop` (sent by every display on
  the transcript); an `anamanti-interrupt` or a closed socket (`DeviceAck::Stopped`) drops
  the turn as `Disconnected` before any fast path, System-1 or the LLM; a client that
  never acks (`NoAck`) proceeds after the cap (`confirm_device_kept_turn`,
  `orchestrator/vad_loop.rs`; architecture.md §4). No new wire frame, but it is a Core
  change: redeploy the Core and the displays (an old Core works with new displays but
  keeps the race).
- **`audio-start.wake`.** Every ordinary turn's `audio-start` carries `wake: "word"` or
  `wake: "touch"` (`WyomingEvent::with_wake`, `protocol::wake_source`); a follow-up turn
  carries none (it has its own `followup` marker). All turn stamping goes through
  `engine::net::stamp_turn`, so the two frames can differ only in `wake` (pinned by the
  Rust test `a_touch_start_sends_the_wake_word_audio_start_marked_touch`). The Core reads
  it into `TurnStart.wake` → `TurnTiming.wake` in the chat log, and Conversations shows a
  "Touch" / "Wake word" chip. Optional on the wire: old displays and Cores interoperate.
  `wake_source` reads only `"word"` / `"touch"` (trimmed); any other value counts as absent, so a
  display can't write an arbitrary string into the Core's log or chat log.
- **Follow-ups with the wake word off.** The Core's `anamanti-listen` after a reply is
  honoured only to depth 1 while the wake word is off (`engine::net::follow_up_allowed`):
  the one follow-up after a touch turn belongs to it, a deeper one needs a new touch
  (DisplayModes.md §4, issue #231).
- **Wake word off = no inference.** `set_wake_word_listening(bool)` (FRB, sync, global,
  survives engine restarts). While off the loop skips `detector.push_audio` entirely (no
  `tract` passes) and only emits plain level events; capture keeps running so a touch
  streams at once. The wake-word wizard's Test step and the sample recorder still run
  inference. When listening resumes the detector and the gate are reset so no score
  straddles the gap. The trace logs `wake_listen 0/1`.
- **One resolver.** `AssistantState.wakeWordListening` = mode allows it (meeting / sleep
  hours; sleep hours don't count while an alarm rings, so "snooze" is heard) && !micMuted
  && !muteButtonOff. The controller pushes it to the engine on every
  change (`_syncWakeListening` in `_emit`) and once on start. The wake trace's state line
  gains ` wake=off` / ` mic=muted`.
- **Meetings hook (#213, filled).** `AssistantState.inMeeting` is now a getter: the manual
  "I'm in a meeting" toggle (`AssistantController.setMeeting` / `setInMeeting`, touch —
  the moon button, Settings → Display → Do not disturb — or voice) or, where calendar
  events count as meetings (on by default in the Office room), a household calendar event
  happening now (the `now` of the Core's `anamanti-agenda` push). *Off during meetings*
  follows it. The same signal is one of do-not-disturb's inputs; DND itself never touches
  the wake word.
- **Mic state.** `engine/mic_state.rs` collects three OS signals arriving on the wake-trace
  JNI call: `mic_silenced` (12, this app's recording silenced), `mute_key` (13, the app
  received `KEYCODE_MUTE`) and `mic_muted` (14, `AudioManager.isMicrophoneMute`, from the
  `ACTION_MICROPHONE_MUTE_CHANGED` broadcast). It also polls the Echo Show's hardware gate
  file (below). The engine emits `MicMuted` ("muted"/"live" on `recipe_action`) and
  `MuteButton` (toggles `muteButtonOff`, not persisted).

## Hardware Mute button spike (Echo Show 8 gen 1 "crown", LineageOS 18.1 / Android 11, 2026-12-09)

Read over adb (no button presses were possible remotely):

- `getevent -pl`: input devices are `gpio-keys` (`KEY_VOLUMEDOWN`, `KEY_VOLUMEUP`,
  `SW_CAMERA_LENS_COVER`), `mtk-kpd` (no keys), `fts_ts` (touch), `gating`
  (**`KEY_POWER` only**), plus sensors. No device reports `KEY_MUTE` / `KEY_MICMUTE`, so
  **Android never sees `KEYCODE_MUTE`** on this device (and Android has no separate
  `KEYCODE_MIC_MUTE`; `KEYCODE_MUTE` is the mic mute).
- The `gating` device is Amazon's **`amazon-gating`** platform driver
  (`/sys/devices/platform/amazon-gating`). Its device-tree `input_event` child has
  `label = "mute"`, GPIO 47, 50 ms debounce, `wakeup-source`, and **`linux,code = 0x74`
  (116, `KEY_POWER`)**. It uses `Generic.kl`, which maps 116 → Android `POWER`. So the Mute
  button cuts the mic/camera **in hardware** and, if its input event fires, Android sees a
  **POWER** key press — which would turn the screen off and block the mic until a touch.
- The driver exposes `state` (`-r--r--r--`, SELinux label `sysfs`, the ROM is permissive):
  it reads `0` with the mic live. The engine now polls it about once a second
  (`MicWatch`, Android only, skipped when the file is missing); non-zero counts as muted.
- `mic_silenced` in the on-device wake trace fires when the activity stops (backgrounded,
  e.g. the adb authorization dialog on 2026-12-09 11:36), not from the Mute button, so it
  only shows "Mic off" while the app is off screen anyway.
- `SW_CAMERA_LENS_COVER` on `gpio-keys`: the camera privacy slider is a real switch. Apps
  can't read input switches, so the covered-camera detection (#211) keeps using luma.

**Still to confirm on the device (needs someone to press the button):**

1. With the red light on, does `cat /sys/devices/platform/amazon-gating/state` read `1`?
   (If it reads something else, flip the check in `mic_state.rs`.) The app's status chip
   should show "Mic off" within a second.
2. Does a press emit `KEY_POWER`? Run `adb shell getevent -lt /dev/input/event0` and
   press Mute. If it does, check whether the screen turns off (`dumpsys power | grep
   mWakefulness`). If it does turn off, the fix is a key-layout overlay for the `gating`
   device (`/vendor/usr/keylayout/gating.kl` mapping 116 to `MUTE`, a ROM change) or
   ignoring it in the ROM's window manager. The app cannot intercept POWER.
3. `KEYCODE_MUTE` handling in `MainActivity.dispatchKeyEvent` is kept for other builds;
   on crown it never fires.

## Sleep-hours darkness (issue #211, checked 2026-12-09)

- The backlight is `/sys/class/leds/lcd-backlight` (0–255; MediaTek `leds-mt65xx`,
  device-tree `led_mode = 5`, display BLS PWM). There is no `/sys/class/backlight`. The
  display reports `mScreenBrightnessRangeMinimum=0.0` and keeps `mScreenState=ON` under a
  window override, so the blackout's `screenBrightness = 0.0` (`BRIGHTNESS_OVERRIDE_OFF`)
  is a **brightness**, not a power state: the panel stays on, `FLAG_KEEP_SCREEN_ON` holds
  and the activity is not stopped.

## In the dark: screen and mic off (#206 follow-up, measured 2026-12-09)

User request: in a dark room the screen should be fully off and the mic off, but a touch
must still wake it. Setting: **Settings → Display → Night → Sleep hours → "In the dark:
turn screen and mic off"** (`AppSettings.sleepDarkOff`, `settings-sleep-dark-off`; on by
default in the Bedroom room, and for older saved bedroom settings; only with the Blackout
look).

### Can the app switch the backlight fully off and keep touch? No (measured)

Echo Show 8 "crown", LineageOS 18.1 / Android 11, SELinux permissive, over adb:

| What | Backlight read back (`/sys/class/leds/lcd-backlight/brightness`) | Touch |
|------|------|------|
| App window `screenBrightness = 0.0` (`BRIGHTNESS_OVERRIDE_OFF`, the blackout; `mScreenBrightnessOverrideFromWindowManager=0.0`) | **1** | live |
| `cmd display set-brightness 0` (same framework path, no override) | **1** (0.004 → 2, 0.02 → 6, 0.1 → 26) | live |
| `Settings.System.SCREEN_BRIGHTNESS = 0` (stored as float -1.0, then clamped) | **1** | live |
| Root `echo 0 > …/brightness` (adb root only) | **0** | live (no fb blank) |
| Screen off (`KEYCODE_SLEEP`) | n/a, panel blanked | **dead**: `fts_ts` gets `FB_EARLY_EVENT_BLANK` and suspends; `TP Ready` only after unblank |

- Android 11 maps brightness float [0, 1] to int [1, 255]; int 0 is reserved for display
  OFF (`BrightnessSynchronizer`, `LightsService`). No public API reaches 0 while the
  display is on.
- The sysfs node is `system:system 0664`. The app runs as `u0_a147` (not in `system`), so
  `echo 0 >` fails with **Permission denied** (checked with `run-as` on a debug build);
  SELinux being permissive doesn't help.
- Screen off suspends the touch controller (`fts_ts` `fb_notifier_callback`), and the ROM
  has no double-tap-to-wake (no LineageOS touch HAL, `double_tap_to_wake` = null). A
  screen-off screen can't be woken by a touch, and it stops the activity (no mic, and
  the keyguard appears on wake).
- **Result:** the darkest state an installed app can reach is **backlight step 1 of 255
  with an all-black frame**, which the blackout already uses. It is not fully off. A
  truly-off backlight with a live touch panel would need the ROM: a system/privileged
  app (e.g. in `system` group, or a `lights` HAL client) or a vendor overlay. Not done.

### Mic off (built)

- `AssistantState.lightsOut` = setting on && `sleepFace == blackout` && `effectiveRoomDark`
  (the camera lux sensor, or the night window for a covered camera on the schedule).
  `micPaused` = `lightsOut`, pushed by the controller through `set_mic_paused` (FRB,
  sync, global like `set_wake_word_listening`; re-sent on every engine start).
- **Engine** (`engine/mic_pause.rs`, a small state machine over a `Capture` seam): while
  asked and idle, the loop **closes capture**: `MicBridge.stopRecording()` releases the
  `AudioRecord` (the HAL shim logs `mic PCM closed`), or the cpal stream is paused. It
  reopens it when the display asks, or by itself when it is busy: a touch-to-talk request
  (served right after the mic reopens), a turn in flight, or wake-word practice. Only a
  pause that worked counts as paused. A failed pause or reopen is retried after 1 s
  (`engine_error mic_pause_failed` / `mic_resume_failed`). After 3 failed reopens in a row
  the engine gives up (`engine_error mic_resume_gave_up`): it sends an `Error` event and
  stops, so the controller restarts it with backoff and the new engine opens the mic
  afresh, instead of running on with a dead mic the display thinks is open. Detector and
  gate are reset on reopen. The trace notes `mic_paused 1` /
  `mic_paused 0 ms=<reopen time>`, and the state line ` mic=paused`.
- **Touch:** the shell's pointer-down calls `noteTouch()`, so the peek clock and the mic
  reopen on the finger going down, not on lift. A long-press then starts the turn as
  usual. The status chip and the mic button show the mic-off state for `micOff`
  (`micMuted || micPaused`); only `micMuted` blocks a touch turn. In practice nothing is
  drawn while the mic is paused (the blackout covers it), and a touch reopens the mic
  before anything shows.
- **Alarms:** a ringing timer/alarm makes the screen awake, so the blackout and
  `lightsOut` end. The screen lights and the mic reopens. Timer bells play through
  playback, which is never paused.
- The red clock look keeps its mic and its look. It is meant to be seen.

### On-device check (debug build, 2026-12-09)

Room darkness was forced in a throwaway build (`lightsOut` without the lux check; not
committed), because the room was lit. The night window was set to cover noon. Touches
were injected at the driver with `sendevent` on `/dev/input/event2` (`fts_ts`), seen by
`getevent -lt`:

- Lights out: override `0.0`, backlight **1**, `mWakefulness=Awake`, no `fts_ts`
  suspend in `dmesg`. ~3 s after the engine started, `MicBridge: stopped` and the HAL shim
  logged `mic PCM closed`.
- Touch: `startRecording` ran within ~0.1 s of the finger going down, and the HAL reopened
  the mic about 0.25 s later. The backlight went to **6** (the 0.02 peek). The first
  touch after install was slower, about 1 s (debug-build warm-up).
- Long-press (1.2 s hold): the mic was open about 0.45 s before `TOUCH TURN` fired. The
  turn connected and streamed (`turn: streaming mic to STT`).
- 10 s after the peek (and after a turn ended) the mic closed again and the backlight
  went back to **1**.

**Still to check at night:** that the camera's dark verdict triggers it in a real dark
bedroom, by eye with a phone camera, and that the wake trace shows `mic=paused` with
`n=0` lines.

## Tests

- Rust (display): `engine::net::tests` (touch vs word `audio-start`, follow-up has no
  `wake`, restart source), `engine::mic_state::tests` (signals + gate file),
  `engine::gate` reset. Protocol: `wake_source_is_stamped_and_read_back`,
  `golden_touch_audio_start`. Core: `TurnStart` parses `wake`;
  `tests/pipeline.rs::the_chat_log_records_how_each_turn_was_started`.
- Flutter: `test/touch_to_talk_test.dart` — long-press starts a turn, a single tap only
  reveals the controls (and the mic button works), the slideshow swipe still pages, a tap
  during a reply barges in, a long-press during sleep hours, no gesture without `onTalk`,
  offline fallback, mode resolution + what reaches the engine, muted mic, Mute key,
  status chip, settings round-trip + room defaults, wake-trace line.
  `test/lights_out_test.dart`: the `lightsOut` resolver (setting, blackout, dark room,
  covered camera, peek / turn / alarm lift it), what reaches `set_mic_paused` and when
  (dark room, touch, end of the peek, alarm), touch to talk while the mic is closed,
  the status chip, the trace line, settings round-trip + room / legacy defaults.
  `settings_screen_test.dart`: the switch and its Blackout-only enablement.
- Rust: `engine::mic_pause::tests` (pause only while idle, reopen on request or when
  busy, a reopened `AudioRecord`'s new rate, a failed pause stays open and is retried,
  retry after a failed reopen, give up after 3 failed reopens in a row, a good reopen
  resets the count), driven through a fake `Capture`.
