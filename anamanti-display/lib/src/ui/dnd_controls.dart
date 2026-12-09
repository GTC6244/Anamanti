// Do Not Disturb controls on the display (issue #213): the quick moon button beside
// the settings gear (revealed by a touch, like the gear and the mic button) and the
// Settings → Display → Do not disturb tab. Both drive [AssistantController]'s manual
// setting and meeting toggle; the state itself is resolved in one place
// (`AssistantState.dnd`, `lib/src/engine/dnd.dart`).

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';

import 'package:anamanti_display/src/engine/alarm_data.dart';
import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/dnd.dart';
import 'package:anamanti_display/src/ui/settings/settings_controller.dart';
import 'package:anamanti_display/src/ui/settings/settings_widgets.dart';

/// A one-line description of a display's do-not-disturb: "Do not disturb is off", or
/// "In a meeting until 3:30 PM".
String describeDnd(DndStatus dnd) {
  if (!dnd.active) return 'Do not disturb is off';
  final until = dnd.until;
  final reason = switch (dnd.reason) {
    DndReason.manual || null => 'Do not disturb is on',
    DndReason.quietTime => 'Quiet time for the whole house',
    DndReason.meeting => 'In a meeting',
    DndReason.sleepHours => 'Sleep hours',
  };
  if (until == null) return reason;
  return '$reason until ${formatClock(until.hour, until.minute)}';
}

/// What the quick button's menu can do.
enum _Choice { hour, twoHours, untilOff, off, meeting, endMeeting }

/// The moon button: a menu to turn do-not-disturb on (for an hour, two hours, or until
/// turned off) or off, and to start or end a meeting.
class DndQuickButton extends StatelessWidget {
  const DndQuickButton({
    super.key,
    required this.assistant,
    required this.enabled,
  });

  final AssistantController assistant;

  /// Whether it is revealed (it fades with the gear).
  final bool enabled;

  @override
  Widget build(BuildContext context) {
    final state = assistant.state;
    final dnd = state.dnd;
    return PopupMenuButton<_Choice>(
      key: const Key('dnd-quick-button'),
      enabled: enabled,
      tooltip: 'Do not disturb',
      icon: Icon(
        dnd.active ? Icons.nightlight_round : Icons.nightlight_outlined,
        color: Colors.white.withValues(alpha: 0.9),
      ),
      onSelected: (choice) => _apply(choice, DateTime.now()),
      itemBuilder: (context) => [
        PopupMenuItem<_Choice>(
          enabled: false,
          child: Text(
            describeDnd(dnd),
            key: const Key('dnd-quick-status'),
            style: const TextStyle(fontWeight: FontWeight.w600),
          ),
        ),
        // The household quiet time is ended on the Core, not here.
        if (dnd.active && dnd.reason != DndReason.quietTime)
          const PopupMenuItem(
            key: Key('dnd-quick-off'),
            value: _Choice.off,
            child: Text('Turn off do not disturb'),
          ),
        if (!dnd.active || dnd.reason != DndReason.manual) ...const [
          PopupMenuItem(
            key: Key('dnd-quick-hour'),
            value: _Choice.hour,
            child: Text('Do not disturb for 1 hour'),
          ),
          PopupMenuItem(
            key: Key('dnd-quick-two-hours'),
            value: _Choice.twoHours,
            child: Text('Do not disturb for 2 hours'),
          ),
          PopupMenuItem(
            key: Key('dnd-quick-until-off'),
            value: _Choice.untilOff,
            child: Text('Do not disturb until I turn it off'),
          ),
        ],
        if (state.meetingManual == null)
          const PopupMenuItem(
            key: Key('dnd-quick-meeting'),
            value: _Choice.meeting,
            child: Text("I'm in a meeting (1 hour)"),
          )
        else
          const PopupMenuItem(
            key: Key('dnd-quick-end-meeting'),
            value: _Choice.endMeeting,
            child: Text('The meeting is over'),
          ),
      ],
    );
  }

  void _apply(_Choice choice, DateTime now) {
    switch (choice) {
      case _Choice.hour:
        assistant.setDoNotDisturb(
          on: true,
          until: now.add(const Duration(hours: 1)),
        );
      case _Choice.twoHours:
        assistant.setDoNotDisturb(
          on: true,
          until: now.add(const Duration(hours: 2)),
        );
      case _Choice.untilOff:
        assistant.setDoNotDisturb(on: true);
      case _Choice.off:
        // Ends a meeting toggle too, so "off" means off (quiet time is the Core's).
        assistant.setMeeting(on: false);
        assistant.setDoNotDisturb(on: false);
      case _Choice.meeting:
        assistant.setMeeting(
          on: true,
          until: now.add(const Duration(hours: 1)),
        );
      case _Choice.endMeeting:
        assistant.setMeeting(on: false);
    }
  }
}

/// Settings → Display → Do not disturb: the live state with on/off buttons, the meeting
/// toggle, and whether calendar events count as meetings on this display.
class DisplayDndTab extends StatelessWidget {
  const DisplayDndTab({super.key, required this.controller, this.assistant});

  final SettingsController controller;

  /// The live engine controller (the state lives there). Null in tests without one.
  final ValueListenable<AssistantController?>? assistant;

  @override
  Widget build(BuildContext context) {
    final c = controller;
    final s = c.settings;
    return SettingsTabBody(
      left: [
        const SettingsHeader(
          'Do not disturb',
          caption:
              'Notifications wait until it ends; urgent alerts still show. '
              'Timers and alarms still ring, without the spoken announcement.',
        ),
        _LiveDnd(assistant: assistant),
      ],
      right: [
        const SettingsHeader(
          'Turns on by itself',
          caption:
              'During sleep hours (Display → Night), a meeting, and a quiet time '
              'set for the whole house. Turning it off here lasts until the next '
              'change, e.g. the end of sleep hours.',
        ),
        SettingsSwitch(
          key: const Key('settings-dnd-calendar'),
          icon: Icons.event_busy,
          title: 'Calendar events are meetings',
          info:
              'While an event on the household calendar is happening, this display '
              'is in a meeting: do not disturb turns on, and a wake word set to '
              '“Off during meetings” stops listening. On by default in the office.',
          value: s.calendarMeetings,
          onChanged: (v) => c.updateLocal(s.copyWith(calendarMeetings: v)),
        ),
      ],
    );
  }
}

/// The live state and its buttons (needs the running engine controller).
class _LiveDnd extends StatelessWidget {
  const _LiveDnd({required this.assistant});

  final ValueListenable<AssistantController?>? assistant;

  @override
  Widget build(BuildContext context) {
    final source = assistant;
    if (source == null) {
      return const Padding(
        padding: EdgeInsets.all(12),
        child: Text('Not available while the assistant is starting.'),
      );
    }
    return ValueListenableBuilder<AssistantController?>(
      valueListenable: source,
      builder: (context, a, _) {
        if (a == null) {
          return const Padding(
            padding: EdgeInsets.all(12),
            child: Text('Not available while the assistant is starting.'),
          );
        }
        return ListenableBuilder(
          listenable: a,
          builder: (context, _) {
            final state = a.state;
            final dnd = state.dnd;
            final now = DateTime.now();
            return Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                ListTile(
                  leading: Icon(
                    dnd.active
                        ? Icons.nightlight_round
                        : Icons.nightlight_outlined,
                  ),
                  title: Text(
                    describeDnd(dnd),
                    key: const Key('settings-dnd-status'),
                  ),
                  subtitle: dnd.reason == DndReason.quietTime
                      ? const Text(
                          'Set for every display on the Core (admin page, or say '
                          '“end quiet time”).',
                        )
                      : null,
                ),
                Padding(
                  padding: const EdgeInsets.fromLTRB(12, 0, 12, 8),
                  child: Wrap(
                    spacing: 8,
                    runSpacing: 8,
                    children: [
                      if (dnd.active && dnd.reason != DndReason.quietTime)
                        FilledButton.tonal(
                          key: const Key('settings-dnd-off'),
                          onPressed: () {
                            a.setMeeting(on: false);
                            a.setDoNotDisturb(on: false);
                          },
                          child: const Text('Turn off'),
                        ),
                      OutlinedButton(
                        key: const Key('settings-dnd-hour'),
                        onPressed: () => a.setDoNotDisturb(
                          on: true,
                          until: now.add(const Duration(hours: 1)),
                        ),
                        child: const Text('1 hour'),
                      ),
                      OutlinedButton(
                        key: const Key('settings-dnd-two-hours'),
                        onPressed: () => a.setDoNotDisturb(
                          on: true,
                          until: now.add(const Duration(hours: 2)),
                        ),
                        child: const Text('2 hours'),
                      ),
                      OutlinedButton(
                        key: const Key('settings-dnd-until-off'),
                        onPressed: () => a.setDoNotDisturb(on: true),
                        child: const Text('Until I turn it off'),
                      ),
                    ],
                  ),
                ),
                SettingsSwitch(
                  key: const Key('settings-dnd-meeting'),
                  icon: Icons.groups_outlined,
                  title: "I'm in a meeting",
                  info:
                      'Do not disturb is on, and a wake word set to “Off during '
                      'meetings” stops listening. Ends by itself after an hour.',
                  value: state.meetingManual != null,
                  onChanged: (v) => a.setMeeting(
                    on: v,
                    until: v ? now.add(const Duration(hours: 1)) : null,
                  ),
                ),
              ],
            );
          },
        );
      },
    );
  }
}
