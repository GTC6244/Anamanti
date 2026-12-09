// Persistence for the device-local [AppSettings] (Plan.MD §3, Phase 6).
//
// Settings are stored as a small JSON file in the app-support directory (the same
// place the wake-word models live). A JSON file — rather than a plugin like
// shared_preferences — keeps persistence dependency-free and trivially testable:
// tests inject a temp-file resolver and never touch platform channels.

import 'dart:convert';
import 'dart:io';

import 'package:path_provider/path_provider.dart';

import 'package:anamanti_display/src/settings/app_settings.dart';

/// Loads and saves [AppSettings] to a JSON file. The file location is injectable so
/// tests can point at a temp file with no `path_provider` platform channel.
class SettingsStore {
  SettingsStore({Future<File> Function()? fileResolver})
    : _fileResolver = fileResolver ?? _defaultFile;

  final Future<File> Function() _fileResolver;

  static Future<File> _defaultFile() async {
    final dir = await getApplicationSupportDirectory();
    return File('${dir.path}/settings.json');
  }

  /// Load persisted settings, or defaults if none are stored yet or the file is
  /// unreadable/corrupt (a bad file never blocks startup). A file from an older version
  /// is upgraded ([migrateSettingsJson]) and saved back at once, so each upgrade step
  /// runs once; if that save fails the same step simply runs again next time.
  Future<AppSettings> load() async {
    try {
      final file = await _fileResolver();
      if (!await file.exists()) return const AppSettings();
      final raw = await file.readAsString();
      if (raw.trim().isEmpty) return const AppSettings();
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, dynamic>) return const AppSettings();
      final migrated = migrateSettingsJson(decoded);
      final settings = AppSettings.fromJson(migrated.json);
      if (migrated.changed) {
        try {
          await save(settings);
        } catch (_) {
          // Still use the upgraded settings; the file is upgraded on a later load.
        }
      }
      return settings;
    } catch (_) {
      return const AppSettings();
    }
  }

  /// Persist [settings], creating the file (and parent directory) if needed. Stamps
  /// the file with [kSettingsVersion].
  Future<void> save(AppSettings settings) async {
    final file = await _fileResolver();
    await file.parent.create(recursive: true);
    await file.writeAsString(
      jsonEncode(<String, dynamic>{
        ...settings.toJson(),
        'settingsVersion': kSettingsVersion,
      }),
      flush: true,
    );
  }
}
