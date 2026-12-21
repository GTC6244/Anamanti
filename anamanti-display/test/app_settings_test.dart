// Every AppSettings field must take part in ==, hashCode, copyWith and the JSON round
// trip. The settings screen drops an edit that compares equal to what it last saved, so
// a field left out of == is silently never saved or applied (it happened to
// `calendarMeetings`). Adding a field to toJson without a case here fails the test.

import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/dnd.dart';
import 'package:anamanti_display/src/engine/night_schedule.dart';
import 'package:anamanti_display/src/engine/room_mode.dart';
import 'package:anamanti_display/src/engine/sleep_hours.dart';
import 'package:anamanti_display/src/engine/wake_word_mode.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';

T _other<T>(List<T> values, T current) =>
    values.firstWhere((v) => v != current);

void main() {
  final until = DateTime.fromMillisecondsSinceEpoch(1765000000000);
  // Defaults, plus the optional fields set, so clearing them is a change too.
  final base = const AppSettings().copyWith(
    dndManual: DndManual(on: true, until: until),
    meetingManual: MeetingToggle(until: until),
  );

  // One change per field, keyed by its JSON name.
  final changes = <String, AppSettings>{
    'orchestratorKey': base.copyWith(orchestratorKey: 'mac-2'),
    'deviceId': base.copyWith(deviceId: 'anamanti-000000000001'),
    'deviceName': base.copyWith(deviceName: 'Office'),
    'roomMode': base.copyWith(roomMode: _other(RoomMode.values, base.roomMode)),
    'idleScreen': base.copyWith(
      idleScreen: _other(IdleScreen.values, base.idleScreen),
    ),
    'sleepHoursEnabled': base.copyWith(
      sleepHoursEnabled: !base.sleepHoursEnabled,
    ),
    'sleepStyle': base.copyWith(
      sleepStyle: _other(SleepStyle.values, base.sleepStyle),
    ),
    'sleepDarkOff': base.copyWith(sleepDarkOff: !base.sleepDarkOff),
    'wakeWordMode': base.copyWith(
      wakeWordMode: _other(WakeWordMode.values, base.wakeWordMode),
    ),
    'calendarMeetings': base.copyWith(calendarMeetings: !base.calendarMeetings),
    'dndManual': base.copyWith(dndManual: const DndManual(on: false)),
    'meetingManual': base.copyWith(meetingManual: const MeetingToggle()),
    'wakeWord': base.copyWith(wakeWord: 'alexa'),
    'threshold': base.copyWith(threshold: 0.3),
    'activeThreshold': base.copyWith(activeThreshold: 0.9),
    'smoothingWindow': base.copyWith(smoothingWindow: 5),
    'fireOnPeak': base.copyWith(fireOnPeak: !base.fireOnPeak),
    'playbackBufferSecs': base.copyWith(playbackBufferSecs: 60),
    'captureGainDb': base.copyWith(captureGainDb: 6.0),
    'useAudioRecord': base.copyWith(useAudioRecord: !base.useAudioRecord),
    'platformNs': base.copyWith(platformNs: !base.platformNs),
    'platformAgc': base.copyWith(platformAgc: !base.platformAgc),
    'platformAec': base.copyWith(platformAec: !base.platformAec),
    'endpointCueEnabled': base.copyWith(
      endpointCueEnabled: !base.endpointCueEnabled,
    ),
    'endpointSilenceMs': base.copyWith(endpointSilenceMs: 900),
    'endpointRmsThreshold': base.copyWith(endpointRmsThreshold: 0.05),
    'listeningRingEnabled': base.copyWith(
      listeningRingEnabled: !base.listeningRingEnabled,
    ),
    'ringReactivity': base.copyWith(ringReactivity: 2.0),
    'ringAttack': base.copyWith(ringAttack: 0.3),
    'ringRelease': base.copyWith(ringRelease: 0.3),
    'ringDecay': base.copyWith(ringDecay: 0.9),
    'dimDelaySecs': base.copyWith(dimDelaySecs: 60),
    'nightDimEnabled': base.copyWith(nightDimEnabled: !base.nightDimEnabled),
    'nightDarkLux': base.copyWith(nightDarkLux: 20.0),
    'coveredCameraMode': base.copyWith(
      coveredCameraMode: _other(
        CoveredCameraMode.values,
        base.coveredCameraMode,
      ),
    ),
    'nightStartMinutes': base.copyWith(nightStartMinutes: 22 * 60),
    'nightEndMinutes': base.copyWith(nightEndMinutes: 6 * 60),
    'slideIntervalSecs': base.copyWith(slideIntervalSecs: 30),
    'fitPhotoWhole': base.copyWith(fitPhotoWhole: !base.fitPhotoWhole),
    'filterPhotos': base.copyWith(filterPhotos: !base.filterPhotos),
    'rejectedPhotoIds': base.copyWith(rejectedPhotoIds: const ['x']),
    'photoSource': base.copyWith(
      photoSource: _other(PhotoSourceKind.values, base.photoSource),
    ),
    'ambientRefreshToken': base.copyWith(ambientRefreshToken: 'r'),
    'ambientDeviceId': base.copyWith(ambientDeviceId: 'd'),
    'ambientLinked': base.copyWith(ambientLinked: !base.ambientLinked),
    'driveRefreshToken': base.copyWith(driveRefreshToken: 'r'),
    'driveFolderIds': base.copyWith(driveFolderIds: const ['fld']),
    'driveFoldersLocal': base.copyWith(
      driveFoldersLocal: !base.driveFoldersLocal,
    ),
    'driveLinked': base.copyWith(driveLinked: !base.driveLinked),
    'driveClientId': base.copyWith(driveClientId: 'id'),
    'driveClientSecret': base.copyWith(driveClientSecret: 'secret'),
    'autoUpdateEnabled': base.copyWith(
      autoUpdateEnabled: !base.autoUpdateEnabled,
    ),
    'updateBaseUrl': base.copyWith(updateBaseUrl: 'https://example.com/a'),
    'fontScale': base.copyWith(fontScale: 1.2),
    'advancedMode': base.copyWith(advancedMode: !base.advancedMode),
    'followHouseholdWakeWord': base.copyWith(
      followHouseholdWakeWord: !base.followHouseholdWakeWord,
    ),
  };

  test('every saved field has a case here', () {
    expect(changes.keys.toSet(), base.toJson().keys.toSet());
  });

  test('the base round-trips through JSON', () {
    final back = AppSettings.fromJson(base.toJson());
    expect(back, base);
    expect(back.hashCode, base.hashCode);
  });

  for (final MapEntry(key: field, value: changed) in changes.entries) {
    test('$field takes part in ==, hashCode, copyWith and JSON', () {
      // copyWith changed it (and only it, as JSON shows).
      final diff = changed
          .toJson()
          .entries
          .where((e) => '${e.value}' != '${base.toJson()[e.key]}')
          .map((e) => e.key)
          .toSet();
      final missing = base.toJson().keys.toSet().difference(
        changed.toJson().keys.toSet(),
      );
      expect(diff.union(missing), {field});
      // ==, hashCode.
      expect(changed == base, isFalse, reason: '$field missing from ==');
      expect(
        changed.hashCode == base.hashCode,
        isFalse,
        reason: '$field missing from hashCode',
      );
      expect(changed.copyWith(), changed);
      // JSON keeps it.
      final back = AppSettings.fromJson(changed.toJson());
      expect(back, changed);
      expect(back.hashCode, changed.hashCode);
    });
  }
}
