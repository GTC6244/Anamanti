// "In the dark: turn screen and mic off" (issue #206 follow-up). During sleep hours with
// the Blackout look, once the room is dark the display closes the microphone (not just
// the wake word) and keeps the backlight at its lowest. A touch reopens the mic as the
// dim clock shows, so a long-press still talks; a ringing alarm lights the screen.
// Covered without a device: the resolver, what reaches the engine and when, touch to
// talk while the mic is closed, the status chip, the settings and the wake trace line.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/night_schedule.dart';
import 'package:anamanti_display/src/engine/room_mode.dart';
import 'package:anamanti_display/src/engine/screen_brightness.dart';
import 'package:anamanti_display/src/engine/sleep_hours.dart';
import 'package:anamanti_display/src/engine/wake_trace.dart';
import 'package:anamanti_display/src/rust/api/engine.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/ui/status_indicator.dart';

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
  cameraProximity: false,
  proximityMotionThreshold: 0,
  proximityReleaseSecs: 0,
);

/// 02:00 — inside the default 21:00 → 07:00 night window.
final DateTime _night = DateTime(2026, 12, 9, 2);

/// Asleep in a dark room with the setting on: the lights-out state.
const _dark = AssistantState(
  sleepHoursEnabled: true,
  scheduledNight: true,
  userPresent: false,
  roomDark: true,
  sleepDarkOff: true,
);

/// A controller at night with sleep hours on (Blackout), recording the mic pause and
/// wake-word values pushed to the engine and the touch-to-talk requests.
class _Rig {
  _Rig({
    bool darkOff = true,
    SleepStyle style = SleepStyle.blackout,
    Duration peek = const Duration(seconds: 10),
  }) {
    controller = AssistantController(
      config: _cfg(),
      startEngine: (_) => engine.stream,
      clock: () => _night,
      sleepPeekFor: peek,
      startTouchTurn: () {
        touchRequests++;
        return true;
      },
      setWakeWordListening: (_) {},
      setMicPaused: paused.add,
    )..start();
    controller.updateCoveredCamera(
      CoveredCameraMode.clock,
      const NightWindow(),
    );
    controller.updateSleepSettings(
      enabled: true,
      style: style,
      idleScreen: IdleScreen.clock,
      darkOff: darkOff,
    );
  }

  final engine = StreamController<WakeWordEvent>.broadcast();
  late final AssistantController controller;
  int touchRequests = 0;
  final List<bool> paused = [];

  Future<void> send(WakeWordEvent e) async {
    engine.add(e);
    await Future<void>.delayed(Duration.zero);
  }

  Future<void> lights({required bool off}) =>
      send(wakeEvent(WakeWordEventKind.ambientLight, dark: off, lux: 1));

  Future<void> close() async {
    controller.dispose();
    await engine.close();
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  group('resolver', () {
    test('lights out needs the setting, the blackout and a dark room', () {
      expect(_dark.sleepFace, SleepFace.blackout);
      expect(_dark.lightsOut, isTrue);
      expect(_dark.micPaused, isTrue);
      expect(_dark.micOff, isTrue);
      expect(_dark.micMuted, isFalse, reason: 'touch to talk still works');

      expect(_dark.copyWith(sleepDarkOff: false).lightsOut, isFalse);
      expect(_dark.copyWith(roomDark: false).lightsOut, isFalse);
      expect(_dark.copyWith(scheduledNight: false).lightsOut, isFalse);
      expect(_dark.copyWith(sleepHoursEnabled: false).lightsOut, isFalse);
      // The red clock is meant to be seen: it keeps its look and its mic.
      expect(
        _dark.copyWith(sleepStyle: SleepStyle.dimClock).lightsOut,
        isFalse,
      );
      // A touch peek, a voice turn and a ringing alarm all lift it.
      expect(_dark.copyWith(sleepPeek: true).lightsOut, isFalse);
      expect(_dark.copyWith(phase: TurnPhase.listening).lightsOut, isFalse);
      final ringing = _dark.copyWith(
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
      expect(ringing.lightsOut, isFalse);
      expect(sleepBacklightFor(ringing), SleepBacklight.none);
    });

    test('a covered camera on the schedule counts the night as dark', () {
      final covered = _dark.copyWith(
        roomDark: false,
        cameraCovered: true,
        coveredMode: CoveredCameraMode.schedule,
      );
      expect(covered.lightsOut, isTrue);
    });

    test('the backlight sits at the lowest the panel allows', () {
      expect(sleepBacklightFor(_dark), SleepBacklight.dark);
      final b = ScreenBrightnessController();
      expect(
        b.levelFor(false, dark: true, sleep: SleepBacklight.dark),
        kSleepDarkBrightness,
      );
      expect(kSleepDarkBrightness, 0.0);
    });
  });

  group('controller', () {
    test('the mic closes when the room goes dark and reopens on a touch', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      // Pushed once on start (the engine keeps the last value across restarts).
      expect(rig.paused, [false]);

      await rig.lights(off: true);
      expect(rig.controller.state.lightsOut, isTrue);
      expect(rig.paused, [false, true]);

      // A touch: the mic reopens at once, as the peek clock shows.
      rig.controller.noteTouch();
      expect(rig.controller.state.sleepFace, SleepFace.peek);
      expect(rig.paused.last, isFalse);

      // A long-press during the peek talks; the closed-mic state never blocks it.
      rig.controller.startTouchTurn();
      expect(rig.touchRequests, 1);

      // Lights back on: stays open; off again: closes again.
      await rig.lights(off: false);
      expect(rig.paused.last, isFalse);
      final pushes = rig.paused.length;
      await rig.lights(off: false);
      expect(rig.paused, hasLength(pushes), reason: 'only changes are pushed');
    });

    test('the mic closes again when the peek ends', () async {
      final rig = _Rig(peek: const Duration(milliseconds: 20));
      addTearDown(rig.close);
      await rig.lights(off: true);
      rig.controller.noteTouch();
      expect(rig.paused.last, isFalse);
      await Future<void>.delayed(const Duration(milliseconds: 60));
      expect(rig.controller.state.sleepFace, SleepFace.blackout);
      expect(rig.paused, [false, true, false, true]);
    });

    test(
      'a touch-to-talk request is sent even while the mic is closed',
      () async {
        final rig = _Rig();
        addTearDown(rig.close);
        await rig.lights(off: true);
        expect(rig.controller.state.micPaused, isTrue);
        // The mic button / a long-press without the peek in between (the engine reopens
        // the mic before it serves the request).
        rig.controller.startTouchTurn();
        expect(rig.touchRequests, 1);
        await rig.send(wakeEvent(WakeWordEventKind.touchTurn));
        expect(rig.controller.state.micPaused, isFalse);
        expect(rig.paused.last, isFalse);
      },
    );

    test('a ringing alarm reopens the mic and lights the screen', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      await rig.lights(off: true);
      expect(rig.paused.last, isTrue);
      await rig.send(
        wakeEvent(
          WakeWordEventKind.timerStarted,
          timerId: 7,
          timerLabel: 'alarm',
          timerRemainingSecs: 60,
        ),
      );
      await rig.send(wakeEvent(WakeWordEventKind.timerFinished, timerId: 7));
      final s = rig.controller.state;
      expect(s.alarmRinging, isTrue);
      expect(s.screenAwake, isTrue);
      expect(sleepBacklightFor(s), SleepBacklight.none);
      expect(rig.paused.last, isFalse);
    });

    test('with the setting off or the red clock the mic stays open', () async {
      for (final (darkOff, style) in [
        (false, SleepStyle.blackout),
        (true, SleepStyle.dimClock),
      ]) {
        final rig = _Rig(darkOff: darkOff, style: style);
        await rig.lights(off: true);
        expect(rig.paused, [false], reason: 'darkOff=$darkOff style=$style');
        await rig.close();
      }
    });
  });

  group('display', () {
    testWidgets('the status chip says the mic is off', (tester) async {
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: StatusIndicator(
              state: _dark.copyWith(online: true, captureReady: true),
            ),
          ),
        ),
      );
      expect(find.text('Mic off'), findsOneWidget);
    });

    test('the wake trace marks the closed mic', () {
      expect(
        wakeTraceStateLine(_dark, dark: true, brightness: 0),
        allOf(contains('sleep=blackout'), contains('mic=paused')),
      );
      expect(
        wakeTraceStateLine(
          _dark.copyWith(sleepPeek: true),
          dark: true,
          brightness: 0.02,
        ),
        isNot(contains('mic=paused')),
      );
    });
  });

  group('settings', () {
    test(
      'round-trips, is on in the bedroom, and old settings follow the room',
      () {
        const d = AppSettings();
        expect(d.sleepDarkOff, isFalse);
        final on = d.copyWith(sleepDarkOff: true);
        final back = AppSettings.fromJson(on.toJson());
        expect(back.sleepDarkOff, isTrue);
        expect(back, on);
        expect(back.hashCode, on.hashCode);
        expect(back, isNot(d));

        expect(d.withRoomMode(RoomMode.bedroom).sleepDarkOff, isTrue);
        expect(d.withRoomMode(RoomMode.kitchen).sleepDarkOff, isFalse);
        expect(d.withRoomMode(RoomMode.office).sleepDarkOff, isFalse);

        // Saved before the switch existed: the room decides.
        expect(
          AppSettings.fromJson({'roomMode': 'bedroom'}).sleepDarkOff,
          isTrue,
        );
        expect(
          AppSettings.fromJson({'roomMode': 'kitchen'}).sleepDarkOff,
          isFalse,
        );
        expect(AppSettings.fromJson(const {}).sleepDarkOff, isFalse);
        // An explicit choice wins.
        expect(
          AppSettings.fromJson({
            'roomMode': 'bedroom',
            'sleepDarkOff': false,
          }).sleepDarkOff,
          isFalse,
        );
      },
    );
  });
}
