// The household's next calendar event, for the clock face's status row (issue #211).
//
// The Core reads its web calendars and pushes the next timed event (or "nothing") over
// the ambient `role=weather` channel as an `anamanti-agenda` frame; the Rust channel
// hands it to Dart as `{"title","start_ms"}` JSON (empty = nothing coming up).
//
// Issue #213: the same push also carries the next event's `end_ms` and the timed event
// happening now (`"now": {"title","end_ms"}`) — the calendar meeting signal
// ([AgendaMeetings]).

import 'dart:convert';

import 'package:flutter/foundation.dart';

import 'package:anamanti_display/src/engine/dnd.dart';

/// How soon an event has to start to show on the clock face.
const Duration kAgendaSoon = Duration(hours: 3);

/// One upcoming calendar event.
@immutable
class AgendaEvent {
  const AgendaEvent({required this.title, required this.start});

  final String title;
  final DateTime start;

  /// Parse the channel's JSON; `null` for "nothing coming up" (empty) or bad input.
  static AgendaEvent? tryParse(String json) {
    if (json.trim().isEmpty) return null;
    try {
      final v = jsonDecode(json);
      if (v is! Map) return null;
      final title = v['title'];
      final ms = v['start_ms'];
      if (title is! String || title.trim().isEmpty || ms is! num) return null;
      return AgendaEvent(
        title: title.trim(),
        start: DateTime.fromMillisecondsSinceEpoch(ms.toInt()),
      );
    } catch (_) {
      return null;
    }
  }

  /// Whether it is still ahead of [now] and starts within [soon].
  bool isSoon(DateTime now, {Duration soon = kAgendaSoon}) =>
      start.isAfter(now) && !start.isAfter(now.add(soon));

  @override
  bool operator ==(Object other) =>
      other is AgendaEvent && other.title == title && other.start == start;

  @override
  int get hashCode => Object.hash(title, start);
}

/// The meeting side of an agenda push (issue #213): the timed event happening now, and
/// when the next event ends (so it becomes the meeting when it starts).
@immutable
class AgendaMeetings {
  const AgendaMeetings({this.now, this.nextEnd});

  final CalendarMeeting? now;
  final DateTime? nextEnd;

  /// Parse the channel's JSON; empty for "nothing" or bad input.
  static AgendaMeetings tryParse(String json) {
    if (json.trim().isEmpty) return const AgendaMeetings();
    try {
      final v = jsonDecode(json);
      if (v is! Map) return const AgendaMeetings();
      CalendarMeeting? now;
      final n = v['now'];
      if (n is Map && n['end_ms'] is num) {
        final title = n['title'];
        now = CalendarMeeting(
          title: title is String ? title.trim() : '',
          end: DateTime.fromMillisecondsSinceEpoch(
            (n['end_ms'] as num).toInt(),
          ),
        );
      }
      final end = v['end_ms'];
      return AgendaMeetings(
        now: now,
        nextEnd: end is num
            ? DateTime.fromMillisecondsSinceEpoch(end.toInt())
            : null,
      );
    } catch (_) {
      return const AgendaMeetings();
    }
  }
}
