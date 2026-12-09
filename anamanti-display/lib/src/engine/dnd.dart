// Per-display Do Not Disturb (issue #213): the ONE place its inputs are combined.
//
// Inputs:
// * the manual setting — touch (the moon button, Settings) or voice ("do not disturb
//   for two hours"); it can end at a set time ([DndManual.until]);
// * sleep hours (issue #211, `AssistantState.sleepActive`);
// * a meeting — the manual "I'm in a meeting" toggle, or (when this display counts them,
//   on by default in the office) a calendar event happening now;
// * the household quiet time set on the Core (e.g. a baby's nap), pushed to every
//   display.
//
// The rule ([resolveDnd]):
// * household quiet time → in DND (a display's manual "off" does not end it: it is a
//   household rule, ended on the Core or when its time is up);
// * otherwise the manual setting wins over the schedule (sleep hours, meetings):
//   - manual ON lasts until its end time, or until turned off;
//   - manual OFF lasts until the schedule next changes (e.g. turning DND off during
//     sleep hours keeps it off until sleep hours end; the next night is in DND again);
// * otherwise the schedule: in DND during sleep hours or a meeting.
//
// The result goes to the engine (`setDoNotDisturb`), which reports it to the Core (the
// source of truth for routing: it holds banners while DND is on and sends one "While
// you were busy" summary when it ends) and skips a timer's spoken "Time's up". The wake
// word is NOT part of DND: it follows this display's own wake setting (issue #206),
// which reads [AssistantState.inMeeting] — the same meeting signal.

import 'package:flutter/foundation.dart';

/// Why a display is in do-not-disturb. [wireName] is what the Core sees.
enum DndReason {
  manual,
  quietTime,
  meeting,
  sleepHours;

  String get wireName => switch (this) {
    DndReason.manual => 'manual',
    DndReason.quietTime => 'quiet_time',
    DndReason.meeting => 'meeting',
    DndReason.sleepHours => 'sleep_hours',
  };

  /// How the status line and Settings describe it.
  String get label => switch (this) {
    DndReason.manual => 'Turned on',
    DndReason.quietTime => 'Quiet time',
    DndReason.meeting => 'In a meeting',
    DndReason.sleepHours => 'Sleep hours',
  };
}

/// The manual do-not-disturb setting: on or off, optionally until a time. [autoAtSet]
/// records whether the schedule (sleep hours / a meeting) had DND on when it was set,
/// so a manual OFF lapses at the next schedule change.
@immutable
class DndManual {
  const DndManual({required this.on, this.until, this.autoAtSet = false});

  final bool on;
  final DateTime? until;
  final bool autoAtSet;

  /// Whether its end time has passed at [now].
  bool expiredAt(DateTime now) => until != null && !now.isBefore(until!);

  Map<String, dynamic> toJson() => <String, dynamic>{
    'on': on,
    if (until != null) 'until_ms': until!.millisecondsSinceEpoch,
    'auto_at_set': autoAtSet,
  };

  static DndManual? fromJson(Object? json) {
    if (json is! Map) return null;
    final on = json['on'];
    if (on is! bool) return null;
    final until = json['until_ms'];
    return DndManual(
      on: on,
      until: until is num
          ? DateTime.fromMillisecondsSinceEpoch(until.toInt())
          : null,
      autoAtSet: json['auto_at_set'] == true,
    );
  }

  @override
  bool operator ==(Object other) =>
      other is DndManual &&
      other.on == on &&
      other.until == until &&
      other.autoAtSet == autoAtSet;

  @override
  int get hashCode => Object.hash(on, until, autoAtSet);
}

/// The manual "I'm in a meeting" toggle: on, until [until] (or until turned off).
@immutable
class MeetingToggle {
  const MeetingToggle({this.until});

  final DateTime? until;

  bool expiredAt(DateTime now) => until != null && !now.isBefore(until!);

  Map<String, dynamic> toJson() => <String, dynamic>{
    if (until != null) 'until_ms': until!.millisecondsSinceEpoch,
  };

  static MeetingToggle? fromJson(Object? json) {
    if (json is! Map) return null;
    final until = json['until_ms'];
    return MeetingToggle(
      until: until is num
          ? DateTime.fromMillisecondsSinceEpoch(until.toInt())
          : null,
    );
  }

  @override
  bool operator ==(Object other) =>
      other is MeetingToggle && other.until == until;

  @override
  int get hashCode => until.hashCode;
}

/// A display's resolved do-not-disturb.
@immutable
class DndStatus {
  const DndStatus({
    required this.active,
    this.reason,
    this.until,
    this.manualSpent = false,
  });

  static const off = DndStatus(active: false);

  final bool active;

  /// Why it is on (null when off).
  final DndReason? reason;

  /// When it ends, if known.
  final DateTime? until;

  /// The manual setting no longer applies (its time is up, or a manual OFF met a
  /// schedule change): the controller clears it.
  final bool manualSpent;

  @override
  bool operator ==(Object other) =>
      other is DndStatus &&
      other.active == active &&
      other.reason == reason &&
      other.until == until &&
      other.manualSpent == manualSpent;

  @override
  int get hashCode => Object.hash(active, reason, until, manualSpent);

  @override
  String toString() =>
      'DndStatus(active: $active, reason: $reason, until: $until, '
      'manualSpent: $manualSpent)';
}

/// Combine a display's do-not-disturb inputs (see the file header for the rule).
/// [meeting] is the resolved meeting signal (the toggle, or a counted calendar event)
/// and [meetingEnds] its end if known; [sleepEnds] is when sleep hours end. With [now],
/// a manual setting or quiet time whose end has passed no longer counts.
DndStatus resolveDnd({
  DndManual? manual,
  required bool sleepHours,
  DateTime? sleepEnds,
  required bool meeting,
  DateTime? meetingEnds,
  DateTime? quietUntil,
  DateTime? now,
}) {
  final quiet = quietUntil != null && (now == null || now.isBefore(quietUntil));
  final auto = sleepHours || meeting;
  var spent = false;
  DndManual? applies;
  if (manual != null) {
    if (now != null && manual.expiredAt(now)) {
      spent = true;
    } else if (!manual.on && manual.autoAtSet != auto) {
      // A manual OFF lasts until the schedule next changes.
      spent = true;
    } else {
      applies = manual;
    }
  }
  if (applies != null && applies.on) {
    return DndStatus(
      active: true,
      reason: DndReason.manual,
      until: applies.until,
      manualSpent: spent,
    );
  }
  if (quiet) {
    return DndStatus(
      active: true,
      reason: DndReason.quietTime,
      until: quietUntil,
      manualSpent: spent,
    );
  }
  if (applies != null) {
    // Manual OFF, still in force.
    return DndStatus(active: false, manualSpent: spent);
  }
  if (meeting) {
    return DndStatus(
      active: true,
      reason: DndReason.meeting,
      until: meetingEnds,
      manualSpent: spent,
    );
  }
  if (sleepHours) {
    return DndStatus(
      active: true,
      reason: DndReason.sleepHours,
      until: sleepEnds,
      manualSpent: spent,
    );
  }
  return DndStatus(active: false, manualSpent: spent);
}

/// A calendar event happening now (from the Core's agenda push), for the meeting
/// signal.
@immutable
class CalendarMeeting {
  const CalendarMeeting({required this.title, required this.end});

  final String title;
  final DateTime end;

  @override
  bool operator ==(Object other) =>
      other is CalendarMeeting && other.title == title && other.end == end;

  @override
  int get hashCode => Object.hash(title, end);
}
