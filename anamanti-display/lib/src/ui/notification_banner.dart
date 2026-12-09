// Visual banner for a proactive notification pushed by the orchestrator
// (Approach A, visual-only phase). Rendered as a top-center card over the idle
// slideshow; tap to dismiss. Styling keys off the notification's priority.
//
// A "While you were busy: N notifications" summary (issue #213: what the Core held
// while this display was in do-not-disturb) shows a "Tap to see them" hint; a tap opens
// the held items as a list, and the close button dismisses it.

import 'package:flutter/material.dart';

import 'package:anamanti_display/src/engine/alarm_data.dart';
import 'package:anamanti_display/src/engine/notification_controller.dart';
import 'package:anamanti_display/src/rust/api/engine.dart';

class NotificationBanner extends StatelessWidget {
  const NotificationBanner({
    super.key,
    required this.notification,
    required this.onDismiss,
    VoidCallback? onTap,
    this.items = const [],
    this.expanded = false,
  }) : _onTap = onTap; // ignore: prefer_initializing_formals

  final NotifyEvent notification;
  final VoidCallback onDismiss;
  final VoidCallback? _onTap;

  /// The held notifications when this is a "While you were busy" summary.
  final List<HeldNotification> items;

  /// Whether the summary is open into its list.
  final bool expanded;

  Color get _accent {
    switch (notification.priority) {
      case 'alert':
        return const Color(0xFFFF5252);
      case 'reminder':
        return const Color(0xFFFFB300);
      case 'info':
      default:
        return const Color(0xFF4FC3F7);
    }
  }

  @override
  Widget build(BuildContext context) {
    final accent = _accent;
    return SafeArea(
      child: Align(
        alignment: Alignment.topCenter,
        child: Padding(
          padding: const EdgeInsets.only(top: 16),
          child: ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 560),
            child: Material(
              color: Colors.transparent,
              child: InkWell(
                borderRadius: BorderRadius.circular(16),
                onTap: _onTap ?? onDismiss,
                child: Container(
                  padding: const EdgeInsets.fromLTRB(18, 14, 14, 14),
                  decoration: BoxDecoration(
                    color: Colors.black.withValues(alpha: 0.82),
                    borderRadius: BorderRadius.circular(16),
                    border: Border(left: BorderSide(color: accent, width: 4)),
                    boxShadow: [
                      BoxShadow(
                        color: Colors.black.withValues(alpha: 0.4),
                        blurRadius: 18,
                        offset: const Offset(0, 6),
                      ),
                    ],
                  ),
                  child: Row(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Icon(_icon, color: accent, size: 22),
                      const SizedBox(width: 12),
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          mainAxisSize: MainAxisSize.min,
                          children: [
                            if (notification.title.isNotEmpty)
                              Text(
                                notification.title,
                                style: const TextStyle(
                                  color: Colors.white,
                                  fontSize: 16,
                                  fontWeight: FontWeight.w600,
                                ),
                              ),
                            if (notification.title.isNotEmpty &&
                                notification.body.isNotEmpty)
                              const SizedBox(height: 4),
                            if (notification.body.isNotEmpty && !expanded)
                              Text(
                                notification.body,
                                style: TextStyle(
                                  color: Colors.white.withValues(alpha: 0.85),
                                  fontSize: 14,
                                  height: 1.3,
                                ),
                              ),
                            if (items.isNotEmpty && !expanded)
                              Padding(
                                padding: const EdgeInsets.only(top: 6),
                                child: Text(
                                  'Tap to see them',
                                  key: const Key('notify-summary-hint'),
                                  style: TextStyle(
                                    color: accent,
                                    fontSize: 13,
                                    fontWeight: FontWeight.w600,
                                  ),
                                ),
                              ),
                            if (items.isNotEmpty && expanded)
                              _HeldList(items: items),
                          ],
                        ),
                      ),
                      const SizedBox(width: 8),
                      GestureDetector(
                        key: const Key('notify-close'),
                        behavior: HitTestBehavior.opaque,
                        onTap: onDismiss,
                        child: Padding(
                          padding: const EdgeInsets.all(4),
                          child: Icon(
                            Icons.close,
                            color: Colors.white.withValues(alpha: 0.5),
                            size: 20,
                            semanticLabel: 'Dismiss',
                          ),
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }

  IconData get _icon {
    if (items.isNotEmpty) return Icons.nightlight_round;
    switch (notification.priority) {
      case 'alert':
        return Icons.warning_amber_rounded;
      case 'reminder':
        return Icons.schedule;
      case 'info':
      default:
        return Icons.notifications_none;
    }
  }
}

/// The held notifications of an expanded summary, newest last, scrollable.
class _HeldList extends StatelessWidget {
  const _HeldList({required this.items});

  final List<HeldNotification> items;

  @override
  Widget build(BuildContext context) {
    return ConstrainedBox(
      key: const Key('notify-summary-list'),
      constraints: const BoxConstraints(maxHeight: 260),
      child: ListView.separated(
        shrinkWrap: true,
        padding: const EdgeInsets.only(top: 8),
        itemCount: items.length,
        separatorBuilder: (_, _) =>
            Divider(height: 12, color: Colors.white.withValues(alpha: 0.12)),
        itemBuilder: (context, i) {
          final item = items[i];
          final at = item.at;
          final time = at == null ? '' : formatClock(at.hour, at.minute);
          return Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            mainAxisSize: MainAxisSize.min,
            children: [
              Row(
                children: [
                  Expanded(
                    child: Text(
                      item.title.isEmpty ? 'Notification' : item.title,
                      style: const TextStyle(
                        color: Colors.white,
                        fontSize: 14,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                  ),
                  if (time.isNotEmpty)
                    Text(
                      time,
                      style: TextStyle(
                        color: Colors.white.withValues(alpha: 0.55),
                        fontSize: 12,
                      ),
                    ),
                ],
              ),
              if (item.body.isNotEmpty)
                Text(
                  item.body,
                  style: TextStyle(
                    color: Colors.white.withValues(alpha: 0.8),
                    fontSize: 13,
                    height: 1.3,
                  ),
                ),
            ],
          );
        },
      ),
    );
  }
}
