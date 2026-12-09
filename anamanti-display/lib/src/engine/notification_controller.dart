// Proactive notifications (Approach A, visual-only phase).
//
// The Rust engine holds a persistent "notify" channel open to the pinned
// orchestrator and streams pushed `NotifyEvent`s (see `start_notify_channel` in
// `rust/src/api/engine.rs`). This controller subscribes to that stream, exposes the
// currently-displayed notification to the UI, and auto-dismisses it after a while
// (or on tap). It is deliberately independent of [AssistantController]: the notify
// channel is a sidecar, unrelated to the voice-turn lifecycle, so a problem on one
// never disturbs the other.
//
// Do not disturb (issue #213) is decided on the Core, not here: while this display is
// in do-not-disturb the Core holds its banners (an `alert` still comes straight
// through) and, when it ends, sends one "While you were busy: N notifications" summary
// carrying the held items ([NotifyEvent.itemsJson]); a tap expands it into the list.
// So this controller shows what arrives, one banner at a time: while a summary or an
// `alert` is up, ordinary banners wait their turn behind it (an `alert` never waits,
// and a summary it covers comes back after it). The same channel carries the household
// quiet time, handed to [onQuietTime].
//
// Compatibility only: a Core older than #213 holds nothing. Such a Core never sends the
// quiet time, which a newer one sends first on every connection, so until one arrives
// this controller keeps #218's old local hold while the display is in do-not-disturb
// ([setInDnd]). It is never the DND rule: with a current Core it does nothing.

import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';

import 'package:anamanti_display/src/rust/api/engine.dart';

/// Injectable stream factory so widget tests can drive notifications without the
/// native channel. Defaults to [startNotifyChannel].
typedef NotifyStreamFactory = Stream<NotifyEvent> Function(NotifyConfig);

/// One held notification inside a "While you were busy" summary.
@immutable
class HeldNotification {
  const HeldNotification({
    required this.id,
    required this.priority,
    required this.title,
    required this.body,
    this.at,
  });

  final String id;
  final String priority;
  final String title;
  final String body;

  /// When the Core received it.
  final DateTime? at;

  /// The held items of a summary banner (empty for an ordinary one or bad JSON).
  static List<HeldNotification> parseAll(String json) {
    if (json.trim().isEmpty) return const [];
    try {
      final v = jsonDecode(json);
      if (v is! List) return const [];
      return [
        for (final item in v)
          if (item is Map)
            HeldNotification(
              id: '${item['id'] ?? ''}',
              priority: '${item['priority'] ?? 'info'}',
              title: '${item['title'] ?? ''}',
              body: '${item['body'] ?? ''}',
              at: item['at_ms'] is num && (item['at_ms'] as num) > 0
                  ? DateTime.fromMillisecondsSinceEpoch(
                      (item['at_ms'] as num).toInt(),
                    )
                  : null,
            ),
      ];
    } catch (_) {
      return const [];
    }
  }
}

/// Owns the notify channel subscription and the current on-screen notification.
class NotificationController extends ChangeNotifier {
  NotificationController({
    required NotifyConfig config,
    NotifyStreamFactory? startChannel,
    Duration autoDismiss = const Duration(seconds: 20),
    Duration summaryDismiss = const Duration(minutes: 2),
    this.onQuietTime,
    // `config`/`autoDismiss` are public named params; a `this._config` initializing
    // formal would be an unusable private named parameter, so assign them here.
  }) : _config = config, // ignore: prefer_initializing_formals
       _startChannel = startChannel ?? _defaultChannel,
       _autoDismiss = autoDismiss, // ignore: prefer_initializing_formals
       _summaryDismiss = summaryDismiss; // ignore: prefer_initializing_formals

  static Stream<NotifyEvent> _defaultChannel(NotifyConfig config) =>
      startNotifyChannel(config: config);

  final NotifyConfig _config;
  final NotifyStreamFactory _startChannel;
  final Duration _autoDismiss;

  /// How long a "While you were busy" summary stays (longer: it has a list to read).
  final Duration _summaryDismiss;

  /// The household quiet time pushed by the Core: when it ends, or null (none).
  final void Function(DateTime? until)? onQuietTime;

  StreamSubscription<NotifyEvent>? _sub;
  Timer? _dismissTimer;
  NotifyEvent? _current;
  List<HeldNotification> _items = const [];
  bool _expanded = false;
  bool _disposed = false;

  /// Banners waiting their turn (behind a summary or an alert, or held for an older
  /// Core), oldest first, bounded to [maxPending].
  final List<NotifyEvent> _pending = <NotifyEvent>[];

  /// How many waiting banners are kept (oldest dropped first).
  static const int maxPending = 10;

  /// Whether the Core holds banners for do-not-disturb itself (it sent the quiet time,
  /// which only a Core with #213 does). Until then [setInDnd] holds locally.
  bool _coreRoutesDnd = false;

  /// Whether this display is in do-not-disturb (see [setInDnd]).
  bool _inDnd = false;

  /// How many banners are waiting to show.
  int get pendingCount => _pending.length;

  /// Whether the Core has shown it holds banners for do-not-disturb (#213).
  bool get coreRoutesDnd => _coreRoutesDnd;

  /// Whether the banner showing is an `alert` (it wakes the screen, even in sleep
  /// hours — see `AssistantState.alertShowing`).
  bool get alertShowing => _isAlert(_current);

  /// Whether banners are held here for an older Core right now.
  bool get _holdingLocally => _inDnd && !_coreRoutesDnd;

  static bool _isAlert(NotifyEvent? e) =>
      e != null && e.priority.trim().toLowerCase() == 'alert';

  /// The notification currently shown, or null when nothing is showing.
  NotifyEvent? get current => _current;

  /// The held notifications when [current] is a "While you were busy" summary.
  List<HeldNotification> get heldItems => _items;

  /// Whether [current] is a summary of held notifications.
  bool get isSummary => _items.isNotEmpty;

  /// Whether the summary is expanded into its list.
  bool get expanded => _expanded;

  /// Subscribe to the notify channel. Safe to call once; a second call is a no-op.
  void start() {
    if (_sub != null) return;
    _sub = _startChannel(_config).listen(
      _onEvent,
      onError: (Object e, StackTrace _) =>
          debugPrint('notify channel error: $e'),
      onDone: () => debugPrint('notify channel closed'),
      cancelOnError: false,
    );
  }

  /// Whether this display is in do-not-disturb (from `AssistantState.dnd`). Only
  /// matters with a Core older than #213 (see the file header); a no-op when unchanged.
  void setInDnd(bool inDnd) {
    if (_disposed || inDnd == _inDnd) return;
    _inDnd = inDnd;
    if (_current == null) _showNext();
  }

  void _onEvent(NotifyEvent event) {
    if (event.kind == 'quiet_time') {
      if (!_coreRoutesDnd) {
        _coreRoutesDnd = true;
        if (_current == null) _showNext();
      }
      final ms = event.quietUntilMs;
      onQuietTime?.call(
        ms > 0 ? DateTime.fromMillisecondsSinceEpoch(ms) : null,
      );
      return;
    }
    final current = _current;
    if (_isAlert(event)) {
      // An alert never waits; a summary it covers comes back after it.
      if (current != null && isSummary) _queue(current, front: true);
      _show(event);
      return;
    }
    if (_holdingLocally || (current != null && (isSummary || alertShowing))) {
      _queue(event);
      return;
    }
    _show(event);
  }

  void _queue(NotifyEvent event, {bool front = false}) {
    if (front) {
      _pending.insert(0, event);
    } else {
      _pending.add(event);
    }
    while (_pending.length > maxPending) {
      _pending.removeAt(0);
    }
  }

  void _showNext() {
    if (_holdingLocally || _pending.isEmpty) return;
    _show(_pending.removeAt(0));
  }

  void _show(NotifyEvent event) {
    _current = event;
    _items = HeldNotification.parseAll(event.itemsJson);
    _expanded = false;
    _armDismiss(_items.isEmpty ? _autoDismiss : _summaryDismiss);
    notifyListeners();
  }

  void _armDismiss(Duration after) {
    _dismissTimer?.cancel();
    _dismissTimer = after > Duration.zero ? Timer(after, dismiss) : null;
  }

  /// A tap on the banner: a summary opens into its list (and stays a while longer);
  /// any other banner is dismissed.
  void tap() {
    if (_current == null) return;
    if (isSummary && !_expanded) {
      _expanded = true;
      _armDismiss(_summaryDismiss);
      notifyListeners();
      return;
    }
    dismiss();
  }

  /// Dismiss the current notification (auto-expiry, the close button or a tap).
  void dismiss() {
    _dismissTimer?.cancel();
    _dismissTimer = null;
    if (_current != null) {
      _current = null;
      _items = const [];
      _expanded = false;
      notifyListeners();
    }
    // The next waiting banner, if any.
    _showNext();
  }

  @override
  void dispose() {
    _disposed = true;
    _dismissTimer?.cancel();
    _sub?.cancel();
    super.dispose();
  }
}
