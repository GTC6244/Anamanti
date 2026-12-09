// Proactive notifications (Approach A, visual-only phase).
//
// The Rust engine holds a persistent "notify" channel open to the pinned
// orchestrator and streams pushed `NotifyEvent`s (see `start_notify_channel` in
// `rust/src/api/engine.rs`). This controller subscribes to that stream, exposes the
// currently-displayed notification to the UI, and auto-dismisses it after a while
// (or on tap). It is deliberately independent of [AssistantController]: the notify
// channel is a sidecar, unrelated to the voice-turn lifecycle, so a problem on one
// never disturbs the other.

import 'dart:async';

import 'package:flutter/foundation.dart';

import 'package:anamanti_display/src/rust/api/engine.dart';

/// Injectable stream factory so widget tests can drive notifications without the
/// native channel. Defaults to [startNotifyChannel].
typedef NotifyStreamFactory = Stream<NotifyEvent> Function(NotifyConfig);

/// Owns the notify channel subscription and the current on-screen notification.
class NotificationController extends ChangeNotifier {
  NotificationController({
    required NotifyConfig config,
    NotifyStreamFactory? startChannel,
    Duration autoDismiss = const Duration(seconds: 20),
    // `config`/`autoDismiss` are public named params; a `this._config` initializing
    // formal would be an unusable private named parameter, so assign them here.
  }) : _config = config, // ignore: prefer_initializing_formals
       _startChannel = startChannel ?? _defaultChannel,
       _autoDismiss = autoDismiss; // ignore: prefer_initializing_formals

  static Stream<NotifyEvent> _defaultChannel(NotifyConfig config) =>
      startNotifyChannel(config: config);

  final NotifyConfig _config;
  final NotifyStreamFactory _startChannel;
  final Duration _autoDismiss;

  StreamSubscription<NotifyEvent>? _sub;
  Timer? _dismissTimer;
  NotifyEvent? _current;

  /// While held (sleep hours, issue #211), incoming notifications wait here instead of
  /// showing; they show one after another once released. Bounded to the newest
  /// [maxHeld].
  final List<NotifyEvent> _held = <NotifyEvent>[];
  bool _holding = false;
  bool _disposed = false;

  /// How many held notifications are kept (oldest dropped first).
  static const int maxHeld = 10;

  /// Whether banners are being held.
  bool get holding => _holding;

  /// How many notifications are waiting for the hold to end.
  int get heldCount => _held.length;

  /// The notification currently shown, or null when nothing is showing.
  NotifyEvent? get current => _current;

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

  /// Hold banners ([hold] = true, e.g. while sleep hours are on) or release them. While
  /// held, new notifications queue silently (a banner already up is put back in the
  /// queue); on release they show in arrival order, each for the usual time. A no-op
  /// when unchanged.
  void setHeld(bool hold) {
    if (_disposed || hold == _holding) return;
    _holding = hold;
    if (hold) {
      final showing = _current;
      if (showing != null) {
        _dismissTimer?.cancel();
        _dismissTimer = null;
        _current = null;
        _queue(showing, front: true);
        notifyListeners();
      }
    } else if (_current == null) {
      _showNextHeld();
    }
  }

  void _queue(NotifyEvent event, {bool front = false}) {
    if (front) {
      _held.insert(0, event);
    } else {
      _held.add(event);
    }
    while (_held.length > maxHeld) {
      _held.removeAt(0);
    }
  }

  void _showNextHeld() {
    if (_holding || _held.isEmpty) return;
    _show(_held.removeAt(0));
  }

  void _onEvent(NotifyEvent event) {
    if (_holding) {
      _queue(event);
      return;
    }
    _show(event);
  }

  void _show(NotifyEvent event) {
    _current = event;
    _dismissTimer?.cancel();
    if (_autoDismiss > Duration.zero) {
      _dismissTimer = Timer(_autoDismiss, dismiss);
    }
    notifyListeners();
  }

  /// Dismiss the current notification (auto-expiry or a user tap).
  void dismiss() {
    _dismissTimer?.cancel();
    _dismissTimer = null;
    if (_current != null) {
      _current = null;
      notifyListeners();
    }
    // Banners held during sleep hours drain one at a time.
    _showNextHeld();
  }

  @override
  void dispose() {
    _disposed = true;
    _dismissTimer?.cancel();
    _sub?.cancel();
    super.dispose();
  }
}
