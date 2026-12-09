// Sleep hours: a per-display "the room is asleep" window (issue #211).
//
// Reuses the display's [NightWindow] (Settings → Display → Night → Night hours) and
// applies whether or not the camera is covered. While sleep hours are on:
//
//  * the screen goes fully dark ([SleepStyle.blackout], the default: backlight at its
//    lowest + an all-black screen) or shows a warm red clock ([SleepStyle.dimClock]);
//  * camera motion is ignored — only a touch (a ~10 s very dim clock, [kSleepPeekFor])
//    or a ringing alarm/timer lights the screen;
//  * the display is in do-not-disturb (issue #213: the Core holds banners and sends one
//    summary when sleep hours end), the listening ring is muted, and spoken replies
//    play quieter ([kSleepReplyGain]);
//  * when they end (or an alarm rings) the backlight fades up over a few minutes
//    ([SunriseRamp], [kSunriseDuration]) instead of jumping to full.
//
// Reusable entry points for other features: [SleepHours.isActive] /
// `AssistantState.sleepActive` / `AssistantController.inSleepHours` ("is it sleep hours
// right now?" — e.g. do-not-disturb, #213) and `ScreenBrightnessController.startSunrise`
// (a gentle wake-up fade — e.g. the alarm clock, #212).

import 'package:flutter/foundation.dart';

import 'package:anamanti_display/src/engine/night_schedule.dart';

/// What the screen shows during sleep hours.
enum SleepStyle {
  /// Fully black: lowest backlight and nothing drawn. The default.
  blackout,

  /// A warm red clock at the lowest backlight, gentle on night vision.
  dimClock;

  /// The style a display starts with.
  static const defaultStyle = SleepStyle.blackout;

  /// The label shown in Settings.
  String get label => switch (this) {
    SleepStyle.blackout => 'Blackout',
    SleepStyle.dimClock => 'Dim red clock',
  };
}

/// How long a touch during sleep hours shows the very dim clock before it fades back.
const Duration kSleepPeekFor = Duration(seconds: 10);

/// How long the sunrise fade takes, from the sleep level up to the normal level.
const Duration kSunriseDuration = Duration(minutes: 3);

/// The spoken-reply volume during sleep hours (1.0 = normal). Bells and alarms are
/// never lowered.
const double kSleepReplyGain = 0.35;

/// Window brightness while the screen is dark for sleep: the panel's lowest backlight
/// (`WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_OFF`). On the Echo Show this reads
/// back as step 1 of 255, not 0: Android keeps 0 for display-off, which would also
/// suspend the touch panel (measured in `plans/TouchToTalkPlan.md`).
const double kSleepDarkBrightness = 0.0;

/// Window brightness for the touch "peek" clock and for a voice turn during sleep hours.
const double kSleepPeekBrightness = 0.02;

/// A display's sleep-hours setting: on/off, the window, and the look.
@immutable
class SleepHours {
  const SleepHours({
    this.enabled = false,
    this.window = const NightWindow(),
    this.style = SleepStyle.defaultStyle,
  });

  final bool enabled;
  final NightWindow window;
  final SleepStyle style;

  /// Whether local time [now] is inside sleep hours (always false when disabled).
  bool isActive(DateTime now) => enabled && window.isNight(now);

  @override
  bool operator ==(Object other) =>
      other is SleepHours &&
      other.enabled == enabled &&
      other.window == window &&
      other.style == style;

  @override
  int get hashCode => Object.hash(enabled, window, style);
}

/// A gentle wake-up fade of the backlight: from [from] to whatever the target level is,
/// eased over [over] starting at [start]. Pure, so it is easy to test and to reuse
/// (the alarm clock, #212, starts one when an alarm rings).
@immutable
class SunriseRamp {
  const SunriseRamp({
    required this.start,
    required this.from,
    this.over = kSunriseDuration,
  });

  final DateTime start;
  final double from;
  final Duration over;

  /// Progress in [0, 1] at [now].
  double progress(DateTime now) {
    if (over <= Duration.zero) return 1;
    final t = now.difference(start).inMilliseconds / over.inMilliseconds;
    return t.clamp(0.0, 1.0);
  }

  /// Whether the fade has finished at [now].
  bool isDone(DateTime now) => progress(now) >= 1;

  /// The backlight level at [now] on the way to [target]. Eased (slow start, like a
  /// real sunrise) and never brighter than [target].
  double levelAt(DateTime now, double target) {
    final t = progress(now);
    final eased = t * t;
    if (target <= from) return target;
    return from + (target - from) * eased;
  }
}
