// Settings → Alarms (issue #212), also opened by tapping the alarm on the clock face.
//
// Lists every alarm in the house (this display's first), with a switch to turn each on
// or off, and an editor to add or change one: time, repeat days, sound, gentle wake,
// sunrise, morning briefing, snooze length and a name. Changes go to the Core (which
// owns the list) through an [AlarmEditor]; the list refreshes when the Core pushes it
// back, so what is shown is always what will ring.

import 'dart:convert';

import 'package:flutter/material.dart';

import 'package:anamanti_display/src/engine/alarm_data.dart';
import 'package:anamanti_display/src/rust/api/settings.dart' as native;

/// Saves and deletes alarms on the Core. Returns the Core's confirmation; throws with a
/// reason to show on failure (Core offline, bad time).
abstract class AlarmEditor {
  Future<String> save(AlarmModel alarm);
  Future<String> delete(int id);
}

/// The production [AlarmEditor]: a control round trip to the pinned Core.
class FrbAlarmEditor implements AlarmEditor {
  const FrbAlarmEditor({required this.orchestratorKey});

  final String orchestratorKey;

  @override
  Future<String> save(AlarmModel alarm) => native.saveAlarm(
    orchestratorKey: orchestratorKey,
    alarmJson: jsonEncode(alarm.toJson()),
    discoveryTimeoutSecs: BigInt.zero,
  );

  @override
  Future<String> delete(int id) => native.deleteAlarm(
    orchestratorKey: orchestratorKey,
    id: id,
    discoveryTimeoutSecs: BigInt.zero,
  );
}

class AlarmsScreen extends StatelessWidget {
  const AlarmsScreen({
    super.key,
    required this.listenable,
    required this.alarms,
    required this.editor,
  });

  /// Rebuilds the list when the alarms change.
  final Listenable listenable;

  /// The current alarms (from the engine).
  final List<AlarmModel> Function() alarms;
  final AlarmEditor editor;

  Future<void> _run(BuildContext context, Future<String> Function() op) async {
    final messenger = ScaffoldMessenger.of(context);
    try {
      final msg = await op();
      if (msg.isNotEmpty) messenger.showSnackBar(SnackBar(content: Text(msg)));
    } catch (e) {
      messenger.showSnackBar(
        SnackBar(content: Text('Couldn’t save: ${_reason(e)}')),
      );
    }
  }

  static String _reason(Object e) {
    final s = e.toString();
    return s.startsWith('AnyhowException(') && s.endsWith(')')
        ? s.substring(16, s.length - 1)
        : s;
  }

  Future<void> _edit(BuildContext context, AlarmModel alarm) async {
    final result = await Navigator.of(context).push<_EditResult>(
      MaterialPageRoute(builder: (_) => AlarmEditPage(alarm: alarm)),
    );
    if (result == null || !context.mounted) return;
    if (result.delete) {
      await _run(context, () => editor.delete(alarm.id));
    } else {
      await _run(context, () => editor.save(result.alarm));
    }
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('Alarms')),
      floatingActionButton: FloatingActionButton.extended(
        key: const Key('alarms-add'),
        onPressed: () =>
            _edit(context, const AlarmModel(hour: 7, minute: 0, own: true)),
        icon: const Icon(Icons.add_alarm),
        label: const Text('Add alarm'),
      ),
      body: ListenableBuilder(
        listenable: listenable,
        builder: (context, _) {
          final list = [...alarms()]
            ..sort((a, b) {
              if (a.own != b.own) return a.own ? -1 : 1;
              return (a.hour * 60 + a.minute).compareTo(b.hour * 60 + b.minute);
            });
          if (list.isEmpty) {
            return const Center(
              child: Padding(
                padding: EdgeInsets.all(32),
                child: Text(
                  'No alarms yet.\nTap “Add alarm”, or say “Wake me up at 7”.',
                  key: Key('alarms-empty'),
                  textAlign: TextAlign.center,
                  style: TextStyle(fontSize: 24),
                ),
              ),
            );
          }
          return ListView.separated(
            padding: const EdgeInsets.fromLTRB(16, 8, 16, 96),
            itemCount: list.length,
            separatorBuilder: (_, _) => const Divider(height: 1),
            itemBuilder: (context, i) {
              final a = list[i];
              final where = a.own
                  ? 'This display'
                  : (a.display.isEmpty ? 'Another display' : a.display);
              final status = switch (a.status) {
                AlarmStatus.ringing => 'Ringing now',
                AlarmStatus.snoozed => 'Snoozed',
                _ => null,
              };
              return ListTile(
                key: Key('alarm-tile-${a.id}'),
                contentPadding: const EdgeInsets.symmetric(vertical: 6),
                onTap: () => _edit(context, a),
                title: Text(
                  a.timeText,
                  style: TextStyle(
                    fontSize: 40,
                    fontWeight: FontWeight.w300,
                    color: a.enabled ? null : Theme.of(context).disabledColor,
                  ),
                ),
                subtitle: Text(
                  [
                    a.repeatText,
                    if (a.label.isNotEmpty) a.label,
                    where,
                    ?status,
                  ].join(' · '),
                  style: const TextStyle(fontSize: 18),
                ),
                trailing: Transform.scale(
                  scale: 1.3,
                  child: Switch(
                    key: Key('alarm-switch-${a.id}'),
                    value: a.enabled,
                    onChanged: (on) => _run(
                      context,
                      () => editor.save(a.copyWith(enabled: on)),
                    ),
                  ),
                ),
              );
            },
          );
        },
      ),
    );
  }
}

/// What the edit page returns: the alarm to save, or a delete.
class _EditResult {
  const _EditResult(this.alarm, {this.delete = false});
  final AlarmModel alarm;
  final bool delete;
}

/// Add or change one alarm. Pops with the edited alarm (Save) or a delete.
class AlarmEditPage extends StatefulWidget {
  const AlarmEditPage({super.key, required this.alarm});

  final AlarmModel alarm;

  @override
  State<AlarmEditPage> createState() => _AlarmEditPageState();
}

class _AlarmEditPageState extends State<AlarmEditPage> {
  late AlarmModel _a = widget.alarm;
  late final TextEditingController _label = TextEditingController(
    text: widget.alarm.label,
  );

  @override
  void dispose() {
    _label.dispose();
    super.dispose();
  }

  Future<void> _pickTime() async {
    final picked = await showTimePicker(
      context: context,
      initialTime: TimeOfDay(hour: _a.hour, minute: _a.minute),
    );
    if (picked != null) {
      setState(
        () => _a = _a.copyWith(hour: picked.hour, minute: picked.minute),
      );
    }
  }

  void _toggleDay(int i) =>
      setState(() => _a = _a.copyWith(days: _a.days ^ (1 << i)));

  @override
  Widget build(BuildContext context) {
    final isNew = widget.alarm.id == 0;
    return Scaffold(
      appBar: AppBar(
        title: Text(isNew ? 'New alarm' : 'Edit alarm'),
        actions: [
          if (!isNew)
            IconButton(
              key: const Key('alarm-delete'),
              tooltip: 'Delete',
              icon: const Icon(Icons.delete_outline),
              onPressed: () =>
                  Navigator.of(context).pop(_EditResult(_a, delete: true)),
            ),
          Padding(
            padding: const EdgeInsets.only(right: 12),
            child: FilledButton(
              key: const Key('alarm-save'),
              onPressed: () => Navigator.of(
                context,
              ).pop(_EditResult(_a.copyWith(label: _label.text.trim()))),
              child: const Text('Save'),
            ),
          ),
        ],
      ),
      body: ListView(
        padding: const EdgeInsets.all(24),
        children: [
          Center(
            child: TextButton(
              key: const Key('alarm-time'),
              onPressed: _pickTime,
              child: Text(
                _a.timeText,
                style: const TextStyle(
                  fontSize: 72,
                  fontWeight: FontWeight.w300,
                ),
              ),
            ),
          ),
          const SizedBox(height: 8),
          Wrap(
            alignment: WrapAlignment.center,
            spacing: 8,
            children: [
              for (var i = 0; i < 7; i++)
                FilterChip(
                  key: Key('alarm-day-$i'),
                  label: Text(AlarmDays.names[i]),
                  selected: _a.days & (1 << i) != 0,
                  onSelected: (_) => _toggleDay(i),
                ),
            ],
          ),
          Center(
            child: Padding(
              padding: const EdgeInsets.only(top: 6),
              child: Text(
                _a.repeatText,
                key: const Key('alarm-repeat-text'),
                style: const TextStyle(fontSize: 18),
              ),
            ),
          ),
          const SizedBox(height: 16),
          TextField(
            key: const Key('alarm-label'),
            controller: _label,
            decoration: const InputDecoration(
              labelText: 'Name (optional)',
              border: OutlineInputBorder(),
            ),
          ),
          const SizedBox(height: 16),
          Row(
            children: [
              const Expanded(
                child: Text('Sound', style: TextStyle(fontSize: 20)),
              ),
              DropdownButton<String>(
                key: const Key('alarm-sound'),
                value: kAlarmSounds.contains(_a.sound) ? _a.sound : 'bell',
                items: [
                  for (final s in kAlarmSounds)
                    DropdownMenuItem(value: s, child: Text(alarmSoundLabel(s))),
                ],
                onChanged: (s) => setState(() => _a = _a.copyWith(sound: s)),
              ),
            ],
          ),
          Row(
            children: [
              const Expanded(
                child: Text('Snooze for', style: TextStyle(fontSize: 20)),
              ),
              DropdownButton<int>(
                key: const Key('alarm-snooze-mins'),
                value: const [5, 9, 10, 15, 20, 30].contains(_a.snoozeMins)
                    ? _a.snoozeMins
                    : 10,
                items: [
                  for (final m in const [5, 9, 10, 15, 20, 30])
                    DropdownMenuItem(value: m, child: Text('$m minutes')),
                ],
                onChanged: (m) =>
                    setState(() => _a = _a.copyWith(snoozeMins: m)),
              ),
            ],
          ),
          SwitchListTile(
            key: const Key('alarm-gentle'),
            title: const Text('Gentle wake'),
            subtitle: const Text('Starts quiet and gets louder'),
            value: _a.gentle,
            onChanged: (v) => setState(() => _a = _a.copyWith(gentle: v)),
          ),
          SwitchListTile(
            key: const Key('alarm-sunrise'),
            title: const Text('Sunrise'),
            subtitle: const Text('Brighten the screen before the alarm'),
            value: _a.sunrise,
            onChanged: (v) => setState(() => _a = _a.copyWith(sunrise: v)),
          ),
          SwitchListTile(
            key: const Key('alarm-briefing'),
            title: const Text('Morning briefing'),
            subtitle: const Text(
              'After you stop it: the weather, today’s calendar, timers and alarms',
            ),
            value: _a.briefing,
            onChanged: (v) => setState(() => _a = _a.copyWith(briefing: v)),
          ),
          if (!isNew && !_a.own)
            Padding(
              padding: const EdgeInsets.only(top: 12),
              child: Text(
                'Rings on ${_a.display.isEmpty ? 'another display' : _a.display}.',
                style: const TextStyle(fontSize: 16),
              ),
            ),
          if (isNew)
            const Padding(
              padding: EdgeInsets.only(top: 12),
              child: Text(
                'Rings on this display.',
                style: TextStyle(fontSize: 16),
              ),
            ),
        ],
      ),
    );
  }
}
