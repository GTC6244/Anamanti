// Per-display Do Not Disturb (issue #213), without a device: the one place the inputs
// are combined (`resolveDnd`: manual overrides the schedule, a manual OFF lasts until the
// next schedule change, the manual setting expires, quiet time wins), the controller
// (what reaches the engine, sleep-hours edges, expiry, the voice command, the household
// quiet time, the calendar meeting signal and the wake word), the moon in the status
// chip, the quick button and the Settings tab, and the saved settings.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/dnd.dart';
import 'package:anamanti_display/src/engine/night_schedule.dart';
import 'package:anamanti_display/src/engine/notification_controller.dart';
import 'package:anamanti_display/src/engine/room_mode.dart';
import 'package:anamanti_display/src/engine/sleep_hours.dart';
import 'package:anamanti_display/src/engine/wake_word_mode.dart';
import 'package:anamanti_display/src/rust/api/engine.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/ui/dnd_controls.dart';
import 'package:anamanti_display/src/ui/notification_banner.dart';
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

/// One push to the engine's do-not-disturb.
typedef _Pushed = ({bool active, String reason, int untilMs});

/// A controller on a fake engine stream with a settable clock, recording what reaches
/// the engine and what is saved.
class _Rig {
  _Rig({DateTime? at}) : now = at ?? _day {
    controller = AssistantController(
      config: _cfg(),
      startEngine: (_) => engine.stream,
      clock: () => now,
      setWakeWordListening: wake.add,
      setDoNotDisturb:
          ({
            required bool active,
            required String reason,
            required int untilMs,
          }) => pushed.add((active: active, reason: reason, untilMs: untilMs)),
      persistDnd: ({DndManual? manual, MeetingToggle? meeting}) =>
          saved.add((manual, meeting)),
    )..start();
  }

  DateTime now;
  final engine = StreamController<WakeWordEvent>.broadcast();
  late final AssistantController controller;
  final List<bool> wake = [];
  final List<_Pushed> pushed = [];
  final List<(DndManual?, MeetingToggle?)> saved = [];

  /// Turn sleep hours on (default night window) and re-read the clock.
  void sleepHours({bool enabled = true}) {
    controller.updateCoveredCamera(
      CoveredCameraMode.clock,
      const NightWindow(),
    );
    controller.updateSleepSettings(
      enabled: enabled,
      style: SleepStyle.blackout,
      idleScreen: IdleScreen.clock,
    );
  }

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

  group('combining the inputs (resolveDnd)', () {
    final now = DateTime(2026, 12, 9, 12);
    final later = now.add(const Duration(hours: 2));

    test('nothing on: not in DND', () {
      expect(
        resolveDnd(sleepHours: false, meeting: false, now: now),
        DndStatus.off,
      );
    });

    test('the schedule: sleep hours and meetings', () {
      final sleep = resolveDnd(sleepHours: true, meeting: false, now: now);
      expect(sleep.active, isTrue);
      expect(sleep.reason, DndReason.sleepHours);
      final meeting = resolveDnd(
        sleepHours: true,
        meeting: true,
        meetingEnds: later,
        now: now,
      );
      expect(meeting.reason, DndReason.meeting, reason: 'meeting is named');
      expect(meeting.until, later);
    });

    test('manual ON overrides the schedule and lasts until its end time', () {
      final manual = DndManual(on: true, until: later);
      final on = resolveDnd(
        manual: manual,
        sleepHours: false,
        meeting: false,
        now: now,
      );
      expect(on.active, isTrue);
      expect(on.reason, DndReason.manual);
      expect(on.until, later);
      // A schedule change doesn't end it.
      expect(
        resolveDnd(
          manual: manual,
          sleepHours: true,
          meeting: false,
          now: now,
        ).reason,
        DndReason.manual,
      );
      // It expires.
      final expired = resolveDnd(
        manual: manual,
        sleepHours: false,
        meeting: false,
        now: later,
      );
      expect(expired.active, isFalse);
      expect(expired.manualSpent, isTrue);
      // Without an end it lasts until turned off.
      expect(
        resolveDnd(
          manual: const DndManual(on: true),
          sleepHours: false,
          meeting: false,
          now: DateTime(2030),
        ).active,
        isTrue,
      );
    });

    test(
      'manual OFF overrides the schedule until the schedule next changes',
      () {
        // Turned off during sleep hours.
        const off = DndManual(on: false, autoAtSet: true);
        final stillNight = resolveDnd(
          manual: off,
          sleepHours: true,
          meeting: false,
          now: now,
        );
        expect(stillNight.active, isFalse);
        expect(stillNight.manualSpent, isFalse);
        // Sleep hours end: the manual OFF is spent.
        final morning = resolveDnd(
          manual: off,
          sleepHours: false,
          meeting: false,
          now: now,
        );
        expect(morning.active, isFalse);
        expect(morning.manualSpent, isTrue);
        // A manual OFF set with nothing on lapses when the schedule turns on.
        final meeting = resolveDnd(
          manual: const DndManual(on: false, autoAtSet: false),
          sleepHours: false,
          meeting: true,
          now: now,
        );
        expect(meeting.active, isTrue);
        expect(meeting.manualSpent, isTrue);
      },
    );

    test(
      'the household quiet time wins over a manual OFF and ends on time',
      () {
        final quiet = resolveDnd(
          manual: const DndManual(on: false),
          sleepHours: false,
          meeting: false,
          quietUntil: later,
          now: now,
        );
        expect(quiet.active, isTrue);
        expect(quiet.reason, DndReason.quietTime);
        expect(quiet.until, later);
        expect(
          resolveDnd(
            sleepHours: false,
            meeting: false,
            quietUntil: later,
            now: later,
          ).active,
          isFalse,
        );
        // A manual ON still reads as manual.
        expect(
          resolveDnd(
            manual: const DndManual(on: true),
            sleepHours: false,
            meeting: false,
            quietUntil: later,
            now: now,
          ).reason,
          DndReason.manual,
        );
      },
    );

    test('the manual setting round-trips through JSON', () {
      final m = DndManual(on: true, until: later, autoAtSet: true);
      expect(DndManual.fromJson(m.toJson()), m);
      expect(DndManual.fromJson('bad'), isNull);
      final t = MeetingToggle(until: later);
      expect(MeetingToggle.fromJson(t.toJson()), t);
      expect(MeetingToggle.fromJson(null), isNull);
    });
  });

  group('the controller', () {
    test('touch DND reaches the engine and is saved', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      expect(rig.pushed.last.active, isFalse);
      final until = _day.add(const Duration(hours: 2));
      rig.controller.setDoNotDisturb(on: true, until: until);
      expect(rig.pushed.last, (
        active: true,
        reason: 'manual',
        untilMs: until.millisecondsSinceEpoch,
      ));
      expect(rig.saved.last.$1?.on, isTrue);
      rig.controller.setDoNotDisturb(on: false);
      expect(rig.pushed.last.active, isFalse);
      // Only changes are pushed.
      final n = rig.pushed.length;
      rig.controller.noteUserActivity();
      expect(rig.pushed, hasLength(n));
    });

    test('sleep hours are DND; turned off at night it stays off until morning, '
        'and the next night is DND again', () async {
      final rig = _Rig(at: _night);
      addTearDown(rig.close);
      rig.sleepHours();
      expect(rig.controller.dnd.reason, DndReason.sleepHours);
      expect(rig.pushed.last.reason, 'sleep_hours');

      rig.controller.setDoNotDisturb(on: false);
      expect(rig.controller.dnd.active, isFalse, reason: 'manual overrides');

      // Morning: sleep hours end and the manual OFF is spent (and cleared).
      rig.now = _day;
      rig.sleepHours();
      expect(rig.controller.dnd.active, isFalse);
      expect(rig.controller.state.dndManual, isNull);
      await Future<void>.delayed(Duration.zero);
      expect(rig.saved.last.$1, isNull, reason: 'the cleared setting is saved');

      // The next night is DND again.
      rig.now = _night.add(const Duration(days: 1));
      rig.sleepHours();
      expect(rig.controller.dnd.active, isTrue);
    });

    test('a manual DND expires on its own', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      rig.controller.setDoNotDisturb(
        on: true,
        until: _day.add(const Duration(milliseconds: 40)),
      );
      expect(rig.controller.dnd.active, isTrue);
      rig.now = _day.add(const Duration(milliseconds: 40));
      await Future<void>.delayed(const Duration(milliseconds: 80));
      expect(rig.controller.dnd.active, isFalse);
      expect(rig.controller.state.dndManual, isNull);
      expect(rig.pushed.last.active, isFalse);
    });

    test(
      'voice: "do not disturb for two hours" and "I\'m in a meeting"',
      () async {
        final rig = _Rig();
        addTearDown(rig.close);
        final until = _day.add(const Duration(hours: 2)).millisecondsSinceEpoch;
        await rig.send(
          WakeWordEventKind.doNotDisturb,
          recipeAction: '{"set":"dnd","on":true,"until_ms":$until}',
        );
        expect(rig.controller.dnd.reason, DndReason.manual);
        expect(rig.controller.dnd.until?.millisecondsSinceEpoch, until);

        rig.controller.updateWakeWordMode(WakeWordMode.offDuringMeetings);
        await rig.send(
          WakeWordEventKind.doNotDisturb,
          recipeAction: '{"set":"meeting","on":true}',
        );
        expect(rig.controller.inMeeting, isTrue);
        expect(
          rig.wake.last,
          isFalse,
          reason: 'the wake word follows its setting',
        );
        await rig.send(
          WakeWordEventKind.doNotDisturb,
          recipeAction: '{"set":"meeting","on":false}',
        );
        expect(rig.controller.inMeeting, isFalse);
        expect(rig.wake.last, isTrue);
        // Garbage is ignored.
        await rig.send(WakeWordEventKind.doNotDisturb, recipeAction: 'nope');
        expect(rig.controller.dnd.reason, DndReason.manual);
      },
    );

    test('the household quiet time from the Core', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      final until = _day.add(const Duration(hours: 1));
      rig.controller.applyQuietTime(until);
      expect(rig.controller.dnd.reason, DndReason.quietTime);
      expect(rig.pushed.last.reason, 'quiet_time');
      // A manual OFF doesn't end it.
      rig.controller.setDoNotDisturb(on: false);
      expect(rig.controller.dnd.active, isTrue);
      rig.controller.applyQuietTime(null);
      expect(rig.controller.dnd.active, isFalse);
      // A time already past is ignored.
      rig.controller.applyQuietTime(_day.subtract(const Duration(minutes: 1)));
      expect(rig.controller.state.quietUntil, isNull);
    });

    test('a calendar event happening now is a meeting where calendar '
        'meetings count (the office default)', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      rig.controller.updateWakeWordMode(WakeWordMode.offDuringMeetings);
      final end = _day.add(const Duration(minutes: 30)).millisecondsSinceEpoch;
      rig.controller.applyAgendaPush(
        '{"now":{"title":"Standup","end_ms":$end}}',
      );
      expect(rig.controller.state.calendarMeeting?.title, 'Standup');
      expect(rig.controller.inMeeting, isFalse, reason: 'not counted here');
      expect(rig.controller.dnd.active, isFalse);

      rig.controller.updateDndSettings(calendarMeetings: true);
      expect(rig.controller.inMeeting, isTrue);
      expect(rig.controller.dnd.reason, DndReason.meeting);
      expect(rig.controller.dnd.until?.millisecondsSinceEpoch, end);
      expect(rig.wake.last, isFalse);

      // The meeting ends.
      rig.now = DateTime.fromMillisecondsSinceEpoch(end);
      rig.controller.applyAgendaPush('');
      expect(rig.controller.inMeeting, isFalse);
      expect(rig.wake.last, isTrue);
    });

    test('the next event becomes the meeting when it starts', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      rig.controller.updateDndSettings(calendarMeetings: true);
      final start = _day.add(const Duration(minutes: 10));
      final end = _day.add(const Duration(minutes: 40));
      rig.controller.applyAgendaPush(
        '{"title":"Review","start_ms":${start.millisecondsSinceEpoch},'
        '"end_ms":${end.millisecondsSinceEpoch}}',
      );
      expect(rig.controller.inMeeting, isFalse);
      rig.now = start;
      rig.controller.noteTouch(); // any later state change re-resolves
      rig.controller.updateDndSettings(calendarMeetings: true);
      expect(rig.controller.inMeeting, isTrue);
      expect(rig.controller.dnd.until, end);
    });

    test('restoring the saved manual setting and meeting', () async {
      final rig = _Rig();
      addTearDown(rig.close);
      rig.controller.updateDndSettings(
        calendarMeetings: false,
        manual: const DndManual(on: true),
        meeting: const MeetingToggle(),
        restore: true,
      );
      expect(rig.controller.dnd.reason, DndReason.manual);
      expect(rig.controller.inMeeting, isTrue);
      // One that ran out while the app was closed is dropped.
      rig.controller.updateDndSettings(
        calendarMeetings: false,
        manual: DndManual(
          on: true,
          until: _day.subtract(const Duration(hours: 1)),
        ),
        restore: true,
      );
      expect(rig.controller.state.dndManual, isNull);
      expect(rig.controller.dnd.active, isFalse);
    });
  });

  group('on screen', () {
    Widget host(Widget child) => MaterialApp(
      home: Scaffold(
        backgroundColor: Colors.black,
        body: Center(child: child),
      ),
    );

    testWidgets('the status chip shows a moon while in DND', (tester) async {
      const off = AssistantState(online: true, captureReady: true);
      await tester.pumpWidget(host(const StatusIndicator(state: off)));
      expect(find.byKey(const Key('status-dnd')), findsNothing);
      const on = AssistantState(
        online: true,
        captureReady: true,
        dndManual: DndManual(on: true),
      );
      await tester.pumpWidget(host(const StatusIndicator(state: on)));
      expect(find.byKey(const Key('status-dnd')), findsOneWidget);
      expect(find.bySemanticsLabel('Do not disturb'), findsOneWidget);
      // Beside the wake-off glyph when both apply.
      const both = AssistantState(
        online: true,
        captureReady: true,
        wakeWordMode: WakeWordMode.off,
        dndManual: DndManual(on: true),
      );
      await tester.pumpWidget(host(const StatusIndicator(state: both)));
      expect(find.byKey(const Key('status-dnd')), findsOneWidget);
      expect(find.byKey(const Key('status-wake-off')), findsOneWidget);
    });

    testWidgets('the quick button turns DND on and off', (tester) async {
      final rig = _Rig();
      // Disposed in the body: its expiry timer must not outlive the widget test.
      addTearDown(rig.engine.close);
      await tester.pumpWidget(
        host(
          ListenableBuilder(
            listenable: rig.controller,
            builder: (context, _) =>
                DndQuickButton(assistant: rig.controller, enabled: true),
          ),
        ),
      );
      await tester.tap(find.byKey(const Key('dnd-quick-button')));
      await tester.pumpAndSettle();
      expect(find.text('Do not disturb is off'), findsOneWidget);
      await tester.tap(find.byKey(const Key('dnd-quick-two-hours')));
      await tester.pumpAndSettle();
      expect(rig.controller.dnd.reason, DndReason.manual);
      expect(rig.controller.dnd.until, isNotNull);

      await tester.tap(find.byKey(const Key('dnd-quick-button')));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const Key('dnd-quick-off')));
      await tester.pumpAndSettle();
      expect(rig.controller.dnd.active, isFalse);

      await tester.tap(find.byKey(const Key('dnd-quick-button')));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const Key('dnd-quick-meeting')));
      await tester.pumpAndSettle();
      expect(rig.controller.inMeeting, isTrue);
      expect(rig.controller.dnd.reason, DndReason.meeting);
      await tester.pumpWidget(const SizedBox());
      rig.controller.dispose();
    });

    testWidgets('the "While you were busy" banner opens into its list', (
      tester,
    ) async {
      const note = NotifyEvent(
        kind: 'notification',
        id: 's-1',
        priority: 'info',
        title: 'While you were busy: 2 notifications',
        body: 'Bins · Parcel',
        itemsJson: '',
        quietUntilMs: 0,
      );
      final items = HeldNotification.parseAll(
        '[{"id":"1","title":"Parcel","body":"At the door"},'
        '{"id":"2","title":"Bins","body":""}]',
      );
      var dismissed = 0;
      Widget banner({required bool expanded}) => MaterialApp(
        home: Scaffold(
          body: NotificationBanner(
            notification: note,
            onDismiss: () => dismissed++,
            onTap: () {},
            items: items,
            expanded: expanded,
          ),
        ),
      );
      await tester.pumpWidget(banner(expanded: false));
      expect(find.byKey(const Key('notify-summary-hint')), findsOneWidget);
      expect(find.byKey(const Key('notify-summary-list')), findsNothing);
      await tester.pumpWidget(banner(expanded: true));
      expect(find.byKey(const Key('notify-summary-list')), findsOneWidget);
      expect(find.text('Parcel'), findsOneWidget);
      expect(find.text('At the door'), findsOneWidget);
      await tester.tap(find.byKey(const Key('notify-close')));
      expect(dismissed, 1);
    });

    test('the status line names the reason and the end', () {
      expect(describeDnd(DndStatus.off), 'Do not disturb is off');
      expect(
        describeDnd(
          DndStatus(
            active: true,
            reason: DndReason.meeting,
            until: DateTime(2026, 12, 9, 15, 30),
          ),
        ),
        'In a meeting until 3:30 PM',
      );
      expect(
        describeDnd(const DndStatus(active: true, reason: DndReason.quietTime)),
        'Quiet time for the whole house',
      );
    });
  });

  group('saved settings', () {
    test('calendar meetings default on in the office and round-trip', () {
      final office = const AppSettings().withRoomMode(RoomMode.office);
      expect(office.calendarMeetings, isTrue);
      expect(
        const AppSettings().withRoomMode(RoomMode.kitchen).calendarMeetings,
        isFalse,
      );
      // An older settings file takes the room's default.
      expect(
        AppSettings.fromJson({'roomMode': 'office'}).calendarMeetings,
        isTrue,
      );
      final saved = office.copyWith(
        calendarMeetings: false,
        dndManual: const DndManual(on: true, autoAtSet: true),
        meetingManual: MeetingToggle(until: DateTime(2026, 12, 9, 15)),
      );
      final back = AppSettings.fromJson(saved.toJson());
      expect(back.calendarMeetings, isFalse);
      expect(back.dndManual, saved.dndManual);
      expect(back.meetingManual, saved.meetingManual);
      final cleared = back.copyWith(
        clearDndManual: true,
        clearMeetingManual: true,
      );
      expect(AppSettings.fromJson(cleared.toJson()).dndManual, isNull);
    });
  });
}
