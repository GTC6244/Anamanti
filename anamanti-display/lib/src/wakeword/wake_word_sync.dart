// Keeps this display on the household's wake word. The Core announces the chosen
// wake word on the persistent `wakeword` channel (on connect and whenever it
// changes); a display that follows the household downloads it if needed and
// switches to it. Training progress on the same channel is exposed for the wizard.

import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';

import 'package:anamanti_display/src/rust/api/engine.dart'
    show WakeWordChannelConfig, WakeWordPush, startWakewordChannel;
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/wakeword/wake_word_client.dart';

typedef WakeWordPushStream =
    Stream<WakeWordPush> Function(WakeWordChannelConfig);

class WakeWordSync {
  WakeWordSync({
    required this.config,
    required this.client,
    required this.settings,
    required this.apply,
    ValueNotifier<Map<String, dynamic>?>? progress,
    WakeWordPushStream? startChannel,
  }) : progress = progress ?? ValueNotifier(null),
       _ownsProgress = progress == null,
       _startChannel = startChannel ?? _defaultChannel;

  static Stream<WakeWordPush> _defaultChannel(WakeWordChannelConfig c) =>
      startWakewordChannel(config: c);

  final WakeWordChannelConfig config;
  final WakeWordClient client;

  /// The display's current settings.
  final AppSettings Function() settings;

  /// Persist and apply new settings (restarts the engine when the word changes).
  final Future<void> Function(AppSettings next) apply;

  final WakeWordPushStream _startChannel;
  StreamSubscription<WakeWordPush>? _sub;

  /// The latest training progress push (`project_id`, `state`, `stage`,
  /// `progress`, `message`), for the wizard's training step. Pass a long-lived
  /// notifier so screens keep it across a re-created sync (engine restarts).
  final ValueNotifier<Map<String, dynamic>?> progress;
  final bool _ownsProgress;

  /// The household's wake word as last announced: `id` (null = built-in),
  /// `phrase`, `version`, … Null until the Core has said.
  final ValueNotifier<Map<String, dynamic>?> household = ValueNotifier(null);

  Future<void> _following = Future<void>.value();

  void start() {
    if (_sub != null) return;
    _sub = _startChannel(config).listen(
      _onPush,
      onError: (Object e, StackTrace _) =>
          debugPrint('wake-word channel error: $e'),
      cancelOnError: false,
    );
  }

  void _onPush(WakeWordPush push) {
    final Map<String, dynamic> data;
    try {
      data = jsonDecode(push.json) as Map<String, dynamic>;
    } catch (_) {
      return;
    }
    if (push.kind == 'progress') {
      progress.value = data;
    } else if (push.kind == 'active') {
      household.value = data;
      // One switch at a time, in order.
      _following = _following.then((_) => follow(data)).catchError((Object e) {
        debugPrint('wake-word sync: $e');
      });
    }
  }

  /// Bring this display onto the announced wake word, if it follows the household.
  @visibleForTesting
  Future<void> follow(Map<String, dynamic> active) async {
    final s = settings();
    if (!s.followHouseholdWakeWord) return;
    final id = active['id'] as String?;
    if (id == null) {
      if (s.wakeWord.startsWith('custom_')) {
        await apply(applyWakeWord(s, null));
      }
      return;
    }
    final version = (active['version'] as num?)?.toInt() ?? 0;
    final installed = await client.installed();
    CustomWakeWord? word;
    for (final w in installed) {
      if (w.id == id && w.version == version) word = w;
    }
    word ??= await client.download(id, version);
    if (s.wakeWord == word.modelName) return;
    await apply(applyWakeWord(settings(), word));
  }

  void dispose() {
    _sub?.cancel();
    if (_ownsProgress) progress.dispose();
    household.dispose();
  }
}
