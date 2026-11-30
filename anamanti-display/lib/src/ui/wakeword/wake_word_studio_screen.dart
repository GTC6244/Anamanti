// Custom wake words (Settings → Wake word → Custom wake words): the household's
// trained wake words, the way into the "Create your own wake word" wizard, and
// whether this display follows the household's choice.

import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/ui/wakeword/wake_word_wizard.dart';
import 'package:anamanti_display/src/wakeword/wake_word_client.dart';

class WakeWordStudioScreen extends StatefulWidget {
  const WakeWordStudioScreen({
    super.key,
    required this.client,
    required this.assistant,
    required this.settings,
    required this.apply,
    this.progress,
  });

  final WakeWordClient client;
  final ValueListenable<AssistantController?> assistant;

  /// This display's current settings.
  final AppSettings Function() settings;

  /// Persist and apply new settings (switching the wake word restarts the engine).
  final Future<void> Function(AppSettings next) apply;

  final ValueListenable<Map<String, dynamic>?>? progress;

  @override
  State<WakeWordStudioScreen> createState() => _WakeWordStudioScreenState();
}

class _WakeWordStudioScreenState extends State<WakeWordStudioScreen> {
  List<Map<String, dynamic>>? _projects;
  List<CustomWakeWord> _installed = const [];
  String? _error;
  bool _busy = false;

  @override
  void initState() {
    super.initState();
    unawaited(_load());
    widget.progress?.addListener(_onProgress);
  }

  @override
  void dispose() {
    widget.progress?.removeListener(_onProgress);
    super.dispose();
  }

  void _onProgress() {
    final p = widget.progress?.value;
    if (p == null || _projects == null) return;
    setState(() {
      _projects = [
        for (final x in _projects!)
          x['id'] == p['project_id'] ? {...x, ...p} : x,
      ];
    });
  }

  Future<void> _load() async {
    try {
      final projects = await widget.client.projects();
      final installed = await widget.client.installed();
      if (!mounted) return;
      setState(() {
        _projects = projects;
        _installed = installed;
        _error = null;
      });
    } catch (e) {
      if (mounted) setState(() => _error = '$e');
    }
  }

  Future<void> _openWizard([Map<String, dynamic>? project]) async {
    final before = widget.settings();
    await Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => WakeWordWizard(
          client: widget.client,
          assistant: widget.assistant,
          progress: widget.progress,
          project: project,
          onTry: (w) => widget.apply(applyWakeWord(widget.settings(), w)),
          onUse: (w) => widget.apply(
            applyWakeWord(
              widget.settings(),
              w,
            ).copyWith(followHouseholdWakeWord: true),
          ),
          onRevert: () => widget.apply(
            widget.settings().copyWith(
              wakeWord: before.wakeWord,
              threshold: before.threshold,
              activeThreshold: before.activeThreshold,
            ),
          ),
        ),
      ),
    );
    await _load();
  }

  Future<void> _useEverywhere(Map<String, dynamic> p) async {
    setState(() => _busy = true);
    try {
      final version = (p['model_version'] as num).toInt();
      final word = await widget.client.download(p['id'] as String, version);
      await widget.client.activate(p['id'] as String);
      await widget.apply(
        applyWakeWord(
          widget.settings(),
          word,
        ).copyWith(followHouseholdWakeWord: true),
      );
    } catch (e) {
      _error = '$e';
    }
    if (mounted) setState(() => _busy = false);
    await _load();
  }

  Future<void> _useBuiltIn() async {
    setState(() => _busy = true);
    try {
      await widget.client.activate(null);
      await widget.apply(applyWakeWord(widget.settings(), null));
    } catch (e) {
      _error = '$e';
    }
    if (mounted) setState(() => _busy = false);
  }

  Future<void> _delete(Map<String, dynamic> p) async {
    final ok = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text('Delete “${p['phrase']}”?'),
        content: const Text(
          'Its recordings and training are removed from the Mac.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context, false),
            child: const Text('Cancel'),
          ),
          FilledButton(
            key: const Key('ww-delete-confirm'),
            onPressed: () => Navigator.pop(context, true),
            child: const Text('Delete'),
          ),
        ],
      ),
    );
    if (ok != true) return;
    try {
      await widget.client.delete(p['id'] as String);
      if (widget.settings().wakeWord.startsWith('custom_') &&
          _installed.any(
            (w) => w.id == p['id'] && w.modelName == widget.settings().wakeWord,
          )) {
        await widget.apply(applyWakeWord(widget.settings(), null));
      }
    } catch (e) {
      _error = '$e';
    }
    await _load();
  }

  String _stateLabel(Map<String, dynamic> p) {
    final state = p['state'] as String? ?? '';
    final takes = ((p['counts']?['takes'] as Map?) ?? {}).values.fold<int>(
      0,
      (a, b) => a + (b as num).toInt(),
    );
    return switch (state) {
      'ready' => 'Ready',
      'failed' => 'Training didn’t finish',
      'collecting' || 'cancelled' => '$takes takes recorded',
      _ =>
        '${p['stage'] ?? 'Training'} (${(((p['progress'] as num?) ?? 0) * 100).round()}%)',
    };
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final s = widget.settings();
    final current = wakeWordLabel(s.wakeWord, _installed);
    return Scaffold(
      appBar: AppBar(title: const Text('Custom wake words')),
      body: ListView(
        padding: const EdgeInsets.all(16),
        children: [
          Card(
            child: Padding(
              padding: const EdgeInsets.all(16),
              child: Row(
                children: [
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          'This display listens for',
                          style: theme.textTheme.labelLarge,
                        ),
                        Text(
                          '“$current”',
                          key: const Key('ww-current'),
                          style: theme.textTheme.headlineSmall,
                        ),
                      ],
                    ),
                  ),
                  FilledButton.icon(
                    key: const Key('ww-create-new'),
                    icon: const Icon(Icons.add),
                    label: const Text('Create your own wake word'),
                    onPressed: () => _openWizard(),
                  ),
                ],
              ),
            ),
          ),
          SwitchListTile(
            key: const Key('ww-follow'),
            title: const Text('Use the household’s wake word'),
            subtitle: const Text(
              'Switch automatically when a new wake word is chosen on any display.',
            ),
            value: s.followHouseholdWakeWord,
            onChanged: (v) async {
              await widget.apply(s.copyWith(followHouseholdWakeWord: v));
              if (mounted) setState(() {});
            },
          ),
          const Divider(),
          if (_error != null)
            Padding(
              padding: const EdgeInsets.all(8),
              child: Text(
                _error!,
                style: TextStyle(color: theme.colorScheme.error),
              ),
            ),
          if (_projects == null && _error == null)
            const Padding(
              padding: EdgeInsets.all(24),
              child: Center(child: CircularProgressIndicator()),
            ),
          for (final p in _projects ?? const <Map<String, dynamic>>[])
            ListTile(
              key: Key('ww-project-${p['id']}'),
              leading: const Icon(Icons.record_voice_over),
              title: Text(p['phrase'] as String? ?? ''),
              subtitle: Text(_stateLabel(p)),
              trailing: Wrap(
                spacing: 8,
                children: [
                  if ((p['model_version'] as num? ?? 0) > 0)
                    OutlinedButton(
                      onPressed: _busy ? null : () => _useEverywhere(p),
                      child: const Text('Use on all displays'),
                    ),
                  TextButton(
                    onPressed: () => _openWizard(p),
                    child: Text(
                      p['state'] == 'ready' ? 'Test or improve' : 'Continue',
                    ),
                  ),
                  IconButton(
                    tooltip: 'Delete',
                    icon: const Icon(Icons.delete_outline),
                    onPressed: () => _delete(p),
                  ),
                ],
              ),
            ),
          if (s.wakeWord.startsWith('custom_'))
            Padding(
              padding: const EdgeInsets.only(top: 8),
              child: Align(
                alignment: Alignment.centerLeft,
                child: TextButton(
                  key: const Key('ww-builtin'),
                  onPressed: _busy ? null : _useBuiltIn,
                  child: const Text('Go back to “Hey Jarvis” on all displays'),
                ),
              ),
            ),
        ],
      ),
    );
  }
}
