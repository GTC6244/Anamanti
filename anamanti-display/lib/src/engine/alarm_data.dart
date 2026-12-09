// The alarm clock (issue #212) as the UI sees it.
//
// The Rust engine owns scheduling and ringing (`rust/src/engine/alarm.rs`): it keeps
// the household alarm list on disk, works out from the shared rule when each of this
// display's alarms rings, and sends the whole list to Flutter (the `alarms` engine
// event) whenever anything changes — with each alarm's `status` (off / scheduled /
// ringing / snoozed) and `next_ms` already computed. The UI only renders it and sends
// snooze / stop back, so it never re-derives "is it ringing?" itself.

import 'dart:convert';

import 'package:flutter/foundation.dart';

/// How long before an alarm with a sunrise the screen starts to fade up.
const Duration kAlarmSunriseLead = Duration(minutes: 10);

/// The alarm sounds a display offers (`music` = the household music, with the bell as
/// the fallback if it doesn't start).
const List<String> kAlarmSounds = ['bell', 'chime', 'beeps', 'music'];

/// The label shown for an alarm sound.
String alarmSoundLabel(String sound) => switch (sound) {
  'chime' => 'Chime',
  'beeps' => 'Beeps',
  'music' => 'Play my music',
  _ => 'Bell',
};

/// Repeat-day bits (bit 0 = Monday … bit 6 = Sunday), as in `anamanti-protocol`.
abstract final class AlarmDays {
  static const int weekdays = 0x1F;
  static const int weekends = 0x60;
  static const int daily = 0x7F;
  static const List<String> short = ['M', 'T', 'W', 'T', 'F', 'S', 'S'];
  static const List<String> names = [
    'Mon',
    'Tue',
    'Wed',
    'Thu',
    'Fri',
    'Sat',
    'Sun',
  ];

  /// "Once", "Every day", "Weekdays", "Weekends", or "Mon, Thu".
  static String describe(int mask) {
    switch (mask & daily) {
      case 0:
        return 'Once';
      case daily:
        return 'Every day';
      case weekdays:
        return 'Weekdays';
      case weekends:
        return 'Weekends';
    }
    return [
      for (var i = 0; i < 7; i++)
        if (mask & (1 << i) != 0) names[i],
    ].join(', ');
  }
}

/// Where an alarm stands, as the engine computed it.
enum AlarmStatus {
  off,
  scheduled,
  ringing,
  snoozed;

  static AlarmStatus parse(String? s) => switch (s) {
    'scheduled' => AlarmStatus.scheduled,
    'ringing' => AlarmStatus.ringing,
    'snoozed' => AlarmStatus.snoozed,
    _ => AlarmStatus.off,
  };
}

/// One alarm (the engine's `alarms` event entry, or one being edited).
@immutable
class AlarmModel {
  const AlarmModel({
    this.id = 0,
    this.label = '',
    required this.hour,
    required this.minute,
    this.days = 0,
    this.date = '',
    this.enabled = true,
    this.sound = 'bell',
    this.gentle = true,
    this.sunrise = false,
    this.briefing = false,
    this.snoozeMins = 10,
    this.deviceId = '',
    this.display = '',
    this.own = false,
    this.status = AlarmStatus.off,
    this.next,
  });

  /// Core-assigned id; 0 for a new alarm.
  final int id;
  final String label;
  final int hour;
  final int minute;

  /// Repeat days ([AlarmDays] bits); 0 = once.
  final int days;

  /// A one-off alarm's local date (`YYYY-MM-DD`), or empty.
  final String date;
  final bool enabled;
  final String sound;
  final bool gentle;
  final bool sunrise;
  final bool briefing;
  final int snoozeMins;

  /// The display that rings it, and its name.
  final String deviceId;
  final String display;

  /// Whether this display rings it.
  final bool own;
  final AlarmStatus status;

  /// When it next sounds (the alarm time, or the end of a snooze); null when off.
  final DateTime? next;

  bool get ringing => status == AlarmStatus.ringing;
  bool get snoozed => status == AlarmStatus.snoozed;
  bool get repeats => days & AlarmDays.daily != 0;

  /// "6:45 AM".
  String get timeText => formatClock(hour, minute);

  /// "Weekdays", "Once", …
  String get repeatText => AlarmDays.describe(days);

  static AlarmModel? fromJson(Object? v) {
    if (v is! Map) return null;
    int i(String k, [int d = 0]) => v[k] is num ? (v[k] as num).toInt() : d;
    String s(String k) => v[k] is String ? v[k] as String : '';
    bool b(String k, bool d) => v[k] is bool ? v[k] as bool : d;
    final nextMs = v['next_ms'] is num ? (v['next_ms'] as num).toInt() : null;
    return AlarmModel(
      id: i('id'),
      label: s('label'),
      hour: i('hour'),
      minute: i('minute'),
      days: i('days'),
      date: s('date'),
      enabled: b('enabled', true),
      sound: s('sound').isEmpty ? 'bell' : s('sound'),
      gentle: b('gentle', true),
      sunrise: b('sunrise', false),
      briefing: b('briefing', false),
      snoozeMins: i('snooze_mins', 10),
      deviceId: s('device_id'),
      display: s('display'),
      own: b('own', false),
      status: AlarmStatus.parse(
        v['status'] is String ? v['status'] as String : null,
      ),
      next: nextMs == null ? null : DateTime.fromMillisecondsSinceEpoch(nextMs),
    );
  }

  /// The engine's list JSON → alarms (malformed entries skipped; bad JSON = empty).
  static List<AlarmModel> parseList(String json) {
    if (json.trim().isEmpty) return const [];
    try {
      final v = jsonDecode(json);
      if (v is! List) return const [];
      return [for (final e in v) ?AlarmModel.fromJson(e)];
    } catch (_) {
      return const [];
    }
  }

  /// The fields the Core's alarm edit takes (`SharedAlarm`).
  Map<String, Object?> toJson() => {
    'id': id,
    'label': label,
    'hour': hour,
    'minute': minute,
    'days': days,
    'date': repeats ? '' : date,
    'enabled': enabled,
    'sound': sound,
    'gentle': gentle,
    'sunrise': sunrise,
    'briefing': briefing,
    'snooze_mins': snoozeMins,
    'device_id': deviceId,
  };

  AlarmModel copyWith({
    String? label,
    int? hour,
    int? minute,
    int? days,
    bool? enabled,
    String? sound,
    bool? gentle,
    bool? sunrise,
    bool? briefing,
    int? snoozeMins,
  }) => AlarmModel(
    id: id,
    label: label ?? this.label,
    hour: hour ?? this.hour,
    minute: minute ?? this.minute,
    days: days ?? this.days,
    date: (days ?? this.days) != 0 ? '' : date,
    enabled: enabled ?? this.enabled,
    sound: sound ?? this.sound,
    gentle: gentle ?? this.gentle,
    sunrise: sunrise ?? this.sunrise,
    briefing: briefing ?? this.briefing,
    snoozeMins: snoozeMins ?? this.snoozeMins,
    deviceId: deviceId,
    display: display,
    own: own,
    status: status,
    next: next,
  );
}

/// "6:45 AM", "12:05 AM".
String formatClock(int hour, int minute) {
  final h = hour % 12 == 0 ? 12 : hour % 12;
  final ampm = hour < 12 ? 'AM' : 'PM';
  return '$h:${minute.toString().padLeft(2, '0')} $ampm';
}

/// The next alarm this display rings (scheduled or snoozed), soonest first — for the
/// clock face's alarm slot.
DateTime? nextOwnAlarm(List<AlarmModel> alarms) {
  DateTime? best;
  for (final a in alarms) {
    if (!a.own || a.next == null) continue;
    if (a.status != AlarmStatus.scheduled && a.status != AlarmStatus.snoozed) {
      continue;
    }
    if (best == null || a.next!.isBefore(best)) best = a.next;
  }
  return best;
}

/// The soonest of this display's scheduled alarms that wants a sunrise, or null.
DateTime? nextSunrise(List<AlarmModel> alarms) {
  DateTime? best;
  for (final a in alarms) {
    if (!a.own || !a.sunrise || a.status != AlarmStatus.scheduled) continue;
    final at = a.next;
    if (at != null && (best == null || at.isBefore(best))) best = at;
  }
  return best;
}
