// The alarm clock on the display (issue #212): the engine's alarm list in the UI
// state, the ringing screen (a slap snoozes, a hold or a swipe stops), the snoozed
// reminder, the sunrise ahead of an alarm, the screen + mic waking in the dark, and the
// alarm list (Settings → Alarms). Scheduling and ringing themselves are Rust
// (`rust/src/engine/alarm.rs`), tested there with the Core offline.

import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/alarm_data.dart';
import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/screen_brightness.dart';
import 'package:anamanti_display/src/engine/wake_word_mode.dart';
import 'package:anamanti_display/src/rust/api/engine.dart';
import 'package:anamanti_display/src/slideshow/photo_source.dart';
import 'package:anamanti_display/src/ui/alarm_ringing_view.dart';
import 'package:anamanti_display/src/ui/ambient_screen.dart';
import 'package:anamanti_display/src/ui/alarms_screen.dart';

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

/// 06:40 on a Wednesday.
final DateTime _now = DateTime(2026, 12, 9, 6, 40);

Map<String, Object?> _alarm({
  int id = 1,
  String status = 'scheduled',
  DateTime? next,
  bool own = true,
  bool sunrise = false,
  String label = 'work',
}) => {
  'id': id,
  'label': label,
  'hour': 6,
  'minute': 45,
  'days': AlarmDays.weekdays,
  'enabled': status != 'off',
  'sound': 'chime',
  'gentle': true,
  'sunrise': sunrise,
  'briefing': true,
  'snooze_mins': 9,
  'device_id': own ? 'dev-b' : 'dev-k',
  'display': own ? 'Bedroom' : 'Kitchen',
  'own': own,
  'status': status,
  'next_ms': (next ?? DateTime(2026, 12, 9, 6, 45)).millisecondsSinceEpoch,
};

String _list(List<Map<String, Object?>> alarms) => jsonEncode(alarms);

class _Rig {
  _Rig({DateTime Function()? clock}) {
    controller = AssistantController(
      config: _cfg(),
      startEngine: (_) => engine.stream,
      clock: clock ?? () => _now,
      alarmActions: AlarmActions(
        snooze: (id, minutes) {
          snoozed.add(id);
          return true;
        },
        stop: (id) {
          stopped.add(id);
          return true;
        },
        snapshot: () => _list([_alarm()]),
      ),
    )..start();
  }

  final engine = StreamController<WakeWordEvent>.broadcast();
  late final AssistantController controller;
  final List<int> snoozed = [];
  final List<int> stopped = [];

  Future<void> alarms(List<Map<String, Object?>> list) async {
    engine.add(wakeEvent(WakeWordEventKind.alarms, alarmsJson: _list(list)));
    await Future<void>.delayed(Duration.zero);
  }

  Future<void> close() async {
    controller.dispose();
    await engine.close();
  }
}

/// Records what the alarm list saves and deletes.
class _FakeEditor implements AlarmEditor {
  final List<AlarmModel> saved = [];
  final List<int> deleted = [];

  @override
  Future<String> save(AlarmModel alarm) async {
    saved.add(alarm);
    return 'Saved.';
  }

  @override
  Future<String> delete(int id) async {
    deleted.add(id);
    return 'Deleted.';
  }
}

void main() {
  group('alarm data', () {
    test('parses the engine list and finds the next own alarm', () {
      final list = AlarmModel.parseList(
        _list([
          _alarm(id: 2, own: false, next: DateTime(2026, 12, 9, 5)),
          _alarm(id: 1),
          {'nonsense': true, 'hour': 'x'},
        ]),
      );
      expect(list.length, 3);
      expect(list[1].timeText, '6:45 AM');
      expect(list[1].repeatText, 'Weekdays');
      expect(list[1].sound, 'chime');
      // Another display's earlier alarm isn't this clock face's next alarm.
      expect(nextOwnAlarm(list), DateTime(2026, 12, 9, 6, 45));
      expect(AlarmModel.parseList('not json'), isEmpty);
      expect(AlarmDays.describe(0x09), 'Mon, Thu');
      expect(list[1].toJson()['snooze_mins'], 9);
    });
  });

  group('controller', () {
    test('reads the saved list at start, then follows the engine', () async {
      final rig = _Rig();
      expect(rig.controller.state.alarms.single.id, 1);
      expect(rig.controller.state.nextAlarm, DateTime(2026, 12, 9, 6, 45));

      await rig.alarms([_alarm(status: 'ringing')]);
      final s = rig.controller.state;
      expect(s.ringingAlarm?.id, 1);
      expect(s.alarmRinging, isTrue);
      expect(s.screenAwake, isTrue);
      expect(s.nextAlarm, isNull, reason: 'nothing scheduled while it rings');

      rig.controller.snoozeAlarm(1);
      rig.controller.stopAlarm(1);
      expect(rig.snoozed, [1]);
      expect(rig.stopped, [1]);
      await rig.close();
    });

    test('a ringing alarm lights the screen and reopens the mic in the dark', () {
      const dark = AssistantState(
        sleepHoursEnabled: true,
        scheduledNight: true,
        userPresent: false,
        roomDark: true,
        sleepDarkOff: true,
      );
      expect(dark.micPaused, isTrue);
      final ringing = dark.copyWith(
        alarms: AlarmModel.parseList(_list([_alarm(status: 'ringing')])),
      );
      expect(ringing.sleepFace, SleepFace.none);
      expect(ringing.lightsOut, isFalse);
      expect(ringing.micPaused, isFalse);
      expect(sleepBacklightFor(ringing), SleepBacklight.none);
      // A wake word that is off for sleep hours listens while it rings ("snooze").
      final quiet = dark.copyWith(
        wakeWordMode: WakeWordMode.offDuringSleepHours,
      );
      expect(quiet.wakeWordListening, isFalse);
      expect(quiet.copyWith(alarms: ringing.alarms).wakeWordListening, isTrue);
      // Another display's ringing alarm doesn't wake this one.
      final elsewhere = dark.copyWith(
        alarms: AlarmModel.parseList(
          _list([_alarm(status: 'ringing', own: false)]),
        ),
      );
      expect(elsewhere.micPaused, isTrue);
    });

    test('a sunrise alarm lifts the screen ahead of time', () async {
      var now = DateTime(2026, 12, 9, 6, 0);
      final rig = _Rig(clock: () => now);
      await rig.alarms([_alarm(sunrise: true)]);
      expect(rig.controller.state.alarmSunrise, isFalse, reason: '45 min out');
      now = DateTime(2026, 12, 9, 6, 40);
      await rig.alarms([_alarm(sunrise: true)]);
      final s = rig.controller.state;
      expect(s.alarmSunrise, isTrue);
      expect(s.screenAwake, isTrue);
      expect(
        sleepBacklightFor(
          s.copyWith(sleepHoursEnabled: true, scheduledNight: true),
        ),
        SleepBacklight.none,
      );
      // Ringing: the sunrise is over (the ringing alarm keeps the screen up).
      await rig.alarms([_alarm(sunrise: true, status: 'ringing')]);
      expect(rig.controller.state.alarmSunrise, isFalse);
      await rig.close();
    });
  });

  group('ringing screen', () {
    late List<String> calls;

    Future<void> pump(WidgetTester tester) async {
      calls = [];
      tester.view.physicalSize = const Size(1280, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        MaterialApp(
          home: AlarmRingingView(
            alarm: AlarmModel.fromJson(_alarm(status: 'ringing'))!,
            onSnooze: () => calls.add('snooze'),
            onStop: () => calls.add('stop'),
            clock: () => _now,
          ),
        ),
      );
    }

    testWidgets('a slap on the big button snoozes', (tester) async {
      await pump(tester);
      expect(find.text('work · 6:45 AM'), findsOneWidget);
      expect(find.text('9 minutes'), findsOneWidget);
      await tester.tap(find.byKey(const Key('alarm-snooze')));
      expect(calls, ['snooze']);
    });

    testWidgets('a quick tap on Stop snoozes too, and says how to stop', (
      tester,
    ) async {
      await pump(tester);
      await tester.tap(find.byKey(const Key('alarm-stop')));
      await tester.pump();
      expect(calls, ['snooze']);
      expect(find.text('Hold or swipe to stop'), findsOneWidget);
      await tester.pump(const Duration(seconds: 4));
    });

    testWidgets('holding Stop for a second stops', (tester) async {
      await pump(tester);
      final g = await tester.startGesture(
        tester.getCenter(find.byKey(const Key('alarm-stop'))),
      );
      await tester.pump(const Duration(milliseconds: 600));
      expect(calls, isEmpty, reason: 'not held long enough yet');
      await tester.pump(const Duration(milliseconds: 600));
      await g.up();
      expect(calls, ['stop']);
    });

    testWidgets('swiping the knob across stops; a short swipe does not', (
      tester,
    ) async {
      await pump(tester);
      final strip = find.byKey(const Key('alarm-stop'));
      final left = tester.getTopLeft(strip) + const Offset(60, 60);
      await tester.dragFrom(left, const Offset(200, 0));
      await tester.pumpAndSettle();
      expect(calls, isEmpty);
      await tester.dragFrom(left, const Offset(1100, 0));
      await tester.pumpAndSettle();
      expect(calls, ['stop']);
    });

    testWidgets('the snoozed reminder turns the alarm off when held', (
      tester,
    ) async {
      var stopped = 0;
      tester.view.physicalSize = const Size(1280, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        MaterialApp(
          home: Center(
            child: SnoozedAlarmChip(
              alarm: AlarmModel.fromJson(
                _alarm(status: 'snoozed', next: DateTime(2026, 12, 9, 6, 54)),
              )!,
              onStop: () => stopped++,
            ),
          ),
        ),
      );
      expect(
        find.text('Snoozed until 6:54 AM · hold to turn off'),
        findsOneWidget,
      );
      await tester.tap(find.byKey(const Key('alarm-snoozed-chip')));
      expect(stopped, 0);
      final g = await tester.startGesture(
        tester.getCenter(find.byKey(const Key('alarm-snoozed-chip'))),
      );
      await tester.pump(const Duration(milliseconds: 1200));
      await g.up();
      expect(stopped, 1);
    });
  });

  group('alarm list', () {
    late ValueNotifier<List<AlarmModel>> alarms;
    late _FakeEditor editor;

    Future<void> pump(WidgetTester tester) async {
      tester.view.physicalSize = const Size(1280, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      editor = _FakeEditor();
      await tester.pumpWidget(
        MaterialApp(
          home: AlarmsScreen(
            listenable: alarms,
            alarms: () => alarms.value,
            editor: editor,
          ),
        ),
      );
    }

    testWidgets('shows an empty state, then the alarms as they arrive', (
      tester,
    ) async {
      alarms = ValueNotifier(const []);
      await pump(tester);
      expect(find.byKey(const Key('alarms-empty')), findsOneWidget);
      alarms.value = AlarmModel.parseList(
        _list([_alarm(), _alarm(id: 2, own: false, label: '')]),
      );
      await tester.pump();
      expect(find.byKey(const Key('alarm-tile-1')), findsOneWidget);
      expect(find.text('Weekdays · work · This display'), findsOneWidget);
      expect(find.text('Weekdays · Kitchen'), findsOneWidget);
    });

    testWidgets('the switch turns an alarm off on the Core', (tester) async {
      alarms = ValueNotifier(AlarmModel.parseList(_list([_alarm()])));
      await pump(tester);
      await tester.tap(find.byKey(const Key('alarm-switch-1')));
      await tester.pump();
      expect(editor.saved.single.id, 1);
      expect(editor.saved.single.enabled, isFalse);
      expect(find.text('Saved.'), findsOneWidget);
    });

    testWidgets('adding an alarm saves a new one with the chosen options', (
      tester,
    ) async {
      alarms = ValueNotifier(const []);
      await pump(tester);
      await tester.tap(find.byKey(const Key('alarms-add')));
      await tester.pumpAndSettle();
      expect(find.text('New alarm'), findsOneWidget);
      for (final d in [0, 2, 4]) {
        await tester.tap(find.byKey(Key('alarm-day-$d')));
        await tester.pump();
      }
      expect(find.text('Mon, Wed, Fri'), findsOneWidget);
      await tester.enterText(find.byKey(const Key('alarm-label')), 'gym');
      await tester.tap(find.byKey(const Key('alarm-briefing')));
      await tester.pump();
      await tester.tap(find.byKey(const Key('alarm-save')));
      await tester.pumpAndSettle();
      final a = editor.saved.single;
      expect(a.id, 0);
      expect((a.hour, a.minute), (7, 0));
      expect(a.days, 0x15);
      expect(a.label, 'gym');
      expect(a.briefing, isTrue);
      expect(a.gentle, isTrue);
    });

    testWidgets('an alarm can be deleted from its editor', (tester) async {
      alarms = ValueNotifier(AlarmModel.parseList(_list([_alarm()])));
      await pump(tester);
      await tester.tap(find.byKey(const Key('alarm-tile-1')));
      await tester.pumpAndSettle();
      expect(find.text('Edit alarm'), findsOneWidget);
      await tester.tap(find.byKey(const Key('alarm-delete')));
      await tester.pumpAndSettle();
      expect(editor.deleted, [1]);
    });
  });

  group('on the ambient screen', () {
    testWidgets(
      'a ringing alarm takes the screen; snooze and stop reach the engine',
      (tester) async {
        tester.view.physicalSize = const Size(1280, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);
        final rig = _Rig();
        final slideshow = SlideshowController();
        var opened = 0;
        await tester.pumpWidget(
          MaterialApp(
            home: AmbientScreen(
              assistant: rig.controller,
              slideshow: slideshow,
              onOpenAlarms: () => opened++,
            ),
          ),
        );
        expect(find.byType(AlarmRingingView), findsNothing);
        rig.engine.add(
          wakeEvent(
            WakeWordEventKind.alarms,
            alarmsJson: _list([_alarm(status: 'ringing')]),
          ),
        );
        await tester.pump();
        await tester.pump();
        expect(find.byType(AlarmRingingView), findsOneWidget);
        await tester.tap(find.byKey(const Key('alarm-snooze')));
        expect(rig.snoozed, [1]);
        // Snoozed: the ringing screen goes, the reminder stays.
        rig.engine.add(
          wakeEvent(
            WakeWordEventKind.alarms,
            alarmsJson: _list([
              _alarm(status: 'snoozed', next: DateTime(2026, 12, 9, 6, 54)),
            ]),
          ),
        );
        await tester.pump();
        await tester.pump();
        expect(find.byType(AlarmRingingView), findsNothing);
        expect(find.byKey(const Key('alarm-snoozed-chip')), findsOneWidget);
        await tester.pumpWidget(const SizedBox.shrink());
        slideshow.dispose();
        await rig.close();
      },
    );
  });
}
