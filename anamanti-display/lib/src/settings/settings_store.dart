// Persistence for the device-local [AppSettings] (Plan.MD §3, Phase 6).
//
// Settings are stored as a small JSON file in the app-support directory (the same
// place the wake-word models live). A JSON file — rather than a plugin like
// shared_preferences — keeps persistence dependency-free and trivially testable:
// tests inject a temp-file resolver and never touch platform channels.

import 'dart:convert';
import 'dart:io';

import 'package:path_provider/path_provider.dart';

import 'package:anamanti_display/src/engine/wake_word_mode.dart';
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

  /// What [load] returns when a settings file exists but can't be read (corrupt,
  /// truncated, empty, not an object): the defaults with the wake word **off** (touch
  /// only). The room isn't known, and the settings may have been a Bedroom's, whose
  /// mic must never pick up without a touch, so a bad file fails closed. The wake word
  /// is turned back on under Listening → Wake word.
  static const AppSettings unreadable = AppSettings(
    wakeWordMode: WakeWordMode.off,
  );

  /// The highest `settingsVersion` seen by [load]: [save] never writes a lower one, so
  /// an older build running over a newer file (a downgrade) keeps its marker and a later
  /// upgrade doesn't re-run steps that already ran.
  int _version = kSettingsVersion;

  /// Names each [save]'s temporary file, so overlapping saves never share one.
  static int _saveSeq = 0;

  /// Load persisted settings: the defaults when none are stored yet (first boot), or
  /// [unreadable] (wake word off) when the file is there but unreadable/corrupt — the
  /// bad file is kept beside it as `settings.json.corrupt`. A bad file never blocks
  /// startup. A file from an older version is upgraded ([migrateSettingsJson]) and
  /// saved back at once, so each upgrade step runs once; if that save fails the same
  /// step simply runs again next time.
  Future<AppSettings> load() async {
    File? file;
    try {
      file = await _fileResolver();
      if (!await file.exists()) return const AppSettings();
      final raw = await file.readAsString();
      final decoded = raw.trim().isEmpty ? null : jsonDecode(raw);
      if (decoded is! Map<String, dynamic>) {
        throw const FormatException('settings.json is not a settings object');
      }
      final saved = decoded['settingsVersion'];
      if (saved is int && saved > _version) _version = saved;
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
      if (file != null) await _setAside(file);
      return unreadable;
    }
  }

  /// Move an unreadable settings file to `settings.json.corrupt` (replacing an older
  /// one), so the next save doesn't destroy what might be recovered from it.
  Future<void> _setAside(File file) async {
    try {
      if (await file.exists()) await file.rename('${file.path}.corrupt');
    } catch (_) {
      // Best effort: the defaults are used either way.
    }
  }

  /// Persist [settings], creating the file (and parent directory) if needed. Stamps
  /// the file with [kSettingsVersion] (or the newer version [load] saw). Atomic: the
  /// JSON is written and flushed to a temporary file that then replaces the old one,
  /// so a power cut mid-save leaves the previous settings, never a truncated file.
  Future<void> save(AppSettings settings) async {
    final file = await _fileResolver();
    await file.parent.create(recursive: true);
    final tmp = File('${file.path}.$pid.${_saveSeq++}.tmp');
    try {
      await tmp.writeAsString(
        jsonEncode(<String, dynamic>{
          ...settings.toJson(),
          'settingsVersion': _version,
        }),
        flush: true,
      );
      await tmp.rename(file.path);
    } catch (_) {
      try {
        if (await tmp.exists()) await tmp.delete();
      } catch (_) {}
      rethrow;
    }
  }
}
