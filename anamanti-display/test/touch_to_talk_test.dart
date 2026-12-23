// Touch to talk + the per-display wake-word switch (issue #206). Covered without a
// device: the gesture on the ambient screen (a long-press starts a turn, a single tap
// only reveals the controls, the slideshow swipe still pages, a tap during a reply
// barges in, a tap while listening stops listening, a long-press works during sleep
// hours), the mic button, the offline
// fallback, the wake-word mode resolver and what reaches the engine, the muted mic,
// the hardware Mute key, the status chip, the settings and the wake trace line.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/night_schedule.dart';
import 'package:anamanti_display/src/engine/room_mode.dart';
import 'package:anamanti_display/src/engine/sleep_hours.dart';
import 'package:anamanti_display/src/engine/wake_trace.dart';
import 'package:anamanti_display/src/engine/wake_word_mode.dart';
import 'package:anamanti_display/src/rust/api/engine.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/slideshow/photo_source.dart';
import 'package:anamanti_display/src/ui/ambient_screen.dart';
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

/// 14:00 — daytime.
final DateTime _day = DateTime(2026, 12, 9, 14);

/// A mic-level event at [rms] (the shared [wakeEvent] factory has no `rms`), for
/// driving the local end-of-speech cue into `processing`.
WakeWordEvent _level(double rms) => WakeWordEvent(
  kind: WakeWordEventKind.level,
  message: '',
  device: '',
  deviceSampleRate: 0,
  channels: 0,
  rms: rms,
  score: 0,
  avgScore: 0,
  threshold: 0,
  gainDb: 0,
  model: '',
  transcript: '',
  reply: '',
  timerId: 0,
  timerLabel: '',
  timerRemainingSecs: 0,
  present: false,
  recipeJson: '',
  weatherJson: '',
  placeJson: '',
  recipeAction: '',
  enrollJson: '',
  alarmsJson: '',
  dark: false,
  lux: 0,
  covered: false,
);

/// A controller on a fake engine stream that records touch-to-talk requests and the
/// wake-word on/off values pushed to the engine.
class _Rig {
  _Rig({DateTime Function()? now, this.engineAccepts = true}) {
    controller = AssistantController(
      config: _cfg(),
      startEngine: (_) => engine.stream,
      clock: now ?? () => _day,
      startTouchTurn: () {
        touchRequests++;
        return engineAccepts;
      },
      stopListening: () {
        stopRequests++;
        return engineAccepts;
      },
      setWakeWordListening: pushed.add,
    )..start();
  }

  final engine = StreamController<WakeWordEvent>.broadcast();
  late final AssistantController controller;
  bool engineAccepts;
  int touchRequests = 0;
  int stopRequests = 0;
  final List<bool> pushed = [];

  /// Feed an engine event and let the stream deliver it.
  Future<void> send(WakeWordEventKind kind, {String recipeAction = ''}) async {
    engine.add(wakeEvent(kind, recipeAction: recipeAction));
    await Future<void>.delayed(Duration.zero);
  }

  Future<void> close() async {
    controller.dispose();
    await engine.close();
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  group('wake-word mode', () {
    test('each mode listens when it should', () {
      for (final (mode, meeting, sleep, listens) in [
        (WakeWordMode.alwaysOn, true, true, true),
        (WakeWordMode.off, false, false, false),
        (WakeWordMode.offDuringMeetings, false, true, true),
        (WakeWordMode.offDuringMeetings, true, false, false),
        (WakeWordMode.offDuringSleepHours, true, false, true),
        (WakeWordMode.offDuringSleepHours, false, true, false),
      ]) {
        expect(
          mode.listens(inMeeting: meeting, sleepHours: sleep),
          listens,
          reason: '$mode meeting=$meeting sleep=$sleep',
        );
      }
    });

    test('the state folds in the muted mic and the Mute key', () {
      const s = AssistantState();
      expect(s.wakeWordListening, isTrue);
      expect(s.copyWith(micMuted: true).wakeWordListening, isFalse);
      expect(s.copyWith(muteButtonOff: true).wakeWordListening, isFalse);
      expect(
        s.copyWith(wakeWordMode: WakeWordMode.off).wakeWordListening,
        isFalse,
      );
      // Sleep hours only count while they are on and it is night.
      final bedside = s.copyWith(
        wakeWordMode: WakeWordMode.offDuringSleepHours,
        sleepHoursEnabled: true,
      );
      expect(bedside.wakeWordListening, isTrue);
      expect(bedside.copyWith(scheduledNight: true).wakeWordListening, isFalse);
    });

    test('the engine is told when the wake word turns off and on', () async {
      final rig = _Rig(now: () => _night);
      addTearDown(rig.close);
      // Pushed once on start (the engine keeps the last value across restarts).
      expect(rig.pushed, [true]);

      rig.controller.updateWakeWordMode(WakeWordMode.off);
      rig.controller.updateWakeWordMode(WakeWordMode.alwaysOn);
      expect(rig.pushed, [true, false, true]);

      // Off during sleep hours: follows the night window and the sleep setting.
      rig.controller.updateWakeWordMode(WakeWordMode.offDuringSleepHours);
      expect(rig.pushed.last, isTrue, reason: 'sleep hours are off');
      rig.controller.updateCoveredCamera(
        CoveredCameraMode.clock,
        const NightWindow(),
      );
      rig.controller.updateSleepSettings(
        enabled: true,
        style: SleepStyle.blackout,
        idleScreen: IdleScreen.clock,
      );
      expect(rig.pushed.last, isFalse);

      // Off during meetings: the meeting hook (#213 fills it in) switches it.
      rig.controller.updateWakeWordMode(WakeWordMode.offDuringMeetings);
      expect(rig.pushed.last, isTrue);
      expect(rig.controller.inMeeting, isFalse);
      rig.controller.setInMeeting(true);
      expect(rig.pushed.last, isFalse);
      rig.controller.setInMeeting(false);
      expect(rig.pushed.last, isTrue);
      // Only changes are pushed.
      final count = rig.pushed.length;
      rig.controller.setInMeeting(false);
      rig.controller.noteUserActivity();
      expect(rig.pushed, hasLength(count));
    });

    test(
      'a muted mic turns the wake word off and blocks touch to talk',
      () async {
        final rig = _Rig();
        addTearDown(rig.close);
        await rig.send(WakeWordEventKind.started);
        await rig.send(WakeWordEventKind.micMuted, recipeAction: 'muted');
        expect(rig.controller.state.micMuted, isTrue);
        expect(rig.pushed.last, isFalse);

        rig.controller.startTouchTurn();
        expect(rig.touchRequests, 0, reason: 'nothing could be heard');

        await rig.send(WakeWordEventKind.micMuted, recipeAction: 'live');
        expect(rig.controller.state.micMuted, isFalse);
        expect(rig.pushed.last, isTrue);
        rig.controller.startTouchTurn();
        expect(rig.touchRequests, 1);
      },
    );

    test('the hardware Mute key toggles the wake word', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      await rig.send(WakeWordEventKind.muteButton);
      expect(rig.controller.state.wakeWordListening, isFalse);
      expect(rig.pushed.last, isFalse);
      await rig.send(WakeWordEventKind.muteButton);
      expect(rig.controller.state.wakeWordListening, isTrue);
      expect(rig.pushed.last, isTrue);
    });
  });

  group('touch turn', () {
    test('starts a fresh turn like a wake word, but is no detection', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      await rig.send(WakeWordEventKind.started);
      rig.controller.startTouchTurn();
      expect(rig.touchRequests, 1);
      await rig.send(WakeWordEventKind.touchTurn);
      final s = rig.controller.state;
      expect(s.phase, TurnPhase.listening);
      expect(s.listening, isTrue);
      expect(s.detectionSeq, 0, reason: 'not a wake detection');
    });

    test('with no engine the offline state shows at once', () async {
      final rig = _Rig(engineAccepts: false);
      addTearDown(rig.close);
      await rig.send(WakeWordEventKind.started);
      await rig.send(WakeWordEventKind.connecting);
      await rig.send(WakeWordEventKind.disconnected, recipeAction: '');
      rig.controller.startTouchTurn();
      expect(rig.touchRequests, 1);
      final s = rig.controller.state;
      expect(s.phase, TurnPhase.idle);
      expect(s.online, isFalse);
      expect(s.turnActive, isFalse, reason: 'never stuck listening');
    });

    test('no Core: the turn ends in the usual offline state', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      await rig.send(WakeWordEventKind.started);
      rig.controller.startTouchTurn();
      await rig.send(WakeWordEventKind.touchTurn);
      // What the engine sends when discovery finds no Core.
      rig.engine.add(
        wakeEvent(
          WakeWordEventKind.disconnected,
          message: 'no Wyoming host: timed out',
        ),
      );
      await Future<void>.delayed(Duration.zero);
      final s = rig.controller.state;
      expect(s.phase, TurnPhase.idle);
      expect(s.online, isFalse);
    });
  });

  group('stop listening', () {
    test('ends a listening turn at once and stays online', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      await rig.send(WakeWordEventKind.started);
      await rig.send(WakeWordEventKind.touchTurn);
      await rig.send(WakeWordEventKind.streaming);
      rig.controller.stopListening();
      expect(rig.stopRequests, 1);
      expect(rig.controller.state.phase, TurnPhase.idle);
      expect(rig.controller.state.listening, isFalse);
      // The stopped turn's last events can't bring the ring back.
      await rig.send(WakeWordEventKind.streaming);
      await rig.send(WakeWordEventKind.transcript);
      expect(rig.controller.state.phase, TurnPhase.idle);
      rig.engine.add(
        wakeEvent(WakeWordEventKind.disconnected, message: 'turn complete'),
      );
      await Future<void>.delayed(Duration.zero);
      expect(rig.controller.state.online, isTrue);
      expect(rig.controller.state.stoppedListening, isTrue);
      // The next turn is an ordinary one, and takes the note away.
      await rig.send(WakeWordEventKind.detected);
      expect(rig.controller.state.stoppedListening, isFalse);
      await rig.send(WakeWordEventKind.streaming);
      expect(rig.controller.state.phase, TurnPhase.listening);
    });

    test('stops while still connecting too', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      await rig.send(WakeWordEventKind.started);
      await rig.send(WakeWordEventKind.detected);
      await rig.send(WakeWordEventKind.connecting);
      rig.controller.stopListening();
      expect(rig.stopRequests, 1);
      expect(rig.controller.state.phase, TurnPhase.idle);
    });

    test('does nothing unless listening', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      await rig.send(WakeWordEventKind.started);
      rig.controller.stopListening();
      await rig.send(WakeWordEventKind.touchTurn);
      await rig.send(WakeWordEventKind.transcript);
      rig.controller.stopListening();
      expect(rig.stopRequests, 0);
      expect(rig.controller.state.phase, TurnPhase.thinking);
    });

    test('a refused stop still ends the turn but swallows nothing', () async {
      final rig = _Rig(engineAccepts: false);
      addTearDown(rig.close);
      await rig.send(WakeWordEventKind.started);
      await rig.send(WakeWordEventKind.touchTurn);
      await rig.send(WakeWordEventKind.streaming);
      rig.controller.stopListening();
      expect(rig.stopRequests, 1);
      expect(rig.controller.state.phase, TurnPhase.idle);
      expect(rig.controller.state.showStoppedNotice, isTrue);
      // No stop is pending in the engine, so its next turn events count.
      await rig.send(WakeWordEventKind.detected);
      await rig.send(WakeWordEventKind.streaming);
      expect(rig.controller.state.phase, TurnPhase.listening);
      await rig.send(WakeWordEventKind.connecting);
      expect(rig.controller.state.phase, TurnPhase.connecting);
    });

    testWidgets('the notice timer releases a stop that never ended', (
      tester,
    ) async {
      final rig = _Rig();
      rig.engine.add(wakeEvent(WakeWordEventKind.started));
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      rig.engine.add(wakeEvent(WakeWordEventKind.streaming));
      await tester.pump();
      rig.controller.stopListening();
      expect(rig.stopRequests, 1);
      // The stopped turn's events are still dropped while the note is up.
      rig.engine.add(wakeEvent(WakeWordEventKind.connecting));
      await tester.pump();
      expect(rig.controller.state.phase, TurnPhase.idle);

      // No `disconnected` ever comes (no network to act on the stop); the note's
      // timer lets turn events through again.
      await tester.pump(AssistantController.stoppedNoticeFor);
      expect(rig.controller.state.stoppedListening, isFalse);
      rig.engine.add(wakeEvent(WakeWordEventKind.connecting));
      await tester.pump();
      expect(rig.controller.state.phase, TurnPhase.connecting);
      await rig.close();
    });

    test('the note says how to start again', () {
      const s = AssistantState(stoppedListening: true);
      expect(s.stoppedNoticeHint, "I'll wake again when you ask.");
      expect(
        s.copyWith(wakeWordMode: WakeWordMode.off).stoppedNoticeHint,
        'Touch and hold the screen when you need me.',
      );
      expect(
        s.copyWith(muteButtonOff: true).stoppedNoticeHint,
        'Touch and hold the screen when you need me.',
      );
      // A muted mic blocks touch to talk too.
      expect(
        s.copyWith(micMuted: true).stoppedNoticeHint,
        'Turn the microphone back on when you need me.',
      );
      expect(
        s
            .copyWith(micMuted: true, wakeWordMode: WakeWordMode.off)
            .stoppedNoticeHint,
        'Turn the microphone back on when you need me.',
      );
      // Never during sleep hours.
      expect(s.showStoppedNotice, isTrue);
      expect(
        s
            .copyWith(sleepHoursEnabled: true, scheduledNight: true)
            .showStoppedNotice,
        isFalse,
      );
    });
  });

  group('AmbientScreen', () {
    Future<(_Rig, SlideshowController)> pump(
      WidgetTester tester, {
      DateTime Function()? now,
      bool sleep = false,
      bool settings = true,
    }) async {
      final rig = _Rig(now: now);
      final slideshow = SlideshowController();
      rig.controller.updateCoveredCamera(
        CoveredCameraMode.clock,
        const NightWindow(),
      );
      rig.controller.updateSleepSettings(
        enabled: sleep,
        style: SleepStyle.blackout,
        idleScreen: IdleScreen.photos,
      );
      await slideshow.start();
      await tester.pumpWidget(
        MaterialApp(
          home: Listener(
            // The app shell's touch hook (main.dart): a touch peeks during sleep hours.
            onPointerDown: (_) => rig.controller.noteTouch(),
            child: AmbientScreen(
              assistant: rig.controller,
              slideshow: slideshow,
              onOpenSettings: settings ? () {} : null,
              onTalk: rig.controller.startTouchTurn,
              onStopListening: rig.controller.stopListening,
            ),
          ),
        ),
      );
      rig.engine.add(wakeEvent(WakeWordEventKind.started));
      await tester.pump();
      return (rig, slideshow);
    }

    Future<void> teardown(
      WidgetTester tester,
      _Rig rig,
      SlideshowController slideshow,
    ) async {
      await tester.pumpWidget(const SizedBox.shrink());
      slideshow.dispose();
      await rig.close();
    }

    double opacity(WidgetTester tester, String key) =>
        tester.widget<AnimatedOpacity>(find.byKey(Key(key))).opacity;

    testWidgets('a long-press starts a turn with the listening ring', (
      tester,
    ) async {
      final (rig, slideshow) = await pump(tester);
      await tester.longPressAt(const Offset(400, 300));
      expect(rig.touchRequests, 1);
      // The engine answers like a wake detection.
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      await tester.pump();
      expect(opacity(tester, 'listening-cue'), 1);
      expect(find.text('Listening'), findsOneWidget);
      await teardown(tester, rig, slideshow);
    });

    testWidgets('a single tap only reveals the controls', (tester) async {
      final (rig, slideshow) = await pump(tester);
      await tester.tapAt(const Offset(400, 300));
      await tester.pump(const Duration(milliseconds: 400));
      expect(rig.touchRequests, 0);
      expect(rig.controller.state.phase, TurnPhase.idle);
      // The gear and the mic button appear together.
      final gear = find.byKey(const Key('open-settings'));
      final mic = find.byKey(const Key('touch-talk-button'));
      expect(
        tester
            .widget<AnimatedOpacity>(
              find
                  .ancestor(of: gear, matching: find.byType(AnimatedOpacity))
                  .first,
            )
            .opacity,
        greaterThan(0),
      );
      expect(
        tester
            .widget<AnimatedOpacity>(
              find
                  .ancestor(of: mic, matching: find.byType(AnimatedOpacity))
                  .first,
            )
            .opacity,
        greaterThan(0),
      );
      // The mic button starts a turn.
      await tester.tap(mic);
      expect(rig.touchRequests, 1);
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('the slideshow swipe still pages the photos', (tester) async {
      final (rig, slideshow) = await pump(tester);
      final before = slideshow.index;
      await tester.fling(
        find.byType(AmbientScreen),
        const Offset(-300, 0),
        1000,
      );
      await tester.pump();
      expect(slideshow.index, isNot(before));
      expect(rig.touchRequests, 0);
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('a tap while a reply plays barges in', (tester) async {
      final (rig, slideshow) = await pump(tester);
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      rig.engine.add(wakeEvent(WakeWordEventKind.transcript, transcript: 'hi'));
      rig.engine.add(wakeEvent(WakeWordEventKind.speaking));
      // One pump delivers the events, the next rebuilds with them.
      await tester.pump();
      await tester.pump();
      expect(rig.controller.state.audioPlaying, isTrue);

      await tester.tapAt(const Offset(400, 300));
      await tester.pump();
      expect(rig.touchRequests, 1, reason: 'the tap barges in');
      // The engine flushes the reply and starts the new turn.
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      await tester.pump();
      expect(rig.controller.state.phase, TurnPhase.listening);
      expect(rig.controller.state.audioPlaying, isFalse);

      // Once the reply is done, a tap is just a tap again.
      rig.engine.add(
        wakeEvent(WakeWordEventKind.disconnected, message: 'turn complete'),
      );
      rig.engine.add(wakeEvent(WakeWordEventKind.speakingDone));
      await tester.pump();
      await tester.pump();
      await tester.tapAt(const Offset(400, 300));
      expect(rig.touchRequests, 1);
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('a tap while listening stops listening', (tester) async {
      final (rig, slideshow) = await pump(tester);
      rig.engine.add(wakeEvent(WakeWordEventKind.detected));
      rig.engine.add(wakeEvent(WakeWordEventKind.streaming));
      await tester.pump();
      await tester.pump();
      expect(opacity(tester, 'listening-cue'), 1);

      await tester.tapAt(const Offset(400, 300));
      await tester.pump();
      expect(rig.stopRequests, 1);
      expect(rig.touchRequests, 0, reason: 'a stop, not a new turn');
      expect(opacity(tester, 'listening-cue'), 0);
      // A silent note says it stopped and how to start again.
      expect(opacity(tester, 'stopped-listening-notice'), 1);
      expect(find.text('Stopped listening'), findsOneWidget);
      expect(find.text("I'll wake again when you ask."), findsOneWidget);

      // Idle again: a tap is just a tap.
      rig.engine.add(
        wakeEvent(WakeWordEventKind.disconnected, message: 'turn complete'),
      );
      await tester.pump();
      await tester.tapAt(const Offset(400, 300));
      expect(rig.stopRequests, 1);
      // The note goes on its own.
      await tester.pump(AssistantController.stoppedNoticeFor);
      await tester.pump();
      expect(rig.controller.state.stoppedListening, isFalse);
      expect(find.text('Stopped listening'), findsNothing);
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('with the wake word off the note says to touch and hold', (
      tester,
    ) async {
      final (rig, slideshow) = await pump(tester);
      rig.controller.updateWakeWordMode(WakeWordMode.off);
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      await tester.pump();
      await tester.pump();
      await tester.tapAt(const Offset(400, 300));
      await tester.pump();
      expect(
        find.text('Touch and hold the screen when you need me.'),
        findsOneWidget,
      );
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('with the mic muted the note says to turn it back on', (
      tester,
    ) async {
      final (rig, slideshow) = await pump(tester);
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      // Muted mid-turn: the turn is still listening.
      rig.engine.add(
        wakeEvent(WakeWordEventKind.micMuted, recipeAction: 'muted'),
      );
      await tester.pump();
      await tester.pump();
      expect(rig.controller.state.listening, isTrue);
      await tester.tapAt(const Offset(400, 300));
      await tester.pump();
      expect(rig.stopRequests, 1);
      expect(
        find.text('Turn the microphone back on when you need me.'),
        findsOneWidget,
      );
      expect(
        find.text('Touch and hold the screen when you need me.'),
        findsNothing,
      );
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('a tap during the local processing cue does nothing', (
      tester,
    ) async {
      var now = _day;
      final (rig, slideshow) = await pump(tester, now: () => now);
      // Speech, then enough trailing silence: the local end-of-speech cue.
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      rig.engine.add(wakeEvent(WakeWordEventKind.streaming));
      await tester.pump();
      rig.engine.add(_level(0.05));
      await tester.pump();
      now = now.add(const Duration(milliseconds: 700));
      rig.engine.add(_level(0.001));
      await tester.pump();
      await tester.pump();
      expect(rig.controller.state.phase, TurnPhase.processing);

      await tester.tapAt(const Offset(400, 300));
      await tester.pump();
      expect(rig.stopRequests, 0, reason: 'the ring is already gone');
      expect(rig.touchRequests, 0);
      expect(rig.controller.state.phase, TurnPhase.processing);
      expect(rig.controller.state.stoppedListening, isFalse);
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('a tap during a follow-up listen stops listening', (
      tester,
    ) async {
      final (rig, slideshow) = await pump(tester);
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      rig.engine.add(wakeEvent(WakeWordEventKind.transcript, transcript: 'hi'));
      rig.engine.add(wakeEvent(WakeWordEventKind.speaking));
      rig.engine.add(wakeEvent(WakeWordEventKind.listeningFollowup));
      await tester.pump();
      await tester.pump();
      expect(rig.controller.state.followUp, isTrue);
      expect(rig.controller.state.listening, isTrue);

      await tester.tapAt(const Offset(400, 300));
      await tester.pump();
      expect(rig.stopRequests, 1);
      expect(rig.touchRequests, 0, reason: 'a stop, not a barge-in');
      expect(rig.controller.state.phase, TurnPhase.idle);
      expect(rig.controller.state.followUp, isFalse);
      expect(opacity(tester, 'stopped-listening-notice'), 1);
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('during sleep hours a tap stops listening without the note', (
      tester,
    ) async {
      final (rig, slideshow) = await pump(
        tester,
        now: () => _night,
        sleep: true,
      );
      await tester.longPressAt(const Offset(400, 300));
      expect(rig.touchRequests, 1);
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      await tester.pump();
      await tester.pump();
      expect(rig.controller.state.listening, isTrue);

      await tester.tapAt(const Offset(400, 300));
      await tester.pump();
      expect(rig.stopRequests, 1);
      expect(rig.controller.state.phase, TurnPhase.idle);
      expect(rig.controller.state.stoppedListening, isTrue);
      // A dark bedroom stays dark: no bright text.
      expect(rig.controller.state.showStoppedNotice, isFalse);
      expect(opacity(tester, 'stopped-listening-notice'), 0);
      expect(find.text('Stopped listening'), findsNothing);
      await tester.pump(const Duration(seconds: 11));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('a long-press during sleep hours still starts a turn', (
      tester,
    ) async {
      final (rig, slideshow) = await pump(
        tester,
        now: () => _night,
        sleep: true,
      );
      expect(opacity(tester, 'sleep-overlay'), 1);
      await tester.longPressAt(const Offset(400, 300));
      expect(rig.touchRequests, 1);
      rig.engine.add(wakeEvent(WakeWordEventKind.touchTurn));
      await tester.pump();
      // The turn lifts the sleep face; the bright ring stays muted at night.
      expect(rig.controller.state.sleepFace, SleepFace.none);
      expect(opacity(tester, 'listening-cue'), 0);
      await tester.pump(const Duration(seconds: 11));
      await teardown(tester, rig, slideshow);
    });

    testWidgets('without onTalk there is no gesture or mic button', (
      tester,
    ) async {
      final rig = _Rig();
      final slideshow = SlideshowController();
      await slideshow.start();
      await tester.pumpWidget(
        MaterialApp(
          home: AmbientScreen(
            assistant: rig.controller,
            slideshow: slideshow,
            onOpenSettings: () {},
          ),
        ),
      );
      expect(find.byKey(const Key('touch-talk-button')), findsNothing);
      await tester.longPressAt(const Offset(400, 300));
      expect(rig.touchRequests, 0);
      await tester.pump(const Duration(seconds: 6));
      await teardown(tester, rig, slideshow);
    });
  });

  group('StatusIndicator', () {
    Future<void> show(WidgetTester tester, AssistantState s) =>
        tester.pumpWidget(
          MaterialApp(
            home: Scaffold(body: StatusIndicator(state: s)),
          ),
        );

    testWidgets('a mic-off glyph shows while the wake word is off', (
      tester,
    ) async {
      const live = AssistantState(online: true, captureReady: true);
      await show(tester, live);
      expect(find.byKey(const Key('status-wake-off')), findsNothing);
      expect(find.byKey(const Key('status-ready-dot')), findsOneWidget);

      await show(tester, live.copyWith(wakeWordMode: WakeWordMode.off));
      expect(find.byKey(const Key('status-wake-off')), findsOneWidget);
      expect(find.byKey(const Key('status-ready-dot')), findsOneWidget);
    });

    testWidgets('a muted mic says so instead of the healthy dot', (
      tester,
    ) async {
      await show(
        tester,
        const AssistantState(online: true, captureReady: true, micMuted: true),
      );
      expect(find.text('Mic off'), findsOneWidget);
      expect(find.byKey(const Key('status-ready-dot')), findsNothing);
      expect(find.byKey(const Key('status-wake-off')), findsNothing);
    });
  });

  group('settings', () {
    test('the wake-word mode round-trips and follows the room', () {
      const d = AppSettings();
      expect(d.wakeWordMode, WakeWordMode.alwaysOn);
      final off = d.copyWith(wakeWordMode: WakeWordMode.offDuringSleepHours);
      final back = AppSettings.fromJson(off.toJson());
      expect(back.wakeWordMode, WakeWordMode.offDuringSleepHours);
      expect(back, off);
      expect(back.hashCode, off.hashCode);
      // A missing or unknown value falls back to the saved room's default.
      expect(
        AppSettings.fromJson({'wakeWordMode': 'nonsense'}).wakeWordMode,
        WakeWordMode.alwaysOn,
      );
      expect(
        AppSettings.fromJson({
          'roomMode': 'bedroom',
          'wakeWordMode': 'nonsense',
        }).wakeWordMode,
        WakeWordMode.off,
      );
      // Rooms pick a sensible default.
      expect(d.withRoomMode(RoomMode.bedroom).wakeWordMode, WakeWordMode.off);
      expect(
        d.withRoomMode(RoomMode.office).wakeWordMode,
        WakeWordMode.offDuringMeetings,
      );
      expect(
        d.withRoomMode(RoomMode.kitchen).wakeWordMode,
        WakeWordMode.alwaysOn,
      );
    });

    test('the wake trace marks a window with the wake word off', () {
      const s = AssistantState();
      expect(
        wakeTraceStateLine(s, dark: false, brightness: 1),
        isNot(contains('wake=off')),
      );
      expect(
        wakeTraceStateLine(
          s.copyWith(micMuted: true),
          dark: false,
          brightness: 1,
        ),
        allOf(contains('wake=off'), contains('mic=muted')),
      );
    });
  });
}
