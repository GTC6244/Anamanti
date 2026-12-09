// Screen-brightness actuation for the ambient display (Plan.MD §5).
//
// The Rust engine owns the *sensing* (front-camera frame-motion presence); Flutter
// folds that — together with active voice turns and full-screen modes — into
// `AssistantState.screenAwake`. Changing the actual backlight is presentation, so it
// stays here in Flutter: this controller crosses a platform MethodChannel to
// `MainActivity`, which sets the Android window brightness.
//
// Driving from `screenAwake` (rather than camera presence alone) is deliberate: the
// screen must return to full brightness on *any* wake — a camera approach, a voice
// turn, or a recipe/weather/place mode — not only a camera-presence flip. That is
// exactly the set of causes that lift the away-face blackout, so the backlight and
// the on-screen presentation stay in lockstep.
//
// Night dimming layers on top: while the camera-as-lux-sensor reports the room's
// lights are off (`AssistantState.roomDark`, gated by the "Dim at night" setting),
// both levels drop to their night values so the display doesn't light up a dark room.
//
// Sleep hours (issue #211) override both: the backlight drops to its lowest
// ([SleepBacklight.dark]) or to a very dim peek level ([SleepBacklight.peek]). Leaving
// sleep hours — or calling [ScreenBrightnessController.startSunrise], as an alarm does —
// fades the backlight up over a few minutes ([SunriseRamp]) instead of jumping to full.
//
// It is deliberately tiny and injectable (the channel and clock can be faked) so unit
// tests can assert the awake→bright / asleep→dim mapping with no device.

import 'dart:async';

import 'package:flutter/services.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/sleep_hours.dart';
import 'package:anamanti_display/src/engine/wakeword_config.dart';

/// The sleep-hours override for the backlight.
enum SleepBacklight {
  /// No override: the awake/away (and night) levels apply.
  none,

  /// The panel's lowest backlight (blackout or the dim red clock).
  dark,

  /// The very dim level for the touch peek clock or a voice turn during sleep hours.
  peek,
}

/// The sleep-hours backlight override for [state]: none outside sleep hours or while an
/// alarm rings (that fades up with a sunrise); the lowest backlight for the blackout /
/// dim red clock; the peek level for the touch clock and for anything the user started
/// (a voice turn, a mode) during sleep hours.
SleepBacklight sleepBacklightFor(AssistantState state) {
  // An alarm ringing, or about to with a sunrise (#212), fades up out of sleep, and an
  // `alert` banner (a smoke or leak alarm, let through do-not-disturb — #213) lights
  // the screen fully.
  if (!state.sleepActive ||
      state.alarmRinging ||
      state.alarmSunrise ||
      state.alertShowing) {
    return SleepBacklight.none;
  }
  return switch (state.sleepFace) {
    SleepFace.blackout || SleepFace.dimClock => SleepBacklight.dark,
    SleepFace.peek || SleepFace.none => SleepBacklight.peek,
  };
}

/// Drives the window backlight from the screen's awake/asleep state.
class ScreenBrightnessController {
  ScreenBrightnessController({
    MethodChannel? channel,
    this.nearBrightness = WakeWordDefaults.brightnessNear,
    this.awayBrightness = WakeWordDefaults.brightnessAway,
    this.nightNearBrightness = WakeWordDefaults.nightBrightnessNear,
    this.nightAwayBrightness = WakeWordDefaults.nightBrightnessAway,
    this.sleepDarkBrightness = kSleepDarkBrightness,
    this.sleepPeekBrightness = kSleepPeekBrightness,
    this.sunriseDuration = kSunriseDuration,
    this.sunriseTick = const Duration(seconds: 2),
    DateTime Function()? clock,
  }) : _channel = channel ?? const MethodChannel('anamanti_display/brightness'),
       _clock = clock ?? DateTime.now;

  final MethodChannel _channel;

  /// Absolute window brightness [0,1] when the screen is awake (full brightness).
  final double nearBrightness;

  /// Absolute window brightness [0,1] when the screen has dimmed to the away face.
  final double awayBrightness;

  /// Awake brightness while the room's lights are off (night dimming).
  final double nightNearBrightness;

  /// Away brightness while the room's lights are off (night dimming).
  final double nightAwayBrightness;

  /// Backlight while the screen is dark for sleep hours (the panel's lowest).
  final double sleepDarkBrightness;

  /// Backlight for the touch peek clock / a voice turn during sleep hours.
  final double sleepPeekBrightness;

  /// How long a sunrise fade takes.
  final Duration sunriseDuration;

  /// How often the backlight steps during a sunrise fade.
  final Duration sunriseTick;

  final DateTime Function() _clock;

  /// Last level actuated, so we only cross the channel on a real change.
  double? _lastLevel;

  /// The last requested state, re-applied on each sunrise step.
  bool _awake = true;
  bool _dark = false;
  SleepBacklight _sleep = SleepBacklight.none;

  SunriseRamp? _sunrise;
  Timer? _sunriseTimer;

  /// Whether a sunrise fade is in progress.
  bool get sunriseActive => _sunrise != null;

  /// The backlight level for an [awake]/asleep screen in a lit or [dark] room, or the
  /// [sleep] override's level.
  double levelFor(
    bool awake, {
    bool dark = false,
    SleepBacklight sleep = SleepBacklight.none,
  }) => switch (sleep) {
    SleepBacklight.dark => sleepDarkBrightness,
    SleepBacklight.peek => sleepPeekBrightness,
    SleepBacklight.none =>
      dark
          ? (awake ? nightNearBrightness : nightAwayBrightness)
          : (awake ? nearBrightness : awayBrightness),
  };

  /// The level actually being actuated now (the sunrise fade applied), for the wake
  /// trace. Already current when [apply] returns its future (the level is recorded
  /// before the platform call is awaited).
  double get currentLevel =>
      _lastLevel ?? levelFor(_awake, dark: _dark, sleep: _sleep);

  /// Apply the brightness for [awake] (and [dark], the night-dimming state, and [sleep],
  /// the sleep-hours override; [sunriseOver] sets how long the fade out of sleep takes).
  /// No-ops if the target is unchanged since the last call,
  /// so it's safe to call on every state emit (it dedupes the high-frequency stream down
  /// to real transitions). Leaving a sleep override starts a sunrise fade.
  Future<void> apply(
    bool awake, {
    bool dark = false,
    SleepBacklight sleep = SleepBacklight.none,
    Duration? sunriseOver,
  }) async {
    final wasSleeping = _sleep != SleepBacklight.none;
    _awake = awake;
    _dark = dark;
    _sleep = sleep;
    if (sleep != SleepBacklight.none) {
      _cancelSunrise();
    } else if (wasSleeping) {
      // [sunriseOver]: an alarm's sunrise fades up over its own lead time.
      startSunrise(over: sunriseOver);
      return;
    }
    await _actuate();
  }

  /// Fade the backlight up from its current level to the normal level over
  /// [sunriseDuration] (or [over]) — the gentle wake-up at the end of sleep hours, and
  /// the hook the alarm clock (#212) calls when an alarm rings. A sleep override
  /// ([apply] with [SleepBacklight.dark]/[SleepBacklight.peek]) cancels it.
  void startSunrise({Duration? over}) {
    final from = _lastLevel ?? sleepDarkBrightness;
    _sunriseTimer?.cancel();
    _sunrise = SunriseRamp(
      start: _clock(),
      from: from,
      over: over ?? sunriseDuration,
    );
    _sunriseTimer = Timer.periodic(sunriseTick, (_) => _actuate());
    _actuate();
  }

  void _cancelSunrise() {
    _sunriseTimer?.cancel();
    _sunriseTimer = null;
    _sunrise = null;
  }

  Future<void> _actuate() async {
    var level = levelFor(_awake, dark: _dark, sleep: _sleep);
    final ramp = _sunrise;
    if (ramp != null) {
      final now = _clock();
      if (ramp.isDone(now)) {
        _cancelSunrise();
      } else {
        level = ramp.levelAt(now, level);
      }
    }
    await _send(level);
  }

  Future<void> _send(double level) async {
    if (_lastLevel == level) return;
    _lastLevel = level;
    try {
      await _channel.invokeMethod<void>('setBrightness', level);
    } catch (_) {
      // Best-effort: on a platform without the channel (host tests, no camera) this
      // is a harmless no-op — the screen simply keeps its current brightness.
    }
  }

  /// Stop any sunrise fade (e.g. on shutdown).
  void dispose() => _cancelSunrise();

  /// Hand brightness back to the system/user default (e.g. on shutdown).
  Future<void> reset() async {
    _cancelSunrise();
    _lastLevel = null;
    try {
      await _channel.invokeMethod<void>('setBrightness', -1.0);
    } catch (_) {
      // Ignore — see [apply].
    }
  }
}
