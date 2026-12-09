// Bedroom mode (issue #211): the room-mode setting, the clock-face idle screen, and
// sleep hours — blackout / dim red clock, motion ignored, the touch peek, the sunrise
// fade, an alert banner waking the screen and the muted listening ring. Covered
// without a device: settings round-trip, the AssistantState resolvers, the
// controller's peek/agenda/alarm hooks, the brightness controller's sleep levels +
// sunrise ramp, and the AmbientScreen layers.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/agenda_data.dart';
import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/night_schedule.dart';
import 'package:anamanti_display/src/engine/room_mode.dart';
import 'package:anamanti_display/src/engine/screen_brightness.dart';
import 'package:anamanti_display/src/engine/sleep_hours.dart';
import 'package:anamanti_display/src/engine/weather_data.dart';
import 'package:anamanti_display/src/rust/api/engine.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/slideshow/photo_source.dart';
import 'package:anamanti_display/src/ui/ambient_screen.dart';

import 'support/wake_word_events.dart';

WakeWordConfig _cfg() => WakeWordConfig(
  melspecModelPath: '',
  embeddingModelPath: '',
  wakewordModelPath: '',
  modelName: 'test',
  threshold: 0.5,
  activeThreshold: 0.7,
  orchestratorKey: '',
  discoveryTimeoutSecs: BigInt.zero,
  turnTimeoutSecs: BigInt.zero,
  smoothingWindow: 2,
  fireOnPeak: false,
  playbackBufferSecs: 30,
  captureGainDb: 0,
  useAudiorecord: false,
  micSource: 6,
  platformAec: false,
  platformAgc: true,
  platformNs: true,
  cameraProximity: true,
  proximityMotionThreshold: 0,
  proximityReleaseSecs: 0,
);

/// 02:00 — inside the default 21:00 → 07:00 night window.
final DateTime _night = DateTime(2026, 12, 9, 2);

/// 14:00 — daytime.
final DateTime _day = DateTime(2026, 12, 9, 14);

const _weatherJson = '''
{"location_label":"Austin, Texas","units":"imperial",
 "current":{"temp":72,"feels_like":70,"weather_code":2,"is_day":true,
            "high":80,"low":60,"description":"partly cloudy"},
 "hourly":[]}
''';

/// Sleep hours on, at night, nobody seen by the camera.
const AssistantState _asleep = AssistantState(
  userPresent: false,
  sleepHoursEnabled: true,
  scheduledNight: true,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  group('settings', () {
    test('room mode, idle screen and sleep hours round-trip', () {
      const d = AppSettings();
      // A display that never picked a room keeps today's behaviour.
      expect(d.roomMode, RoomMode.kitchen);
      expect(d.idleScreen, IdleScreen.photos);
      expect(d.sleepHoursEnabled, isFalse);
      expect(d.sleepStyle, SleepStyle.blackout);

      final s = d.copyWith(
        roomMode: RoomMode.office,
        idleScreen: IdleScreen.photosByDayClockByNight,
        sleepHoursEnabled: true,
        sleepStyle: SleepStyle.dimClock,
      );
      final back = AppSettings.fromJson(s.toJson());
      expect(back, s);
      expect(back.hashCode, s.hashCode);
      expect(back.sleepHours.enabled, isTrue);
      expect(back.sleepHours.style, SleepStyle.dimClock);

      // Missing / unknown values (an older settings file) → defaults.
      final old = AppSettings.fromJson(<String, dynamic>{
        'roomMode': 'garage',
        'sleepStyle': 42,
      });
      expect(old.roomMode, RoomMode.kitchen);
      expect(old.sleepStyle, SleepStyle.blackout);
      expect(old.idleScreen, IdleScreen.photos);
    });

    test('choosing a room applies its defaults', () {
      final bedroom = const AppSettings().withRoomMode(RoomMode.bedroom);
      expect(bedroom.roomMode, RoomMode.bedroom);
      expect(bedroom.idleScreen, IdleScreen.clock); // photos off
      expect(bedroom.sleepHoursEnabled, isTrue);
      final kitchen = bedroom.withRoomMode(RoomMode.kitchen);
      expect(kitchen.idleScreen, IdleScreen.photos);
      expect(kitchen.sleepHoursEnabled, isFalse);
      expect(RoomMode.bedroom.wireName, 'bedroom');
    });

    test('idle screen resolves against the night window', () {
      expect(IdleScreen.photos.showsClock(night: true), isFalse);
      expect(IdleScreen.clock.showsClock(night: false), isTrue);
      expect(
        IdleScreen.photosByDayClockByNight.showsClock(night: false),
        isFalse,
      );
      expect(
        IdleScreen.photosByDayClockByNight.showsClock(night: true),
        isTrue,
      );
    });
  });

  group('sleep hours + sunrise (pure)', () {
    test('isActive needs the switch and the window', () {
      const on = SleepHours(enabled: true);
      expect(on.isActive(_night), isTrue);
      expect(on.isActive(_day), isFalse);
      expect(const SleepHours().isActive(_night), isFalse);
      const nap = SleepHours(
        enabled: true,
        window: NightWindow(startMinutes: 13 * 60, endMinutes: 15 * 60),
      );
      expect(nap.isActive(_day), isTrue);
    });

    test('the sunrise ramp eases up to the target and never overshoots', () {
      final start = DateTime(2026, 12, 9, 7);
      final ramp = SunriseRamp(
        start: start,
        from: 0,
        over: const Duration(minutes: 4),
      );
      expect(ramp.levelAt(start, 1), 0);
      final quarter = ramp.levelAt(start.add(const Duration(minutes: 1)), 1);
      final half = ramp.levelAt(start.add(const Duration(minutes: 2)), 1);
      expect(quarter, closeTo(1 / 16, 1e-9)); // slow start
      expect(half, closeTo(0.25, 1e-9));
      expect(ramp.isDone(start.add(const Duration(minutes: 4))), isTrue);
      expect(ramp.levelAt(start.add(const Duration(minutes: 9)), 1), 1);
      // A target below the start level is used as-is (never brighter than target).
      final down = SunriseRamp(start: start, from: 0.5);
      expect(down.levelAt(start, 0.2), 0.2);
    });
  });

  group('AssistantState resolvers', () {
    test('sleep hours ignore camera motion', () {
      final moving = _asleep.copyWith(userPresent: true);
      expect(moving.sleepActive, isTrue);
      expect(moving.effectivePresent, isFalse);
      expect(moving.screenAwake, isFalse);
      expect(moving.sleepFace, SleepFace.blackout);
      // By day the same motion wakes the screen as before.
      final day = moving.copyWith(scheduledNight: false);
      expect(day.sleepActive, isFalse);
      expect(day.screenAwake, isTrue);
      expect(day.sleepFace, SleepFace.none);
    });

    test('style, peek, a voice turn and a ringing alarm', () {
      expect(
        _asleep.copyWith(sleepStyle: SleepStyle.dimClock).sleepFace,
        SleepFace.dimClock,
      );
      expect(_asleep.copyWith(sleepPeek: true).sleepFace, SleepFace.peek);
      // A voice turn shows the conversation (at the dim peek backlight).
      final talking = _asleep.copyWith(phase: TurnPhase.listening);
      expect(talking.sleepFace, SleepFace.none);
      expect(sleepBacklightFor(talking), SleepBacklight.peek);
      // A ringing alarm lights the screen and lifts the sleep override entirely.
      final ringing = _asleep.copyWith(
        timers: [
          TimerModel(
            id: 1,
            label: 'alarm',
            deadline: _night,
            total: const Duration(minutes: 1),
            finished: true,
          ),
        ],
      );
      expect(ringing.alarmRinging, isTrue);
      expect(ringing.screenAwake, isTrue);
      expect(ringing.sleepFace, SleepFace.none);
      expect(sleepBacklightFor(ringing), SleepBacklight.none);
      // So does an `alert` banner (the Core lets it through do-not-disturb, #213):
      // otherwise it would sit under the black layer at the lowest backlight.
      final alerted = _asleep.copyWith(
        alertShowing: true,
        sleepDarkOff: true,
        roomDark: true,
      );
      expect(alerted.screenAwake, isTrue);
      expect(alerted.sleepFace, SleepFace.none);
      expect(alerted.lightsOut, isFalse, reason: 'the mic reopens too');
      expect(sleepBacklightFor(alerted), SleepBacklight.none);
      expect(
        alerted.copyWith(alertShowing: false).sleepFace,
        SleepFace.blackout,
      );
      // Blackout and dim clock both sit at the lowest backlight.
      expect(sleepBacklightFor(_asleep), SleepBacklight.dark);
      expect(
        sleepBacklightFor(_asleep.copyWith(sleepStyle: SleepStyle.dimClock)),
        SleepBacklight.dark,
      );
      expect(
        sleepBacklightFor(_asleep.copyWith(sleepPeek: true)),
        SleepBacklight.peek,
      );
      expect(sleepBacklightFor(const AssistantState()), SleepBacklight.none);
    });

    test('clock idle follows the idle screen and the night window', () {
      const byNight = AssistantState(
        idleScreen: IdleScreen.photosByDayClockByNight,
      );
      expect(byNight.clockIdle, isFalse);
      expect(byNight.copyWith(scheduledNight: true).clockIdle, isTrue);
      expect(
        const AssistantState(idleScreen: IdleScreen.clock).clockIdle,
        isTrue,
      );
    });

    test('photos are hidden by the clock face or a sleep face', () {
      expect(const AssistantState(userPresent: true).photosHidden, isFalse);
      expect(
        const AssistantState(idleScreen: IdleScreen.clock).photosHidden,
        isTrue,
      );
      expect(_asleep.photosHidden, isTrue);
      // A voice turn during sleep hours lifts the sleep face; photos show behind it.
      expect(
        _asleep.copyWith(phase: TurnPhase.listening).photosHidden,
        isFalse,
      );
    });
  });

  group('slideshow pause', () {
    // testWidgets for its fake clock: `pump(d)` elapses the slideshow's timer.
    testWidgets('a paused slideshow stops advancing and resumes', (
      tester,
    ) async {
      final s = SlideshowController(interval: const Duration(seconds: 10));
      await s.start();
      expect(s.photos.length, greaterThan(2));
      await tester.pump(const Duration(seconds: 10));
      expect(s.index, 1);

      s.setPaused(true);
      expect(s.paused, isTrue);
      await tester.pump(const Duration(minutes: 5));
      expect(s.index, 1, reason: 'no advance while hidden');
      // An interval change while paused doesn't restart the timer.
      s.setInterval(const Duration(seconds: 20));
      await tester.pump(const Duration(minutes: 5));
      expect(s.index, 1);

      s.setPaused(false);
      await tester.pump(const Duration(seconds: 20));
      expect(s.index, 2);
      s.dispose();
    });
  });

  group('controller', () {
    (AssistantController, StreamController<WakeWordEvent>) make(
      DateTime Function() now, {
      Duration peek = const Duration(milliseconds: 30),
      void Function()? onActivity,
    }) {
      final engine = StreamController<WakeWordEvent>.broadcast();
      final c = AssistantController(
        config: _cfg(),
        startEngine: (_) => engine.stream,
        clock: now,
        sleepPeekFor: peek,
        onUserActivity: onActivity,
      )..start();
      return (c, engine);
    }

    test('a touch during sleep hours peeks, then fades back', () async {
      var activity = 0;
      final (c, engine) = make(() => _night, onActivity: () => activity++);
      addTearDown(() {
        c.dispose();
        engine.close();
      });
      c.updateCoveredCamera(CoveredCameraMode.clock, const NightWindow());
      c.updateSleepSettings(
        enabled: true,
        style: SleepStyle.blackout,
        idleScreen: IdleScreen.clock,
      );
      expect(c.inSleepHours, isTrue);

      // Motion in the room never wakes it.
      engine.add(wakeEvent(WakeWordEventKind.presence, present: true));
      await Future<void>.delayed(Duration.zero);
      expect(c.state.screenAwake, isFalse);
      expect(c.state.sleepFace, SleepFace.blackout);

      c.noteTouch();
      expect(activity, 1);
      expect(c.state.sleepFace, SleepFace.peek);
      await Future<void>.delayed(const Duration(milliseconds: 60));
      expect(c.state.sleepPeek, isFalse);
      expect(c.state.sleepFace, SleepFace.blackout);
    });

    test('outside sleep hours a touch is only activity', () {
      var activity = 0;
      final (c, engine) = make(() => _day, onActivity: () => activity++);
      addTearDown(() {
        c.dispose();
        engine.close();
      });
      c.updateSleepSettings(
        enabled: true,
        style: SleepStyle.blackout,
        idleScreen: IdleScreen.photos,
      );
      expect(c.inSleepHours, isFalse);
      c.noteTouch();
      expect(activity, 1);
      expect(c.state.sleepPeek, isFalse);
    });

    test('turning sleep hours off ends a peek', () {
      final (c, engine) = make(() => _night, peek: const Duration(hours: 1));
      addTearDown(() {
        c.dispose();
        engine.close();
      });
      c.updateSleepSettings(
        enabled: true,
        style: SleepStyle.dimClock,
        idleScreen: IdleScreen.clock,
      );
      c.noteTouch();
      expect(c.state.sleepPeek, isTrue);
      c.updateSleepSettings(
        enabled: false,
        style: SleepStyle.dimClock,
        idleScreen: IdleScreen.clock,
      );
      expect(c.state.sleepPeek, isFalse);
      expect(c.state.sleepFace, SleepFace.none);
    });

    test('agenda pushes and the alarm slot', () {
      final (c, engine) = make(() => _day);
      addTearDown(() {
        c.dispose();
        engine.close();
      });
      final start = DateTime(2026, 12, 9, 15, 30);
      c.applyAgendaPush(
        '{"title":"Dentist","start_ms":${start.millisecondsSinceEpoch}}',
      );
      expect(c.state.nextEvent, AgendaEvent(title: 'Dentist', start: start));
      expect(c.state.nextEvent!.isSoon(_day), isTrue);
      expect(c.state.nextEvent!.isSoon(DateTime(2026, 12, 9, 10)), isFalse);
      c.applyAgendaPush('');
      expect(c.state.nextEvent, isNull);
      c.applyAgendaPush('not json');
      expect(c.state.nextEvent, isNull);

      final alarm = DateTime(2026, 12, 10, 6, 30);
      c.setNextAlarm(alarm);
      expect(c.state.nextAlarm, alarm);
      c.setNextAlarm(null);
      expect(c.state.nextAlarm, isNull);
    });
  });

  group('brightness', () {
    late List<double> calls;
    const channel = MethodChannel('test/sleep_brightness');

    setUp(() {
      calls = <double>[];
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(channel, (call) async {
            if (call.method == 'setBrightness') {
              calls.add(call.arguments as double);
            }
            return null;
          });
    });
    tearDown(() {
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(channel, null);
    });

    test('sleep levels override, and leaving sleep fades up', () async {
      var now = DateTime(2026, 12, 9, 7);
      final c = ScreenBrightnessController(
        channel: channel,
        nearBrightness: 1.0,
        awayBrightness: 0.25,
        sunriseDuration: const Duration(minutes: 4),
        sunriseTick: const Duration(hours: 1), // stepped by hand below
        clock: () => now,
      );
      addTearDown(c.dispose);

      await c.apply(false, sleep: SleepBacklight.dark);
      await c.apply(false, sleep: SleepBacklight.peek);
      await c.apply(false, sleep: SleepBacklight.dark);
      expect(calls, [kSleepDarkBrightness, kSleepPeekBrightness, 0.0]);

      // Sleep hours end: no jump to the away level, a sunrise starts from 0.
      await c.apply(false);
      await Future<void>.delayed(Duration.zero);
      expect(c.sunriseActive, isTrue);
      expect(calls.last, 0.0);
      now = now.add(const Duration(minutes: 2));
      // A state emit mid-fade re-applies the eased level; currentLevel (the wake
      // trace's value) reports that, not the 0.25 target — even before awaiting.
      final pending = c.apply(false);
      expect(c.currentLevel, closeTo(0.25 * 0.25, 1e-9));
      expect(c.levelFor(false), 0.25);
      await pending;
      expect(calls.last, closeTo(0.25 * 0.25, 1e-9));
      now = now.add(const Duration(minutes: 3));
      await c.apply(false);
      expect(calls.last, 0.25);
      expect(c.sunriseActive, isFalse);
    });

    test('startSunrise is reusable and a sleep override cancels it', () async {
      final now = DateTime(2026, 12, 9, 6, 30);
      final c = ScreenBrightnessController(
        channel: channel,
        sunriseTick: const Duration(hours: 1),
        clock: () => now,
      );
      addTearDown(c.dispose);
      await c.apply(false, sleep: SleepBacklight.dark);
      c.startSunrise(over: const Duration(minutes: 10));
      expect(c.sunriseActive, isTrue);
      await c.apply(false, sleep: SleepBacklight.dark);
      expect(c.sunriseActive, isFalse);
      expect(
        c.levelFor(true, sleep: SleepBacklight.peek),
        kSleepPeekBrightness,
      );
    });
  });

  group('AmbientScreen', () {
    Future<
      (
        AssistantController,
        StreamController<WakeWordEvent>,
        SlideshowController,
      )
    >
    pump(
      WidgetTester tester, {
      required DateTime Function() now,
      bool sleep = false,
      SleepStyle style = SleepStyle.blackout,
      IdleScreen idle = IdleScreen.clock,
      VoidCallback? onOpenSettings,
    }) async {
      final engine = StreamController<WakeWordEvent>.broadcast();
      final slideshow = SlideshowController();
      final c = AssistantController(
        config: _cfg(),
        startEngine: (_) => engine.stream,
        clock: now,
      )..start();
      c.updateCoveredCamera(CoveredCameraMode.clock, const NightWindow());
      c.updateSleepSettings(enabled: sleep, style: style, idleScreen: idle);
      await slideshow.start();
      await tester.pumpWidget(
        MaterialApp(
          home: AmbientScreen(
            assistant: c,
            slideshow: slideshow,
            onOpenSettings: onOpenSettings,
          ),
        ),
      );
      await tester.pump();
      return (c, engine, slideshow);
    }

    Future<void> teardown(
      WidgetTester tester,
      AssistantController c,
      StreamController<WakeWordEvent> engine,
      SlideshowController slideshow,
    ) async {
      await tester.pumpWidget(const SizedBox.shrink());
      c.dispose();
      slideshow.dispose();
      await engine.close();
    }

    double opacity(WidgetTester tester, String key) =>
        tester.widget<AnimatedOpacity>(find.byKey(Key(key))).opacity;

    testWidgets('the clock face replaces the photos, with its status icons', (
      tester,
    ) async {
      final (c, engine, slideshow) = await pump(tester, now: () => _day);
      expect(opacity(tester, 'clock-face'), 1);
      expect(opacity(tester, 'idle-clock'), 0);
      // Empty slots are hidden.
      expect(find.byKey(const Key('clock-status')), findsNothing);

      c.applyWeatherPush(_weatherJson);
      final soon = DateTime.now().add(const Duration(minutes: 40));
      c.applyAgendaPush(
        '{"title":"Dentist","start_ms":${soon.millisecondsSinceEpoch}}',
      );
      c.setNextAlarm(DateTime.now().add(const Duration(hours: 8)));
      await tester.pump();
      expect(find.byKey(const Key('clock-status-weather')), findsWidgets);
      expect(find.textContaining('72°'), findsWidgets);
      expect(find.textContaining('Dentist'), findsWidgets);
      expect(find.byKey(const Key('clock-status-alarm')), findsWidgets);

      await teardown(tester, c, engine, slideshow);
    });

    testWidgets('photos stay the idle screen by default (daytime unchanged)', (
      tester,
    ) async {
      final (c, engine, slideshow) = await pump(
        tester,
        now: () => _night,
        idle: IdleScreen.photos,
      );
      expect(opacity(tester, 'clock-face'), 0);
      expect(opacity(tester, 'idle-clock'), 1);
      expect(opacity(tester, 'sleep-overlay'), 0);
      await teardown(tester, c, engine, slideshow);
    });

    testWidgets('sleep hours black the screen; a peek shows the clock', (
      tester,
    ) async {
      final (c, engine, slideshow) = await pump(
        tester,
        now: () => _night,
        sleep: true,
      );
      expect(opacity(tester, 'sleep-overlay'), 1);
      expect(opacity(tester, 'sleep-clock'), 0); // blackout: nothing drawn

      c.noteTouch();
      await tester.pump();
      expect(opacity(tester, 'sleep-clock'), 1);
      await tester.pump(kSleepPeekFor + const Duration(seconds: 1));
      expect(opacity(tester, 'sleep-clock'), 0);

      // A voice turn shows (dimmed) without the bright listening ring.
      engine.add(wakeEvent(WakeWordEventKind.detected));
      await tester.pump();
      await tester.pump();
      expect(opacity(tester, 'sleep-overlay'), 0);
      expect(opacity(tester, 'listening-cue'), 0);

      await teardown(tester, c, engine, slideshow);
    });

    testWidgets('settings stay reachable during sleep hours via the peek', (
      tester,
    ) async {
      var opened = 0;
      final (c, engine, slideshow) = await pump(
        tester,
        now: () => _night,
        sleep: true,
        onOpenSettings: () => opened++,
      );
      // Blackout: no settings button drawn, and taps can't reach the one underneath.
      expect(find.byKey(const Key('sleep-open-settings')), findsNothing);
      await tester.tapAt(const Offset(30, 30));
      await tester.pump();
      expect(opened, 0);

      // A touch peeks; the peek offers a dim settings button that works.
      c.noteTouch();
      await tester.pump();
      await tester.tap(find.byKey(const Key('sleep-open-settings')));
      expect(opened, 1);

      await tester.pump(kSleepPeekFor + const Duration(seconds: 1));
      expect(find.byKey(const Key('sleep-open-settings')), findsNothing);
      await teardown(tester, c, engine, slideshow);
    });

    testWidgets('the dim clock style keeps a warm clock up all night', (
      tester,
    ) async {
      final (c, engine, slideshow) = await pump(
        tester,
        now: () => _night,
        sleep: true,
        style: SleepStyle.dimClock,
      );
      expect(opacity(tester, 'sleep-overlay'), 1);
      expect(opacity(tester, 'sleep-clock'), 1);
      await teardown(tester, c, engine, slideshow);
    });
  });

  test('weather data parses for the status icon fixture', () {
    expect(WeatherData.tryParse(_weatherJson), isNotNull);
  });
}
