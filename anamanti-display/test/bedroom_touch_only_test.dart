// Bedroom is touch only (the wake word is off at all hours): the room default, the
// one-time upgrade of a display 1.0.36 settings file, and that nothing turns the wake
// word back on in a Bedroom outside sleep hours — not a ringing alarm or timer, an
// `alert`, the end of the dark, an engine restart, the Mute key or the muted mic.
//
// The user report: a Bedroom-mode display picked up room talk as wake words (scores
// 0.41–0.52) in the afternoon, outside sleep hours, when the Bedroom default was
// "Off during sleep hours".

import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/night_schedule.dart';
import 'package:anamanti_display/src/engine/room_mode.dart';
import 'package:anamanti_display/src/engine/wake_word_mode.dart';
import 'package:anamanti_display/src/rust/api/engine.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/settings/settings_store.dart';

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

/// A settings file as display 1.0.36 saved it for a display moved to Bedroom (no
/// `settingsVersion`; the room picker wrote the old default "Off during sleep hours").
Map<String, dynamic> _v1036({
  String room = 'bedroom',
  String wake = 'offDuringSleepHours',
}) => <String, dynamic>{
  'orchestratorKey': '',
  'deviceId': 'anamanti-140ac5942aca',
  'deviceName': 'Office',
  'roomMode': room,
  'idleScreen': room == 'bedroom' ? 'clock' : 'photos',
  'sleepHoursEnabled': room == 'bedroom',
  'sleepStyle': 'blackout',
  'sleepDarkOff': room == 'bedroom',
  'wakeWordMode': wake,
  'calendarMeetings': room == 'office',
  'wakeWord': 'hey_jarvis',
  'threshold': 0.45,
  'activeThreshold': 0.7,
  'smoothingWindow': 2,
  'fireOnPeak': false,
  'nightStartMinutes': 21 * 60,
  'nightEndMinutes': 7 * 60,
  'photoSource': 'drive',
  'driveFolderIds': ['fld-1'],
  'followHouseholdWakeWord': true,
};

/// 16:52 — inside the window the false fires happened in (outside sleep hours).
final DateTime _afternoon = DateTime(2026, 12, 9, 16, 52);

/// The app's start-up order (`main.dart` `_startEngine`): a controller seeded with the
/// saved wake-word setting, started, then handed the sleep settings.
class _Rig {
  _Rig(this.settings, {required DateTime Function() now}) {
    controller = AssistantController(
      config: _cfg(),
      startEngine: (_) => engine.stream,
      clock: now,
      setWakeWordListening: pushed.add,
      setMicPaused: (_) {},
      wakeWordMode: settings.wakeWordMode,
    )..start();
    controller.updateCoveredCamera(
      settings.coveredCameraMode,
      settings.nightWindow,
    );
    controller.updateSleepSettings(
      enabled: settings.sleepHoursEnabled,
      style: settings.sleepStyle,
      idleScreen: settings.idleScreen,
      darkOff: settings.sleepDarkOff,
    );
    controller.updateWakeWordMode(settings.wakeWordMode);
    controller.updateDndSettings(calendarMeetings: settings.calendarMeetings);
  }

  final AppSettings settings;
  final engine = StreamController<WakeWordEvent>.broadcast();
  late final AssistantController controller;
  final List<bool> pushed = [];

  Future<void> send(WakeWordEvent e) async {
    engine.add(e);
    await Future<void>.delayed(Duration.zero);
  }

  Future<void> close() async {
    controller.dispose();
    await engine.close();
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  group('room default', () {
    test('Bedroom is touch only; Kitchen and Office are unchanged', () {
      expect(RoomMode.bedroom.defaultWakeWordMode, WakeWordMode.off);
      expect(RoomMode.kitchen.defaultWakeWordMode, WakeWordMode.alwaysOn);
      expect(
        RoomMode.office.defaultWakeWordMode,
        WakeWordMode.offDuringMeetings,
      );
      final bedroom = const AppSettings().withRoomMode(RoomMode.bedroom);
      expect(bedroom.wakeWordMode, WakeWordMode.off);
      expect(WakeWordMode.off.label, 'Off (touch only)');
    });
  });

  group('upgrade from 1.0.36', () {
    late Directory dir;
    late File file;
    late SettingsStore store;

    setUp(() async {
      dir = await Directory.systemTemp.createTemp('bedroom_touch_only');
      file = File('${dir.path}/settings.json');
      store = SettingsStore(fileResolver: () async => file);
    });
    tearDown(() async {
      if (await dir.exists()) await dir.delete(recursive: true);
    });

    Future<Map<String, dynamic>> saved() async =>
        jsonDecode(await file.readAsString()) as Map<String, dynamic>;

    test('Bedroom on the old default becomes touch only, saved, once', () async {
      await file.writeAsString(jsonEncode(_v1036()));

      final loaded = await store.load();
      expect(loaded.roomMode, RoomMode.bedroom);
      expect(loaded.wakeWordMode, WakeWordMode.off);
      // Everything else is kept.
      expect(loaded.deviceName, 'Office');
      expect(loaded.threshold, 0.45);
      expect(loaded.sleepHoursEnabled, isTrue);
      expect(loaded.driveFolderIds, ['fld-1']);
      // Persisted at once, with the version marker.
      final onDisk = await saved();
      expect(onDisk['wakeWordMode'], 'off');
      expect(onDisk['settingsVersion'], kSettingsVersion);

      // The user then deliberately picks "Off during sleep hours": never overridden.
      await store.save(
        loaded.copyWith(wakeWordMode: WakeWordMode.offDuringSleepHours),
      );
      final again = await store.load();
      expect(again.wakeWordMode, WakeWordMode.offDuringSleepHours);
      expect((await saved())['wakeWordMode'], 'offDuringSleepHours');
    });

    test('a wake setting the user chose in Bedroom is kept', () async {
      for (final wake in ['alwaysOn', 'offDuringMeetings', 'off']) {
        await file.writeAsString(jsonEncode(_v1036(wake: wake)));
        final loaded = await store.load();
        expect(loaded.wakeWordMode.name, wake, reason: wake);
        expect((await saved())['settingsVersion'], kSettingsVersion);
      }
    });

    test('other rooms are left alone', () async {
      for (final room in ['kitchen', 'office']) {
        await file.writeAsString(jsonEncode(_v1036(room: room)));
        final loaded = await store.load();
        expect(
          loaded.wakeWordMode,
          WakeWordMode.offDuringSleepHours,
          reason: room,
        );
      }
    });

    test('a file already at the current version is not migrated', () {
      final current = {..._v1036(), 'settingsVersion': kSettingsVersion};
      final m = migrateSettingsJson(current);
      expect(m.changed, isFalse);
      expect(
        AppSettings.fromJson(m.json).wakeWordMode,
        WakeWordMode.offDuringSleepHours,
      );
    });

    test('the pure step: version 1 Bedroom + Off during sleep hours only', () {
      final m = migrateSettingsJson(_v1036());
      expect(m.changed, isTrue);
      expect(m.json['wakeWordMode'], 'off');
      expect(m.json['settingsVersion'], kSettingsVersion);
      // An empty (pre-room) file just gets the marker.
      final empty = migrateSettingsJson(<String, dynamic>{});
      expect(empty.changed, isTrue);
      expect(empty.json, {'settingsVersion': kSettingsVersion});
    });

    test(
      'a Bedroom file with no or an unknown wake setting is touch only',
      () async {
        for (final wake in [null, 'someFutureMode']) {
          final json = _v1036()..remove('wakeWordMode');
          if (wake != null) json['wakeWordMode'] = wake;
          await file.writeAsString(jsonEncode(json));
          final loaded = await store.load();
          expect(loaded.wakeWordMode, WakeWordMode.off, reason: '$wake');
        }
        // Other rooms take their own default.
        await file.writeAsString(
          jsonEncode(_v1036(room: 'kitchen')..remove('wakeWordMode')),
        );
        expect((await store.load()).wakeWordMode, WakeWordMode.alwaysOn);
      },
    );

    test(
      'a corrupt, truncated or empty file fails closed (wake word off)',
      () async {
        final full = jsonEncode(_v1036());
        for (final bad in [
          '',
          '   ',
          full.substring(0, full.length ~/ 2),
          '[1, 2]',
          'null',
        ]) {
          await file.writeAsString(bad);
          final loaded = await store.load();
          expect(loaded.wakeWordMode, WakeWordMode.off, reason: bad);
          expect(loaded, SettingsStore.unreadable, reason: bad);
          // Kept aside, so the first save (the device id) doesn't destroy it.
          expect(await File('${file.path}.corrupt').readAsString(), bad);
        }
        // The next save writes a good file that loads as saved.
        await store.save(
          SettingsStore.unreadable.copyWith(deviceId: 'anamanti-1'),
        );
        expect((await store.load()).deviceId, 'anamanti-1');
        expect((await store.load()).wakeWordMode, WakeWordMode.off);
      },
    );

    test(
      'save replaces the file atomically and leaves no temp files',
      () async {
        await store.save(const AppSettings().withRoomMode(RoomMode.bedroom));
        await store.save(
          const AppSettings()
              .withRoomMode(RoomMode.bedroom)
              .copyWith(deviceName: 'B'),
        );
        expect(dir.listSync().map((e) => e.uri.pathSegments.last), [
          'settings.json',
        ]);
        final onDisk = await saved();
        expect(onDisk['deviceName'], 'B');
        expect(onDisk['wakeWordMode'], 'off');
      },
    );

    test('a file from a newer version keeps its version when saved', () async {
      final newer = {..._v1036(), 'settingsVersion': kSettingsVersion + 1};
      await file.writeAsString(jsonEncode(newer));
      final loaded = await store.load();
      // Not migrated: a newer build's choice is kept.
      expect(loaded.wakeWordMode, WakeWordMode.offDuringSleepHours);
      await store.save(loaded.copyWith(deviceName: 'Bedside'));
      expect((await saved())['settingsVersion'], kSettingsVersion + 1);
    });
  });

  group('the wake word never listens in Bedroom outside sleep hours', () {
    final bedroom = const AppSettings().withRoomMode(RoomMode.bedroom);

    test('the engine is told before it starts', () async {
      final events = <String>[];
      final engine = StreamController<WakeWordEvent>.broadcast();
      final controller = AssistantController(
        config: _cfg(),
        startEngine: (_) {
          events.add('start');
          return engine.stream;
        },
        clock: () => _afternoon,
        setWakeWordListening: (on) => events.add('listen=$on'),
        setMicPaused: (_) {},
        wakeWordMode: bedroom.wakeWordMode,
      )..start();
      addTearDown(() async {
        controller.dispose();
        await engine.close();
      });
      expect(events, ['listen=false', 'start']);
    });

    test('from the first push to the engine, and after a restart', () async {
      final rig = _Rig(bedroom, now: () => _afternoon);
      addTearDown(rig.close);
      expect(rig.controller.state.sleepActive, isFalse, reason: 'afternoon');
      expect(rig.controller.state.wakeWordListening, isFalse);
      expect(rig.pushed, [
        false,
      ], reason: 'never told to listen, even at start');

      // An engine restart re-sends the value: still off.
      rig.controller.start();
      expect(rig.pushed, everyElement(isFalse));
    });

    test('not while an alarm or timer rings', () async {
      final rig = _Rig(bedroom, now: () => _afternoon);
      addTearDown(rig.close);
      await rig.send(
        wakeEvent(
          WakeWordEventKind.alarms,
          alarmsJson: jsonEncode([
            {
              'id': 1,
              'label': 'nap',
              'hour': 16,
              'minute': 50,
              'days': 0x7f,
              'enabled': true,
              'sound': 'chime',
              'gentle': true,
              'sunrise': false,
              'briefing': false,
              'snooze_mins': 9,
              'device_id': 'dev-b',
              'display': 'Office',
              'own': true,
              'status': 'ringing',
              'next_ms': _afternoon.millisecondsSinceEpoch,
            },
          ]),
        ),
      );
      expect(rig.controller.state.alarmRinging, isTrue);
      expect(rig.controller.state.wakeWordListening, isFalse);

      await rig.send(
        wakeEvent(
          WakeWordEventKind.timerStarted,
          timerId: 7,
          timerLabel: 'tea',
          timerRemainingSecs: 60,
        ),
      );
      await rig.send(wakeEvent(WakeWordEventKind.timerFinished, timerId: 7));
      expect(rig.controller.state.wakeWordListening, isFalse);
      expect(rig.pushed, everyElement(isFalse));
    });

    test('not for an alert, the dark ending, the Mute key or the mic', () async {
      final rig = _Rig(bedroom, now: () => _afternoon);
      addTearDown(rig.close);

      rig.controller.setAlertShowing(true);
      rig.controller.setAlertShowing(false);

      await rig.send(
        wakeEvent(WakeWordEventKind.ambientLight, dark: true, lux: 1),
      );
      await rig.send(
        wakeEvent(WakeWordEventKind.ambientLight, dark: false, lux: 200),
      );

      // The Mute key toggles twice (off, then "back on"), the mic mutes and unmutes.
      await rig.send(wakeEvent(WakeWordEventKind.muteButton));
      await rig.send(wakeEvent(WakeWordEventKind.muteButton));
      await rig.send(
        wakeEvent(WakeWordEventKind.micMuted, recipeAction: 'muted'),
      );
      await rig.send(
        wakeEvent(WakeWordEventKind.micMuted, recipeAction: 'live'),
      );

      // A meeting starting and ending, and user activity.
      rig.controller.setInMeeting(true);
      rig.controller.setInMeeting(false);
      rig.controller.noteUserActivity();

      expect(rig.controller.state.wakeWordListening, isFalse);
      expect(rig.pushed, everyElement(isFalse));
    });

    test('nor during sleep hours, nor as they end', () async {
      var now = DateTime(2026, 12, 9, 23);
      final rig = _Rig(bedroom, now: () => now);
      addTearDown(rig.close);
      expect(rig.controller.state.sleepActive, isTrue);
      expect(rig.controller.state.wakeWordListening, isFalse);
      now = DateTime(2026, 12, 10, 7, 30);
      // Sleep hours end (the night window is re-checked when settings apply).
      rig.controller.updateCoveredCamera(
        CoveredCameraMode.clock,
        const NightWindow(),
      );
      rig.controller.updateSleepSettings(
        enabled: bedroom.sleepHoursEnabled,
        style: bedroom.sleepStyle,
        idleScreen: bedroom.idleScreen,
        darkOff: bedroom.sleepDarkOff,
      );
      expect(rig.controller.state.sleepActive, isFalse);
      expect(rig.controller.state.wakeWordListening, isFalse);
      expect(rig.pushed, everyElement(isFalse));
    });

    test('only changing the setting turns it on', () async {
      final rig = _Rig(bedroom, now: () => _afternoon);
      addTearDown(rig.close);
      rig.controller.updateWakeWordMode(WakeWordMode.alwaysOn);
      expect(rig.pushed.last, isTrue);
    });
  });
}
