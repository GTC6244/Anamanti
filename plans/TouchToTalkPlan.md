# Touch to talk + per-display wake-word switch (issue #206)

Built 2026-12-09. Office and bedroom displays need to be usable without their wake word:
the desk display must not wake during calls, and the bedside display must not wake from
the TV or from talking in your sleep.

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
- **Settings → Listening → Wake word → "Listen for the wake word"**: *Always on* /
  *Off (touch only)* / *Off during meetings* / *Off during sleep hours*. Per display, live
  (no engine restart). Picking a room applies a default: Kitchen = Always on, Office =
  Off during meetings, Bedroom = Off during sleep hours.
- A small **mic-off glyph** sits beside the status chip while the wake word is off. While
  Android has cut the mic, the chip says **"Mic off"** instead of the healthy dot, and a
  touch doesn't start a turn (nothing could be heard).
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
- **`audio-start.wake`.** Every ordinary turn's `audio-start` carries `wake: "word"` or
  `wake: "touch"` (`WyomingEvent::with_wake`, `protocol::wake_source`); a follow-up turn
  carries none (it has its own `followup` marker). All turn stamping goes through
  `engine::net::stamp_turn`, so the two frames can differ only in `wake` (pinned by the
  Rust test `a_touch_start_sends_the_wake_word_audio_start_marked_touch`). The Core reads
  it into `TurnStart.wake` → `TurnTiming.wake` in the chat log, and Conversations shows a
  "Touch" / "Wake word" chip. Optional on the wire: old displays and Cores interoperate.
  `wake_source` reads only `"word"` / `"touch"`; any other value counts as absent, so a
  display can't write an arbitrary string into the Core's log or chat log.
- **Wake word off = no inference.** `set_wake_word_listening(bool)` (FRB, sync, global,
  survives engine restarts). While off the loop skips `detector.push_audio` entirely (no
  `tract` passes) and only emits plain level events; capture keeps running so a touch
  streams at once. The wake-word wizard's Test step and the sample recorder still run
  inference. When listening resumes the detector and the gate are reset so no score
  straddles the gap. The trace logs `wake_listen 0/1`.
- **One resolver.** `AssistantState.wakeWordListening` = mode allows it (meeting / sleep
  hours) && !micMuted && !muteButtonOff. The controller pushes it to the engine on every
  change (`_syncWakeListening` in `_emit`) and once on start. The wake trace's state line
  gains ` wake=off` / ` mic=muted`.
- **Meetings hook (#213).** `AssistantState.inMeeting`, set through
  `AssistantController.setInMeeting(bool)`, read via `AssistantController.inMeeting`.
  Nothing sets it yet, so *Off during meetings* behaves like *Always on* until #213 adds
  the manual "in a meeting" toggle and "a calendar event is happening now".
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

- The backlight is `/sys/class/leds/lcd-backlight` (0–255; 255 at full now). The display
  reports `mScreenBrightnessRangeMinimum=0.0` and keeps `mScreenState=ON` under a window
  override, so the blackout's `screenBrightness = 0.0` (`BRIGHTNESS_OVERRIDE_OFF`) is a
  **brightness**, not a power state: the panel stays on, `FLAG_KEEP_SCREEN_ON` holds and
  the activity is not stopped, so the mic keeps capturing. On Android 11 a 0.0 float maps
  to the lowest *on* backlight step (expected `1`, not `0`).
- **Still to check by eye at night** (can't be seen over adb): read
  `/sys/class/leds/lcd-backlight/brightness` during blackout (expect 1), check the
  panel with a phone camera on night exposure, and confirm the wake trace shows
  `sleep=blackout brightness=0.00` lines with `n>0` (mic still delivering). This device
  had no sleep-hours night in its trace yet (the #211 build arrived on 2026-12-09).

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
