// Device-local settings persisted on the Echo Show (Plan.MD §3, Phase 6).
//
// These are the settings the *device* owns and applies locally: the wake word and
// its confidence thresholds (handed to the native engine as a
// [WakeWordConfig]) and the idle photo source (local vs a linked Google folder).
//
// The remotely-managed settings — LLM backend, model, and TTS voice — live on the
// Mac orchestrator and are read/changed over the control protocol
// (`OrchestratorClient`), not stored here.

import 'package:flutter/foundation.dart';

import 'package:anamanti_display/src/engine/dnd.dart';
import 'package:anamanti_display/src/engine/night_schedule.dart';
import 'package:anamanti_display/src/engine/room_mode.dart';
import 'package:anamanti_display/src/engine/sleep_hours.dart';
import 'package:anamanti_display/src/engine/wake_word_mode.dart';

/// Which idle-screen photo source to use.
///  * [local]   — built-in ambient gradients (offline fallback).
///  * [ambient] — Google Photos via the Ambient API (device-code/QR; partner-gated).
///  * [drive]   — a Google Drive folder (`drive.readonly`; consent on the Mac).
enum PhotoSourceKind { local, ambient, drive }

/// The set of wake words the app offers in settings. These map to openWakeWord
/// `.onnx` classifier files (`<name>.onnx`) in the model dir. Only `hey_jarvis`
/// ships bundled in the app (see `assets/models/`); the others work once the
/// matching classifier is dropped into the model dir — otherwise the engine
/// degrades to capture-only, so the list is safe to show regardless.
const List<String> kAvailableWakeWords = <String>[
  'hey_jarvis',
  'alexa',
  'hey_mycroft',
  'ok_nabu',
];

/// Default base URL the in-app updater fetches `latest.json` and the APK from
/// (plans/UpdaterPlan.md). Points at the Anamanti subpath of the shared Cloudflare
/// R2 bucket (`immediacy-releases`, custom domain `releases.immediacy.app`).
/// Overridable on-device via Settings → Updates. No trailing slash; the Rust side
/// appends `/latest.json`.
const String kDefaultUpdateBaseUrl = 'https://releases.immediacy.app/anamanti';

/// Global on-screen font-scale bounds and step (device-local, voice-controlled via
/// "increase font" / "decrease font"). A single factor applied to **all** ambient
/// text through a root `MediaQuery` [TextScaler]; persisted across reboots. The step
/// is additive so the at-min/at-max edges are exact.
const double kFontScaleMin = 0.85;
const double kFontScaleMax = 1.6;
const double kFontScaleStep = 0.1;

/// Idle-slideshow photo rotation bounds + default (seconds between background
/// photos). Device-local; see [AppSettings.slideIntervalSecs]. The default matches
/// the slideshow's long-standing fixed 10 s cadence.
const int kDefaultSlideIntervalSecs = 10;
const int kSlideIntervalMinSecs = 3;
const int kSlideIntervalMaxSecs = 600;

/// Night-dimming darkness threshold (estimated lux) default + bounds. See
/// [AppSettings.nightDarkLux] (also `WakeWordDefaults.nightDarkLux`).
const double kDefaultNightDarkLux = 8.0;
const double kNightDarkLuxMin = 1.0;
const double kNightDarkLuxMax = 50.0;

/// The version of the saved settings file, stored as `settingsVersion` in
/// `settings.json` by [SettingsStore]. The settings don't record whether a value was
/// picked by the user or set by a room default, so a change to a default that must
/// reach existing displays is done once, as a numbered step in [migrateSettingsJson].
///
///  * 1 (no `settingsVersion`): display 1.0.36 and earlier.
///  * 2: the Bedroom wake word is touch only at all hours. A Bedroom display still on
///    the old Bedroom default, *Off during sleep hours*, moves to *Off (touch only)*.
const int kSettingsVersion = 2;

/// Upgrade a saved settings map to [kSettingsVersion]. Returns the upgraded map (with
/// `settingsVersion` set) and whether it changed, so the caller saves it back and the
/// upgrade runs once. A file already at (or past) the current version is left alone.
///
/// Step 1 → 2: a version-1 file cannot tell the old Bedroom default *Off during sleep
/// hours* from a user who chose it, but the room picker wrote it and a user had no
/// reason to pick the value the room already set, so Bedroom + *Off during sleep hours*
/// is treated as the default and becomes *Off (touch only)*. Any other wake-word
/// setting in a Bedroom (Always on, Off during meetings, Off) was chosen and is kept,
/// as is every other room. After this step the file is version 2, so choosing *Off
/// during sleep hours* again is never overridden.
({Map<String, dynamic> json, bool changed}) migrateSettingsJson(
  Map<String, dynamic> json,
) {
  final saved = json['settingsVersion'];
  final version = saved is int ? saved : 1;
  if (version >= kSettingsVersion) return (json: json, changed: false);
  final out = Map<String, dynamic>.of(json);
  if (version < 2 &&
      out['roomMode'] == RoomMode.bedroom.name &&
      out['wakeWordMode'] == WakeWordMode.offDuringSleepHours.name) {
    out['wakeWordMode'] = WakeWordMode.off.name;
  }
  out['settingsVersion'] = kSettingsVersion;
  return (json: out, changed: true);
}

@immutable
class AppSettings {
  const AppSettings({
    this.orchestratorKey = '',
    this.deviceId = '',
    this.deviceName = '',
    this.roomMode = RoomMode.defaultMode,
    this.idleScreen = IdleScreen.photos,
    this.sleepHoursEnabled = false,
    this.sleepStyle = SleepStyle.defaultStyle,
    this.sleepDarkOff = false,
    this.wakeWordMode = WakeWordMode.defaultMode,
    this.calendarMeetings = false,
    this.dndManual,
    this.meetingManual,
    this.wakeWord = 'hey_jarvis',
    this.threshold = 0.5,
    this.activeThreshold = 0.7,
    this.smoothingWindow = 2,
    this.fireOnPeak = false,
    this.playbackBufferSecs = 30,
    this.captureGainDb = 0.0,
    this.useAudioRecord = true,
    this.platformNs = true,
    this.platformAgc = true,
    this.platformAec = false,
    this.endpointCueEnabled = true,
    this.endpointSilenceMs = 600,
    this.endpointRmsThreshold = 0.012,
    this.listeningRingEnabled = true,
    this.ringReactivity = 1.0,
    this.ringAttack = 0.65,
    this.ringRelease = 0.08,
    this.ringDecay = 0.99,
    this.dimDelaySecs = 300,
    this.nightDimEnabled = true,
    this.nightDarkLux = kDefaultNightDarkLux,
    this.coveredCameraMode = CoveredCameraMode.clock,
    this.nightStartMinutes = kDefaultNightStartMinutes,
    this.nightEndMinutes = kDefaultNightEndMinutes,
    this.slideIntervalSecs = kDefaultSlideIntervalSecs,
    this.fitPhotoWhole = false,
    this.filterPhotos = false,
    this.rejectedPhotoIds = const <String>[],
    this.photoSource = PhotoSourceKind.local,
    this.ambientRefreshToken = '',
    this.ambientDeviceId = '',
    this.ambientLinked = false,
    this.driveRefreshToken = '',
    this.driveFolderIds = const <String>[],
    this.driveFoldersLocal = false,
    this.driveLinked = false,
    this.driveClientId = '',
    this.driveClientSecret = '',
    this.autoUpdateEnabled = true,
    this.updateBaseUrl = kDefaultUpdateBaseUrl,
    this.fontScale = 1.0,
    this.advancedMode = true,
    this.followHouseholdWakeWord = true,
  });

  /// Stable selection key (`instance_id` TXT) of the orchestrator this display is
  /// pinned to. Empty = "Auto" (connect to the first available orchestrator).
  /// Device-local: applied by rebuilding the engine's [WakeWordConfig] and used to
  /// pin the settings-control client to the same Mac.
  final String orchestratorKey;

  /// Stable, globally-unique identifier for this physical display, derived from the
  /// device's Wi-Fi MAC (`anamanti-<12 hex>`, e.g. `anamanti-140ac5942aca`). Minted
  /// once on first run (via the Rust `deviceHardwareId()` call, falling back to a
  /// persisted random id) and sent to the Core in the `anamanti-hello` frame so two
  /// displays on one Core are distinguishable. Never changes once set.
  final String deviceId;

  /// Human-friendly label for this display (e.g. "Kitchen"), editable on the Settings
  /// screen and sent to the Core alongside [deviceId]. Empty until the user names it.
  final String deviceName;

  /// Which room this display is in (Settings → Device → Connection). Sent to the Core on
  /// the notify `anamanti-hello` (`room_mode`). Choosing a room applies its defaults
  /// ([withRoomMode]); the default (kitchen) keeps the long-standing behaviour.
  final RoomMode roomMode;

  /// What the idle screen shows: photos, the clock face, or photos by day and the clock
  /// during the night hours (Settings → Display → Photos). Applied live.
  final IdleScreen idleScreen;

  /// Whether this display has sleep hours (Settings → Display → Night): during the
  /// night hours ([nightWindow]) the screen goes dark, camera motion is ignored, banners
  /// wait, and replies are quieter. Works whether or not the camera is covered.
  final bool sleepHoursEnabled;

  /// What the screen shows during sleep hours: fully black (default) or a dim red clock.
  final SleepStyle sleepStyle;

  /// "In the dark: turn screen and mic off" (issue #206 follow-up): during sleep hours,
  /// with the Blackout look, once the room is dark the microphone closes too (not just
  /// the wake word) and the backlight stays at its lowest. A touch reopens the mic and
  /// shows the dim clock; a ringing alarm still lights the screen and sounds. On by
  /// default in the bedroom ([RoomMode.defaultSleepDarkOff]).
  final bool sleepDarkOff;

  /// When this display listens for its wake word (Settings → Listening → Wake word):
  /// always, never (touch only), off during meetings or off during sleep hours. Touch
  /// to talk works in every mode. Applied live (no engine restart).
  final WakeWordMode wakeWordMode;

  /// Whether a household calendar event happening now counts as a meeting on this
  /// display (Settings → Display → Do not disturb; issue #213): do-not-disturb turns on,
  /// and "Off during meetings" switches the wake word off. On by default in the office
  /// ([RoomMode.defaultCalendarMeetings]).
  final bool calendarMeetings;

  /// This display's manual do-not-disturb (touch or voice), saved so a restart keeps it;
  /// null when none is set. The live state is [AssistantState.dnd].
  final DndManual? dndManual;

  /// The manual "I'm in a meeting" toggle, saved so a restart keeps it; null when off.
  final MeetingToggle? meetingManual;

  /// This display's sleep hours: [sleepHoursEnabled] over the night window.
  SleepHours get sleepHours => SleepHours(
    enabled: sleepHoursEnabled,
    window: nightWindow,
    style: sleepStyle,
  );

  /// These settings moved to [mode], with that room's defaults applied: its idle screen
  /// (the bedroom gets the clock face, so photos are off), whether sleep hours are on,
  /// whether the mic switches off in the dark ([sleepDarkOff], on in the bedroom), and
  /// when the wake word listens (never in the bedroom: touch only; off during meetings
  /// in the office). Each can still be changed afterwards.
  AppSettings withRoomMode(RoomMode mode) => copyWith(
    roomMode: mode,
    idleScreen: mode.defaultIdleScreen,
    sleepHoursEnabled: mode.defaultSleepHours,
    sleepDarkOff: mode.defaultSleepDarkOff,
    wakeWordMode: mode.defaultWakeWordMode,
    calendarMeetings: mode.defaultCalendarMeetings,
  );

  /// Selected wake-word model name (`<name>.onnx`).
  final String wakeWord;

  /// Idle-listening detection threshold in [0, 1].
  final double threshold;

  /// Higher threshold applied while a turn is active (the AEC-interim mitigation).
  /// Always coerced to at least [threshold] by the engine.
  final double activeThreshold;

  /// Wake-word detection smoothing window (blocks averaged/peaked before a fire).
  /// Lower = snappier response to brief/quiet wake words. A/B-tunable.
  final int smoothingWindow;

  /// When true, the detection gate fires on the *peak* score in the smoothing
  /// window rather than its average — much more responsive to short/faint "hey
  /// jarvis" utterances at a slightly higher false-trigger rate.
  final bool fireOnPeak;

  /// Speaker playback buffer depth in seconds. Must exceed the longest expected
  /// spoken reply so long TTS answers are not truncated. A/B-tunable.
  final int playbackBufferSecs;

  /// Software capture gain in **decibels** applied to the resampled mic signal (both
  /// the wake-word detector input and the streamed PCM). `0.0` = unity/no-op. Raise it
  /// if a quiet far-field mic causes wake-word or speech-onset **misses** — the in-app,
  /// root-free analogue of the AEC shim's `persist.vendor.amznaec.gain_db`. Engine
  /// clamps to [0, 36] dB. A/B-tunable.
  final double captureGainDb;

  /// **Android only.** Capture through the Kotlin `AudioRecord` layer
  /// (`VOICE_RECOGNITION` source + platform noise-suppression/AGC) instead of the
  /// default `cpal` path. A/B-tunable on-device to compare far-field pickup.
  final bool useAudioRecord;

  /// **Android only.** Attach the platform `NoiseSuppressor` to the AudioRecord
  /// session. On by default. Note: aggressive noise suppression can *distort*
  /// speech and cause wake-word **misses** in a noisy room — turn this off to A/B
  /// test far-field responsiveness. Only applies on the [useAudioRecord] path.
  final bool platformNs;

  /// **Android only.** Attach the platform `AutomaticGainControl` to the AudioRecord
  /// session. On by default; helps the Echo Show's quiet far-field pickup. Only
  /// applies on the [useAudioRecord] path.
  final bool platformAgc;

  /// **Android only.** Attach the platform `AcousticEchoCanceler` to the AudioRecord
  /// session. Off by default — the host-side WebRTC APM does AEC and this device's
  /// platform AEC was found not to actually cancel (see agents.md). Exposed as an
  /// experimental lever. Only applies on the [useAudioRecord] path.
  final bool platformAec;

  /// Whether the device shows a local "processing" cue the instant the user stops
  /// speaking, instead of waiting for the Mac's VAD + transcript round trip.
  final bool endpointCueEnabled;

  /// Trailing silence (ms) the local end-of-speech cue waits for before flipping to
  /// the "processing" phase.
  final int endpointSilenceMs;

  /// Mic RMS level (0..1) below which audio counts as silence for the local cue.
  final double endpointRmsThreshold;

  /// Whether the large glowing "listening" ring pops up while the device listens to
  /// you (wake word → end-of-speech). Purely presentational; off hides the overlay
  /// entirely. See [ListeningOverlay].
  final bool listeningRingEnabled;

  /// How strongly the listening ring reacts to your voice — a multiplier on the
  /// amplitude-driven swing (thickness/scale/glow). 1.0 = default; higher = more
  /// dramatic. Presentational.
  final double ringReactivity;

  /// Listening-ring attack: how quickly it responds as your voice gets louder
  /// (per-frame ease, 0..1; higher = snappier). Presentational.
  final double ringAttack;

  /// Listening-ring release: how quickly it settles back as you quiet down
  /// (per-frame ease, 0..1; lower = more lingering). Presentational.
  final double ringRelease;

  /// Listening-ring auto-range decay: how fast the ring re-scales to your current
  /// speaking level (per-frame peak decay, closer to 1 = holds the range longer).
  /// Presentational.
  final double ringDecay;

  /// How long (seconds) the idle screen stays fully bright after the room goes
  /// quiet before it dims to the calm "away" clock face. Maps to the camera
  /// proximity detector's release window (`WakeWordConfig.proximityReleaseSecs`):
  /// once no motion has been seen for this long, the engine reports the room empty,
  /// which dims the backlight and shows the large centered clock. Defaults to 5
  /// minutes; the settings screen offers a fixed set of presets from 30 s to 1 hour.
  final int dimDelaySecs;

  /// Whether to dim the screen further when the room's lights go off at night. The
  /// front camera doubles as a lux sensor (`camera/ambient.rs`); while it reports the
  /// room dark, the backlight drops to its night levels. Applied UI-side, so toggling
  /// it takes effect live (no engine restart). Needs the Camera permission.
  final bool nightDimEnabled;

  /// Estimated lux below which the room counts as dark for night dimming (lit again
  /// above 3×). Baked into the engine config, so changing it restarts the engine.
  /// Clamped to [[kNightDarkLuxMin], [kNightDarkLuxMax]].
  final double nightDarkLux;

  /// What a covered camera (privacy shutter / tape) means: [CoveredCameraMode.clock]
  /// dims to the away clock (the blind camera's own reading); [CoveredCameraMode.
  /// schedule] keeps the screen awake by day and dims it during the night window
  /// ([nightStartMinutes] → [nightEndMinutes]). Applied live (no engine restart).
  final CoveredCameraMode coveredCameraMode;

  /// Night window start / end, minutes after local midnight (0..1439). The window may
  /// wrap past midnight (the default 21:00 → 07:00). Used by the
  /// [CoveredCameraMode.schedule] mode, by sleep hours ([sleepHoursEnabled]) and by the
  /// "photos by day, clock by night" idle screen.
  final int nightStartMinutes;
  final int nightEndMinutes;

  /// The night window as a [NightWindow].
  NightWindow get nightWindow =>
      NightWindow(startMinutes: nightStartMinutes, endMinutes: nightEndMinutes);

  /// How long (seconds) each idle background photo stays on screen before the
  /// slideshow cross-fades to the next one. **Per device** — each display keeps its
  /// own value (it's stored in this device-local settings file, never on the Core).
  /// Applied live to the running [SlideshowController] (no engine restart). Clamped
  /// to [[kSlideIntervalMinSecs], [kSlideIntervalMaxSecs]]; defaults to
  /// [kDefaultSlideIntervalSecs]. The settings screen offers presets from 5 s to 10 min.
  final int slideIntervalSecs;

  /// How each idle background photo is fitted to the screen.
  ///  * `false` (default) — **fill**: the photo is scaled to cover the whole
  ///    screen (`BoxFit.cover`), cropping whatever overflows. A portrait photo on
  ///    the landscape display loses its top/bottom.
  ///  * `true` — **fit whole photo**: the entire photo is shown (`BoxFit.contain`)
  ///    with solid **black bars** filling the unused space (letterbox/pillarbox).
  /// Device-local and applied live (no engine restart). Only affects remote photos
  /// (Google Photos / Drive); the built-in gradient source always fills the screen.
  final bool fitPhotoWhole;

  /// Whether to hide receipts, documents, screenshots and blurry photos from the Drive
  /// slideshow (issue #237). When on and the source is Drive, each downloaded photo is
  /// scored by the Anamanti Core before it is shown; a rejected photo is skipped. The
  /// path **fails open** — if the Core is unreachable (or the toggle is off), every
  /// photo is shown unfiltered. Device-local; applies live. Only affects the Drive
  /// source. Cached verdicts (incl. [rejectedPhotoIds]) still apply when offline.
  final bool filterPhotos;

  /// Drive file ids the content filter (issue #237) has rejected. Persisted so a later
  /// re-list skips them without re-downloading or re-scoring. Only grows; cleared only
  /// by a full settings reset.
  final List<String> rejectedPhotoIds;

  /// Idle photo source.
  final PhotoSourceKind photoSource;

  /// Ambient API (Google Photos) OAuth refresh token from the on-device device-code
  /// flow, persisted so the slideshow re-mints an access token on boot without
  /// re-scanning the QR. TODO: move to platform secure storage.
  final String ambientRefreshToken;

  /// The Ambient API device id created during linking; used to list the user's
  /// picked media.
  final String ambientDeviceId;

  /// Whether Google Photos (Ambient API) has been linked.
  final bool ambientLinked;

  /// Google Drive OAuth refresh token (issued by the Desktop client via Mac
  /// consent), persisted so the slideshow re-mints an access token on boot.
  /// TODO: move to platform secure storage.
  final String driveRefreshToken;

  /// Drive folder IDs the slideshow pulls images from (owned or "Shared with me").
  final List<String> driveFolderIds;

  /// True once [driveFolderIds] was chosen on this display (folder picker or the
  /// manual field). The Core's folder list is then only a default: syncing the
  /// Drive bundle from the Core keeps this display's own choice.
  final bool driveFoldersLocal;

  /// Whether Google Drive has been linked (a refresh token is held).
  final bool driveLinked;

  /// Google Drive "Desktop app" OAuth client id, synced from the orchestrator (which
  /// owns consent). Used with [driveClientSecret] to mint access tokens on-device, so
  /// the APK ships credential-free. Empty = Drive not configured. TODO: secure storage.
  final String driveClientId;

  /// Google Drive OAuth client secret, synced from the orchestrator. TODO: secure storage.
  final String driveClientSecret;

  /// Whether the in-app updater checks for and prompts about new builds
  /// (plans/UpdaterPlan.md). Device-local; ignored entirely on the
  /// `fdroid` flavor, which ships without the updater.
  final bool autoUpdateEnabled;

  /// Base URL the updater fetches `latest.json` + the APK from (your Cloudflare R2
  /// custom domain). No trailing slash. Defaults to [kDefaultUpdateBaseUrl].
  final String updateBaseUrl;

  /// Global on-screen font scale, voice-controlled by "increase font" / "decrease
  /// font". A single device-wide multiplier applied to all ambient text via a root
  /// `MediaQuery` [TextScaler], persisted across reboots. Clamped to
  /// [[kFontScaleMin], [kFontScaleMax]]; `1.0` = unscaled.
  final double fontScale;

  /// Whether Settings shows the expert/tuning controls (smoothing window, the
  /// Microphone tab, VAD engine + thresholds, ring attack/release/auto-range, raw
  /// Drive folder IDs, the update URL, …). Off gives a simpler household view.
  /// Purely presentational — it never changes how the device behaves. Defaults to
  /// on (plans/SettingsReorgPlan.md decision #8).
  final bool advancedMode;

  /// Whether this display switches to the household's custom wake word whenever the
  /// Core announces one (Settings → Wake word). Picking a wake word by hand on this
  /// display turns it off.
  final bool followHouseholdWakeWord;

  /// True when both Drive client credentials are present — the device can mint Drive
  /// access tokens. Runtime replacement for the old build-time `kGoogleDriveConfigured`.
  bool get driveConfigured =>
      driveClientId.isNotEmpty && driveClientSecret.isNotEmpty;

  AppSettings copyWith({
    String? orchestratorKey,
    String? deviceId,
    String? deviceName,
    RoomMode? roomMode,
    IdleScreen? idleScreen,
    bool? sleepHoursEnabled,
    SleepStyle? sleepStyle,
    bool? sleepDarkOff,
    WakeWordMode? wakeWordMode,
    bool? calendarMeetings,
    DndManual? dndManual,
    bool clearDndManual = false,
    MeetingToggle? meetingManual,
    bool clearMeetingManual = false,
    String? wakeWord,
    double? threshold,
    double? activeThreshold,
    int? smoothingWindow,
    bool? fireOnPeak,
    int? playbackBufferSecs,
    double? captureGainDb,
    bool? useAudioRecord,
    bool? platformNs,
    bool? platformAgc,
    bool? platformAec,
    bool? endpointCueEnabled,
    int? endpointSilenceMs,
    double? endpointRmsThreshold,
    bool? listeningRingEnabled,
    double? ringReactivity,
    double? ringAttack,
    double? ringRelease,
    double? ringDecay,
    int? dimDelaySecs,
    bool? nightDimEnabled,
    double? nightDarkLux,
    CoveredCameraMode? coveredCameraMode,
    int? nightStartMinutes,
    int? nightEndMinutes,
    int? slideIntervalSecs,
    bool? fitPhotoWhole,
    bool? filterPhotos,
    List<String>? rejectedPhotoIds,
    PhotoSourceKind? photoSource,
    String? ambientRefreshToken,
    String? ambientDeviceId,
    bool? ambientLinked,
    String? driveRefreshToken,
    List<String>? driveFolderIds,
    bool? driveFoldersLocal,
    bool? driveLinked,
    String? driveClientId,
    String? driveClientSecret,
    bool? autoUpdateEnabled,
    String? updateBaseUrl,
    double? fontScale,
    bool? advancedMode,
    bool? followHouseholdWakeWord,
  }) {
    return AppSettings(
      orchestratorKey: orchestratorKey ?? this.orchestratorKey,
      deviceId: deviceId ?? this.deviceId,
      deviceName: deviceName ?? this.deviceName,
      roomMode: roomMode ?? this.roomMode,
      idleScreen: idleScreen ?? this.idleScreen,
      sleepHoursEnabled: sleepHoursEnabled ?? this.sleepHoursEnabled,
      sleepStyle: sleepStyle ?? this.sleepStyle,
      sleepDarkOff: sleepDarkOff ?? this.sleepDarkOff,
      wakeWordMode: wakeWordMode ?? this.wakeWordMode,
      calendarMeetings: calendarMeetings ?? this.calendarMeetings,
      dndManual: clearDndManual ? null : (dndManual ?? this.dndManual),
      meetingManual: clearMeetingManual
          ? null
          : (meetingManual ?? this.meetingManual),
      wakeWord: wakeWord ?? this.wakeWord,
      threshold: threshold ?? this.threshold,
      activeThreshold: activeThreshold ?? this.activeThreshold,
      smoothingWindow: smoothingWindow ?? this.smoothingWindow,
      fireOnPeak: fireOnPeak ?? this.fireOnPeak,
      playbackBufferSecs: playbackBufferSecs ?? this.playbackBufferSecs,
      captureGainDb: captureGainDb ?? this.captureGainDb,
      useAudioRecord: useAudioRecord ?? this.useAudioRecord,
      platformNs: platformNs ?? this.platformNs,
      platformAgc: platformAgc ?? this.platformAgc,
      platformAec: platformAec ?? this.platformAec,
      endpointCueEnabled: endpointCueEnabled ?? this.endpointCueEnabled,
      endpointSilenceMs: endpointSilenceMs ?? this.endpointSilenceMs,
      endpointRmsThreshold: endpointRmsThreshold ?? this.endpointRmsThreshold,
      listeningRingEnabled: listeningRingEnabled ?? this.listeningRingEnabled,
      ringReactivity: ringReactivity ?? this.ringReactivity,
      ringAttack: ringAttack ?? this.ringAttack,
      ringRelease: ringRelease ?? this.ringRelease,
      ringDecay: ringDecay ?? this.ringDecay,
      dimDelaySecs: dimDelaySecs ?? this.dimDelaySecs,
      nightDimEnabled: nightDimEnabled ?? this.nightDimEnabled,
      nightDarkLux: nightDarkLux ?? this.nightDarkLux,
      coveredCameraMode: coveredCameraMode ?? this.coveredCameraMode,
      nightStartMinutes: nightStartMinutes ?? this.nightStartMinutes,
      nightEndMinutes: nightEndMinutes ?? this.nightEndMinutes,
      slideIntervalSecs: slideIntervalSecs ?? this.slideIntervalSecs,
      fitPhotoWhole: fitPhotoWhole ?? this.fitPhotoWhole,
    filterPhotos: filterPhotos ?? this.filterPhotos,
    rejectedPhotoIds: rejectedPhotoIds ?? this.rejectedPhotoIds,
      photoSource: photoSource ?? this.photoSource,
      ambientRefreshToken: ambientRefreshToken ?? this.ambientRefreshToken,
      ambientDeviceId: ambientDeviceId ?? this.ambientDeviceId,
      ambientLinked: ambientLinked ?? this.ambientLinked,
      driveRefreshToken: driveRefreshToken ?? this.driveRefreshToken,
      driveFolderIds: driveFolderIds ?? this.driveFolderIds,
      driveFoldersLocal: driveFoldersLocal ?? this.driveFoldersLocal,
      driveLinked: driveLinked ?? this.driveLinked,
      driveClientId: driveClientId ?? this.driveClientId,
      driveClientSecret: driveClientSecret ?? this.driveClientSecret,
      autoUpdateEnabled: autoUpdateEnabled ?? this.autoUpdateEnabled,
      updateBaseUrl: updateBaseUrl ?? this.updateBaseUrl,
      fontScale: fontScale ?? this.fontScale,
      advancedMode: advancedMode ?? this.advancedMode,
      followHouseholdWakeWord:
          followHouseholdWakeWord ?? this.followHouseholdWakeWord,
    );
  }

  Map<String, dynamic> toJson() => <String, dynamic>{
    'orchestratorKey': orchestratorKey,
    'deviceId': deviceId,
    'deviceName': deviceName,
    'roomMode': roomMode.name,
    'idleScreen': idleScreen.name,
    'sleepHoursEnabled': sleepHoursEnabled,
    'sleepStyle': sleepStyle.name,
    'sleepDarkOff': sleepDarkOff,
    'wakeWordMode': wakeWordMode.name,
    'calendarMeetings': calendarMeetings,
    if (dndManual != null) 'dndManual': dndManual!.toJson(),
    if (meetingManual != null) 'meetingManual': meetingManual!.toJson(),
    'wakeWord': wakeWord,
    'threshold': threshold,
    'activeThreshold': activeThreshold,
    'smoothingWindow': smoothingWindow,
    'fireOnPeak': fireOnPeak,
    'playbackBufferSecs': playbackBufferSecs,
    'captureGainDb': captureGainDb,
    'useAudioRecord': useAudioRecord,
    'platformNs': platformNs,
    'platformAgc': platformAgc,
    'platformAec': platformAec,
    'endpointCueEnabled': endpointCueEnabled,
    'endpointSilenceMs': endpointSilenceMs,
    'endpointRmsThreshold': endpointRmsThreshold,
    'listeningRingEnabled': listeningRingEnabled,
    'ringReactivity': ringReactivity,
    'ringAttack': ringAttack,
    'ringRelease': ringRelease,
    'ringDecay': ringDecay,
    'dimDelaySecs': dimDelaySecs,
    'nightDimEnabled': nightDimEnabled,
    'nightDarkLux': nightDarkLux,
    'coveredCameraMode': coveredCameraMode.name,
    'nightStartMinutes': nightStartMinutes,
    'nightEndMinutes': nightEndMinutes,
    'slideIntervalSecs': slideIntervalSecs,
    'fitPhotoWhole': fitPhotoWhole,
    'filterPhotos': filterPhotos,
    'rejectedPhotoIds': rejectedPhotoIds,
    'photoSource': photoSource.name,
    'ambientRefreshToken': ambientRefreshToken,
    'ambientDeviceId': ambientDeviceId,
    'ambientLinked': ambientLinked,
    'driveRefreshToken': driveRefreshToken,
    'driveFolderIds': driveFolderIds,
    'driveFoldersLocal': driveFoldersLocal,
    'driveLinked': driveLinked,
    'driveClientId': driveClientId,
    'driveClientSecret': driveClientSecret,
    'autoUpdateEnabled': autoUpdateEnabled,
    'updateBaseUrl': updateBaseUrl,
    'fontScale': fontScale,
    'advancedMode': advancedMode,
    'followHouseholdWakeWord': followHouseholdWakeWord,
  };

  /// Parse from persisted JSON, tolerating missing/invalid keys by falling back to
  /// defaults so a partial or older settings file never crashes startup.
  factory AppSettings.fromJson(Map<String, dynamic> json) {
    const defaults = AppSettings();
    double asDouble(Object? v, double fallback) =>
        v is num ? v.toDouble().clamp(0.0, 1.0) : fallback;
    int asInt(Object? v, int fallback, {int min = 1, int max = 1 << 30}) =>
        v is num ? v.toInt().clamp(min, max) : fallback;
    return AppSettings(
      orchestratorKey: json['orchestratorKey'] is String
          ? json['orchestratorKey'] as String
          : defaults.orchestratorKey,
      deviceId: json['deviceId'] is String
          ? json['deviceId'] as String
          : defaults.deviceId,
      deviceName: json['deviceName'] is String
          ? json['deviceName'] as String
          : defaults.deviceName,
      roomMode: RoomMode.values.firstWhere(
        (m) => m.name == json['roomMode'],
        orElse: () => defaults.roomMode,
      ),
      idleScreen: IdleScreen.values.firstWhere(
        (m) => m.name == json['idleScreen'],
        orElse: () => defaults.idleScreen,
      ),
      sleepHoursEnabled: json['sleepHoursEnabled'] is bool
          ? json['sleepHoursEnabled'] as bool
          : defaults.sleepHoursEnabled,
      sleepStyle: SleepStyle.values.firstWhere(
        (m) => m.name == json['sleepStyle'],
        orElse: () => defaults.sleepStyle,
      ),
      // Settings saved before this switch existed take the room's default, so a
      // bedroom display gets it on.
      sleepDarkOff: json['sleepDarkOff'] is bool
          ? json['sleepDarkOff'] as bool
          : RoomMode.values
                .firstWhere(
                  (m) => m.name == json['roomMode'],
                  orElse: () => defaults.roomMode,
                )
                .defaultSleepDarkOff,
      // Missing (saved before this setting existed) or unknown (written by a newer
      // build): the saved room's default, so a Bedroom display stays touch only rather
      // than falling back to Always on.
      wakeWordMode: WakeWordMode.values.firstWhere(
        (m) => m.name == json['wakeWordMode'],
        orElse: () => RoomMode.values
            .firstWhere(
              (m) => m.name == json['roomMode'],
              orElse: () => defaults.roomMode,
            )
            .defaultWakeWordMode,
      ),
      // Settings saved before this switch existed take the room's default (on in the
      // office).
      calendarMeetings: json['calendarMeetings'] is bool
          ? json['calendarMeetings'] as bool
          : RoomMode.values
                .firstWhere(
                  (m) => m.name == json['roomMode'],
                  orElse: () => defaults.roomMode,
                )
                .defaultCalendarMeetings,
      dndManual: DndManual.fromJson(json['dndManual']),
      meetingManual: MeetingToggle.fromJson(json['meetingManual']),
      wakeWord:
          json['wakeWord'] is String && (json['wakeWord'] as String).isNotEmpty
          ? json['wakeWord'] as String
          : defaults.wakeWord,
      threshold: asDouble(json['threshold'], defaults.threshold),
      activeThreshold: asDouble(
        json['activeThreshold'],
        defaults.activeThreshold,
      ),
      smoothingWindow: asInt(
        json['smoothingWindow'],
        defaults.smoothingWindow,
        min: 1,
        max: 10,
      ),
      fireOnPeak: json['fireOnPeak'] == true,
      playbackBufferSecs: asInt(
        json['playbackBufferSecs'],
        defaults.playbackBufferSecs,
        min: 2,
        max: 120,
      ),
      captureGainDb: json['captureGainDb'] is num
          ? (json['captureGainDb'] as num).toDouble().clamp(0.0, 36.0)
          : defaults.captureGainDb,
      useAudioRecord: json['useAudioRecord'] is bool
          ? json['useAudioRecord'] as bool
          : defaults.useAudioRecord,
      platformNs: json['platformNs'] is bool
          ? json['platformNs'] as bool
          : defaults.platformNs,
      platformAgc: json['platformAgc'] is bool
          ? json['platformAgc'] as bool
          : defaults.platformAgc,
      platformAec: json['platformAec'] is bool
          ? json['platformAec'] as bool
          : defaults.platformAec,
      endpointCueEnabled: json['endpointCueEnabled'] is bool
          ? json['endpointCueEnabled'] as bool
          : defaults.endpointCueEnabled,
      endpointSilenceMs: asInt(
        json['endpointSilenceMs'],
        defaults.endpointSilenceMs,
        min: 100,
        max: 3000,
      ),
      endpointRmsThreshold: asDouble(
        json['endpointRmsThreshold'],
        defaults.endpointRmsThreshold,
      ),
      listeningRingEnabled: json['listeningRingEnabled'] is bool
          ? json['listeningRingEnabled'] as bool
          : defaults.listeningRingEnabled,
      ringReactivity: json['ringReactivity'] is num
          ? (json['ringReactivity'] as num).toDouble().clamp(0.1, 4.0)
          : defaults.ringReactivity,
      ringAttack: json['ringAttack'] is num
          ? (json['ringAttack'] as num).toDouble().clamp(0.05, 1.0)
          : defaults.ringAttack,
      ringRelease: json['ringRelease'] is num
          ? (json['ringRelease'] as num).toDouble().clamp(0.01, 1.0)
          : defaults.ringRelease,
      ringDecay: json['ringDecay'] is num
          ? (json['ringDecay'] as num).toDouble().clamp(0.5, 0.9999)
          : defaults.ringDecay,
      dimDelaySecs: asInt(
        json['dimDelaySecs'],
        defaults.dimDelaySecs,
        min: 30,
        max: 3600,
      ),
      nightDimEnabled: json['nightDimEnabled'] is bool
          ? json['nightDimEnabled'] as bool
          : defaults.nightDimEnabled,
      nightDarkLux: json['nightDarkLux'] is num
          ? (json['nightDarkLux'] as num).toDouble().clamp(
              kNightDarkLuxMin,
              kNightDarkLuxMax,
            )
          : defaults.nightDarkLux,
      coveredCameraMode: CoveredCameraMode.values.firstWhere(
        (m) => m.name == json['coveredCameraMode'],
        orElse: () => defaults.coveredCameraMode,
      ),
      nightStartMinutes: asInt(
        json['nightStartMinutes'],
        defaults.nightStartMinutes,
        min: 0,
        max: 24 * 60 - 1,
      ),
      nightEndMinutes: asInt(
        json['nightEndMinutes'],
        defaults.nightEndMinutes,
        min: 0,
        max: 24 * 60 - 1,
      ),
      slideIntervalSecs: asInt(
        json['slideIntervalSecs'],
        defaults.slideIntervalSecs,
        min: kSlideIntervalMinSecs,
        max: kSlideIntervalMaxSecs,
      ),
      fitPhotoWhole: json['fitPhotoWhole'] is bool
          ? json['fitPhotoWhole'] as bool
          : defaults.fitPhotoWhole,
      filterPhotos: json['filterPhotos'] == true,
      rejectedPhotoIds: json['rejectedPhotoIds'] is List
          ? (json['rejectedPhotoIds'] as List)
                .whereType<String>()
                .map((s) => s.trim())
                .where((s) => s.isNotEmpty)
                .toList()
          : const <String>[],
      photoSource: PhotoSourceKind.values.firstWhere(
        (k) => k.name == json['photoSource'],
        orElse: () => defaults.photoSource,
      ),
      ambientRefreshToken: json['ambientRefreshToken'] is String
          ? json['ambientRefreshToken'] as String
          : '',
      ambientDeviceId: json['ambientDeviceId'] is String
          ? json['ambientDeviceId'] as String
          : '',
      ambientLinked: json['ambientLinked'] == true,
      driveRefreshToken: json['driveRefreshToken'] is String
          ? json['driveRefreshToken'] as String
          : '',
      driveFolderIds: json['driveFolderIds'] is List
          ? (json['driveFolderIds'] as List)
                .whereType<String>()
                .map((s) => s.trim())
                .where((s) => s.isNotEmpty)
                .toList()
          : const <String>[],
      driveFoldersLocal: json['driveFoldersLocal'] == true,
      driveLinked: json['driveLinked'] == true,
      driveClientId: json['driveClientId'] is String
          ? json['driveClientId'] as String
          : '',
      driveClientSecret: json['driveClientSecret'] is String
          ? json['driveClientSecret'] as String
          : '',
      autoUpdateEnabled: json['autoUpdateEnabled'] is bool
          ? json['autoUpdateEnabled'] as bool
          : defaults.autoUpdateEnabled,
      updateBaseUrl:
          json['updateBaseUrl'] is String &&
              (json['updateBaseUrl'] as String).trim().isNotEmpty
          ? (json['updateBaseUrl'] as String).trim()
          : defaults.updateBaseUrl,
      fontScale: json['fontScale'] is num
          ? (json['fontScale'] as num).toDouble().clamp(
              kFontScaleMin,
              kFontScaleMax,
            )
          : defaults.fontScale,
      advancedMode: json['advancedMode'] is bool
          ? json['advancedMode'] as bool
          : defaults.advancedMode,
      followHouseholdWakeWord: json['followHouseholdWakeWord'] is bool
          ? json['followHouseholdWakeWord'] as bool
          : defaults.followHouseholdWakeWord,
    );
  }

  // Every field must be in both [==] and [hashCode]: the settings screen drops a change
  // that compares equal to what it last saved (`test/app_settings_test.dart` pins this).
  @override
  bool operator ==(Object other) =>
      other is AppSettings &&
      runtimeType == other.runtimeType &&
      orchestratorKey == other.orchestratorKey &&
      deviceId == other.deviceId &&
      deviceName == other.deviceName &&
      roomMode == other.roomMode &&
      idleScreen == other.idleScreen &&
      sleepHoursEnabled == other.sleepHoursEnabled &&
      sleepStyle == other.sleepStyle &&
      sleepDarkOff == other.sleepDarkOff &&
      wakeWordMode == other.wakeWordMode &&
      calendarMeetings == other.calendarMeetings &&
      dndManual == other.dndManual &&
      meetingManual == other.meetingManual &&
      wakeWord == other.wakeWord &&
      threshold == other.threshold &&
      activeThreshold == other.activeThreshold &&
      smoothingWindow == other.smoothingWindow &&
      fireOnPeak == other.fireOnPeak &&
      playbackBufferSecs == other.playbackBufferSecs &&
      captureGainDb == other.captureGainDb &&
      useAudioRecord == other.useAudioRecord &&
      platformNs == other.platformNs &&
      platformAgc == other.platformAgc &&
      platformAec == other.platformAec &&
      endpointCueEnabled == other.endpointCueEnabled &&
      endpointSilenceMs == other.endpointSilenceMs &&
      endpointRmsThreshold == other.endpointRmsThreshold &&
      listeningRingEnabled == other.listeningRingEnabled &&
      ringReactivity == other.ringReactivity &&
      ringAttack == other.ringAttack &&
      ringRelease == other.ringRelease &&
      ringDecay == other.ringDecay &&
      dimDelaySecs == other.dimDelaySecs &&
      nightDimEnabled == other.nightDimEnabled &&
      nightDarkLux == other.nightDarkLux &&
      coveredCameraMode == other.coveredCameraMode &&
      nightStartMinutes == other.nightStartMinutes &&
      nightEndMinutes == other.nightEndMinutes &&
      slideIntervalSecs == other.slideIntervalSecs &&
      fitPhotoWhole == other.fitPhotoWhole &&
      filterPhotos == other.filterPhotos &&
      listEquals(rejectedPhotoIds, other.rejectedPhotoIds) &&
      photoSource == other.photoSource &&
      ambientRefreshToken == other.ambientRefreshToken &&
      ambientDeviceId == other.ambientDeviceId &&
      ambientLinked == other.ambientLinked &&
      driveRefreshToken == other.driveRefreshToken &&
      listEquals(driveFolderIds, other.driveFolderIds) &&
      driveFoldersLocal == other.driveFoldersLocal &&
      driveLinked == other.driveLinked &&
      driveClientId == other.driveClientId &&
      driveClientSecret == other.driveClientSecret &&
      autoUpdateEnabled == other.autoUpdateEnabled &&
      updateBaseUrl == other.updateBaseUrl &&
      fontScale == other.fontScale &&
      advancedMode == other.advancedMode &&
      followHouseholdWakeWord == other.followHouseholdWakeWord;

  @override
  int get hashCode => Object.hash(
    orchestratorKey,
    wakeWord,
    threshold,
    activeThreshold,
    smoothingWindow,
    fireOnPeak,
    playbackBufferSecs,
    Object.hash(
      captureGainDb,
      useAudioRecord,
      platformNs,
      platformAgc,
      platformAec,
      deviceId,
      deviceName,
    ),
    endpointCueEnabled,
    endpointSilenceMs,
    endpointRmsThreshold,
    Object.hash(
      dimDelaySecs,
      slideIntervalSecs,
      fitPhotoWhole,
      filterPhotos,
      Object.hashAll(rejectedPhotoIds),
      nightDimEnabled,
      nightDarkLux,
      coveredCameraMode,
      nightStartMinutes,
      nightEndMinutes,
    ),
    photoSource,
    ambientRefreshToken,
    ambientDeviceId,
    ambientLinked,
    driveRefreshToken,
    Object.hashAll(driveFolderIds),
    driveLinked,
    Object.hash(
      driveFoldersLocal,
      driveClientId,
      driveClientSecret,
      listeningRingEnabled,
      ringReactivity,
      ringAttack,
      ringRelease,
      ringDecay,
      autoUpdateEnabled,
      updateBaseUrl,
      fontScale,
      advancedMode,
      followHouseholdWakeWord,
      Object.hash(
        roomMode,
        idleScreen,
        sleepHoursEnabled,
        sleepStyle,
        sleepDarkOff,
        wakeWordMode,
        calendarMeetings,
        dndManual,
        meetingManual,
      ),
    ),
  );
}
