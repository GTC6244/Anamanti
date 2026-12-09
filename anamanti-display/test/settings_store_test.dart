// Unit tests for the device-local settings model + persistence (Phase 6).
//
// These need no platform channels: [SettingsStore] takes an injected temp-file
// resolver, so the round trip is exercised against a real file with no
// `path_provider`.

import 'dart:io';

import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/wake_word_mode.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/settings/settings_store.dart';

void main() {
  late Directory tempDir;
  late SettingsStore store;

  setUp(() async {
    tempDir = await Directory.systemTemp.createTemp('ambient_settings_test');
    store = SettingsStore(
      fileResolver: () async => File('${tempDir.path}/settings.json'),
    );
  });

  tearDown(() async {
    if (await tempDir.exists()) await tempDir.delete(recursive: true);
  });

  test('load returns defaults when no file exists', () async {
    final loaded = await store.load();
    expect(loaded, const AppSettings());
    expect(loaded.wakeWord, 'hey_jarvis');
    expect(loaded.photoSource, PhotoSourceKind.local);
  });

  test('save then load round-trips every field', () async {
    const settings = AppSettings(
      orchestratorKey: 'test-mac',
      wakeWord: 'hey_jarvis',
      threshold: 0.4,
      activeThreshold: 0.8,
      captureGainDb: 12.0,
      platformNs: false,
      platformAgc: false,
      platformAec: true,
      listeningRingEnabled: false,
      ringReactivity: 1.8,
      ringAttack: 0.4,
      ringRelease: 0.2,
      ringDecay: 0.95,
      dimDelaySecs: 45,
      slideIntervalSecs: 120,
      fitPhotoWhole: true,
      photoSource: PhotoSourceKind.drive,
      ambientRefreshToken: 'refresh-abc',
      ambientDeviceId: 'dev-77',
      ambientLinked: true,
      driveRefreshToken: 'drive-refresh',
      driveFolderIds: ['fld-1', 'fld-2'],
      driveLinked: true,
    );
    await store.save(settings);
    final loaded = await store.load();
    expect(loaded, settings);
  });

  test('fromJson tolerates missing and invalid fields', () {
    final loaded = AppSettings.fromJson({
      'wakeWord': '',
      'threshold': 'not-a-number',
      'photoSource': 'bogus',
    });
    // Falls back to defaults rather than throwing.
    expect(loaded.wakeWord, 'hey_jarvis');
    expect(loaded.threshold, 0.5);
    expect(loaded.photoSource, PhotoSourceKind.local);
  });

  test('load recovers from a corrupt file, failing closed', () async {
    final file = File('${tempDir.path}/settings.json');
    await file.writeAsString('{ this is not valid json');
    final loaded = await store.load();
    // Defaults, but touch only: the file may have been a Bedroom's.
    expect(loaded, SettingsStore.unreadable);
    expect(loaded.wakeWordMode, WakeWordMode.off);
    // The bad file is kept aside for recovery, not overwritten by the next save.
    expect(
      await File('${file.path}.corrupt').readAsString(),
      contains('not valid'),
    );
    expect(await file.exists(), isFalse);
  });

  test('orchestratorKey round-trips and legacy JSON defaults to Auto', () {
    // A persisted selection survives a JSON round trip.
    final withKey = AppSettings.fromJson(
      const AppSettings(orchestratorKey: 'mac-mini').toJson(),
    );
    expect(withKey.orchestratorKey, 'mac-mini');

    // A pre-feature settings file (no orchestratorKey) defaults to '' = Auto.
    final legacy = AppSettings.fromJson({'wakeWord': 'hey_jarvis'});
    expect(legacy.orchestratorKey, '');
  });

  test('dimDelaySecs defaults to 300 (5 min) and clamps out-of-range values', () {
    expect(const AppSettings().dimDelaySecs, 300);
    // Below the floor / above the ceiling clamp; a non-numeric value falls back.
    expect(AppSettings.fromJson({'dimDelaySecs': 1}).dimDelaySecs, 30);
    expect(AppSettings.fromJson({'dimDelaySecs': 99999}).dimDelaySecs, 3600);
    expect(AppSettings.fromJson({'dimDelaySecs': 'nope'}).dimDelaySecs, 300);
    // A legacy file with no dim delay keeps the default.
    expect(AppSettings.fromJson({'wakeWord': 'hey_jarvis'}).dimDelaySecs, 300);
  });

  test('slideIntervalSecs defaults to 10s and clamps out-of-range values', () {
    expect(const AppSettings().slideIntervalSecs, 10);
    expect(
      AppSettings.fromJson({'slideIntervalSecs': 1}).slideIntervalSecs,
      kSlideIntervalMinSecs,
    );
    expect(
      AppSettings.fromJson({'slideIntervalSecs': 99999}).slideIntervalSecs,
      kSlideIntervalMaxSecs,
    );
    expect(
      AppSettings.fromJson({'slideIntervalSecs': 'x'}).slideIntervalSecs,
      10,
    );
    // A legacy settings file (pre-feature) keeps the old fixed 10 s cadence.
    expect(
      AppSettings.fromJson({'wakeWord': 'hey_jarvis'}).slideIntervalSecs,
      10,
    );
    expect(
      const AppSettings(slideIntervalSecs: 30),
      isNot(const AppSettings(slideIntervalSecs: 60)),
    );
  });

  test('fitPhotoWhole defaults to filling the screen (legacy behaviour)', () {
    // Default off: photos crop-to-fill, as before the feature existed.
    expect(const AppSettings().fitPhotoWhole, false);
    // A legacy settings file (pre-feature) keeps the old fill behaviour.
    expect(
      AppSettings.fromJson({'wakeWord': 'hey_jarvis'}).fitPhotoWhole,
      false,
    );
    // A bad value falls back to the default rather than crashing.
    expect(AppSettings.fromJson({'fitPhotoWhole': 'yes'}).fitPhotoWhole, false);
    // A non-default value survives a JSON round trip.
    expect(
      AppSettings.fromJson(
        const AppSettings(fitPhotoWhole: true).toJson(),
      ).fitPhotoWhole,
      true,
    );
    expect(
      const AppSettings(fitPhotoWhole: true),
      isNot(const AppSettings(fitPhotoWhole: false)),
    );
  });

  test('listening-ring settings default and clamp/round-trip', () {
    const defaults = AppSettings();
    expect(defaults.listeningRingEnabled, true);
    expect(defaults.ringReactivity, 1.0);
    expect(defaults.ringAttack, 0.65);
    expect(defaults.ringRelease, 0.08);
    expect(defaults.ringDecay, 0.99);

    // A legacy file with none of the ring keys keeps the defaults.
    final legacy = AppSettings.fromJson({'wakeWord': 'hey_jarvis'});
    expect(legacy.listeningRingEnabled, true);
    expect(legacy.ringReactivity, 1.0);

    // Out-of-range / non-numeric values clamp or fall back to defaults.
    expect(AppSettings.fromJson({'ringReactivity': 99}).ringReactivity, 4.0);
    expect(AppSettings.fromJson({'ringReactivity': 'x'}).ringReactivity, 1.0);
    expect(AppSettings.fromJson({'ringAttack': 5}).ringAttack, 1.0);
    expect(AppSettings.fromJson({'ringDecay': 2}).ringDecay, 0.9999);
    expect(
      AppSettings.fromJson({'listeningRingEnabled': 'no'}).listeningRingEnabled,
      true,
    );

    // A non-default value survives a JSON round trip.
    final rt = AppSettings.fromJson(
      const AppSettings(
        listeningRingEnabled: false,
        ringReactivity: 1.5,
      ).toJson(),
    );
    expect(rt.listeningRingEnabled, false);
    expect(rt.ringReactivity, 1.5);
  });

  test('advancedMode defaults on, round-trips, and tolerates bad values', () {
    // Default on (SettingsReorgPlan decision #8), including legacy files without it.
    expect(const AppSettings().advancedMode, true);
    expect(AppSettings.fromJson({'wakeWord': 'hey_jarvis'}).advancedMode, true);
    expect(AppSettings.fromJson({'advancedMode': 'no'}).advancedMode, true);

    final rt = AppSettings.fromJson(
      const AppSettings(advancedMode: false).toJson(),
    );
    expect(rt.advancedMode, false);
    expect(rt, const AppSettings(advancedMode: false));
    expect(rt == const AppSettings(), isFalse);
  });

  test('copyWith changes only the given fields', () {
    const base = AppSettings();
    final next = base.copyWith(wakeWord: 'ok_nabu', threshold: 0.6);
    expect(next.wakeWord, 'ok_nabu');
    expect(next.threshold, 0.6);
    expect(next.activeThreshold, base.activeThreshold);
    expect(next.photoSource, base.photoSource);
  });
}
