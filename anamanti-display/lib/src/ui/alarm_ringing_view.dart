// The ringing alarm screen (issue #212).
//
// Shown full screen, above everything, while one of this display's alarms rings
// (`AssistantState.ringingAlarm`). Built for someone half asleep:
//
//  * almost the whole screen is one big **Snooze** button — a sleepy slap anywhere
//    (even on the Stop strip) snoozes, never stops;
//  * **Stop** is a smaller strip along the bottom that needs a deliberate gesture:
//    hold it for a second, or swipe its knob across. A repeating alarm keeps its next
//    occurrence.
//
// Voice works too ("snooze", "stop" — the Core's alarm fast path). [SnoozedAlarmChip]
// is the small reminder shown while an alarm is snoozed, held to turn it off.

import 'dart:async';

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';

import 'package:anamanti_display/src/engine/alarm_data.dart';

/// How long the Stop strip must be held.
const Duration kAlarmHoldToStop = Duration(seconds: 1);

/// How far (fraction of the strip) the knob must be swiped to stop.
const double kAlarmSwipeToStop = 0.6;

class AlarmRingingView extends StatefulWidget {
  const AlarmRingingView({
    super.key,
    required this.alarm,
    required this.onSnooze,
    required this.onStop,
    this.clock = DateTime.now,
  });

  final AlarmModel alarm;
  final VoidCallback onSnooze;
  final VoidCallback onStop;
  final DateTime Function() clock;

  @override
  State<AlarmRingingView> createState() => _AlarmRingingViewState();
}

class _AlarmRingingViewState extends State<AlarmRingingView> {
  late final Timer _tick;

  /// The Stop knob's swipe progress (0..1).
  double _swipe = 0;

  /// The hint under the Stop strip flashes after a tap on it.
  bool _hint = false;
  Timer? _hintTimer;

  @override
  void initState() {
    super.initState();
    _tick = Timer.periodic(const Duration(seconds: 1), (_) {
      if (mounted) setState(() {});
    });
  }

  @override
  void dispose() {
    _tick.cancel();
    _hintTimer?.cancel();
    super.dispose();
  }

  void _slap() {
    // A tap on the Stop strip is a slap too: snooze, and say how to stop.
    setState(() => _hint = true);
    _hintTimer?.cancel();
    _hintTimer = Timer(const Duration(seconds: 3), () {
      if (mounted) setState(() => _hint = false);
    });
    widget.onSnooze();
  }

  @override
  Widget build(BuildContext context) {
    final a = widget.alarm;
    final now = widget.clock();
    final title = a.label.isEmpty ? 'Alarm' : a.label;
    return Material(
      color: Colors.black,
      child: LayoutBuilder(
        builder: (context, box) {
          final stripHeight = (box.maxHeight * 0.2).clamp(72.0, 140.0);
          return Column(
            children: [
              // The big Snooze button: everything above the Stop strip.
              Expanded(
                child: GestureDetector(
                  key: const Key('alarm-snooze'),
                  behavior: HitTestBehavior.opaque,
                  onTap: widget.onSnooze,
                  child: Container(
                    margin: const EdgeInsets.fromLTRB(16, 16, 16, 8),
                    decoration: BoxDecoration(
                      borderRadius: BorderRadius.circular(32),
                      gradient: const LinearGradient(
                        begin: Alignment.topCenter,
                        end: Alignment.bottomCenter,
                        colors: [Color(0xFF3A2A12), Color(0xFF1B1408)],
                      ),
                    ),
                    child: FittedBox(
                      fit: BoxFit.scaleDown,
                      child: Padding(
                        padding: const EdgeInsets.all(24),
                        child: Column(
                          mainAxisSize: MainAxisSize.min,
                          children: [
                            Text(
                              formatClock(now.hour, now.minute),
                              style: const TextStyle(
                                color: Colors.white,
                                fontSize: 120,
                                fontWeight: FontWeight.w200,
                              ),
                            ),
                            Text(
                              '$title · ${a.timeText}',
                              key: const Key('alarm-title'),
                              style: const TextStyle(
                                color: Colors.white70,
                                fontSize: 34,
                              ),
                            ),
                            const SizedBox(height: 28),
                            Row(
                              mainAxisSize: MainAxisSize.min,
                              children: [
                                const Icon(
                                  Icons.snooze,
                                  color: Color(0xFFFFC46B),
                                  size: 72,
                                ),
                                const SizedBox(width: 16),
                                Text(
                                  'Snooze',
                                  style: const TextStyle(
                                    color: Color(0xFFFFC46B),
                                    fontSize: 84,
                                    fontWeight: FontWeight.w600,
                                  ),
                                ),
                              ],
                            ),
                            Text(
                              '${a.snoozeMins} minutes',
                              style: const TextStyle(
                                color: Colors.white54,
                                fontSize: 28,
                              ),
                            ),
                          ],
                        ),
                      ),
                    ),
                  ),
                ),
              ),
              // The Stop strip: hold it, or swipe the knob across.
              SizedBox(
                height: stripHeight,
                child: Padding(
                  padding: const EdgeInsets.fromLTRB(16, 0, 16, 16),
                  child: _StopStrip(
                    swipe: _swipe,
                    hint: _hint,
                    onTap: _slap,
                    onHeld: widget.onStop,
                    onSwipe: (p) => setState(() => _swipe = p),
                    onSwipeEnd: () {
                      if (_swipe >= kAlarmSwipeToStop) {
                        widget.onStop();
                      }
                      setState(() => _swipe = 0);
                    },
                  ),
                ),
              ),
            ],
          );
        },
      ),
    );
  }
}

class _StopStrip extends StatelessWidget {
  const _StopStrip({
    required this.swipe,
    required this.hint,
    required this.onTap,
    required this.onHeld,
    required this.onSwipe,
    required this.onSwipeEnd,
  });

  final double swipe;
  final bool hint;
  final VoidCallback onTap;
  final VoidCallback onHeld;
  final ValueChanged<double> onSwipe;
  final VoidCallback onSwipeEnd;

  @override
  Widget build(BuildContext context) {
    return LayoutBuilder(
      builder: (context, box) {
        final width = box.maxWidth;
        final knob = box.maxHeight;
        final travel = (width - knob).clamp(1.0, double.infinity);
        return RawGestureDetector(
          key: const Key('alarm-stop'),
          behavior: HitTestBehavior.opaque,
          gestures: {
            TapGestureRecognizer:
                GestureRecognizerFactoryWithHandlers<TapGestureRecognizer>(
                  TapGestureRecognizer.new,
                  (r) => r.onTap = onTap,
                ),
            LongPressGestureRecognizer:
                GestureRecognizerFactoryWithHandlers<
                  LongPressGestureRecognizer
                >(
                  () => LongPressGestureRecognizer(duration: kAlarmHoldToStop),
                  (r) => r.onLongPress = onHeld,
                ),
            HorizontalDragGestureRecognizer:
                GestureRecognizerFactoryWithHandlers<
                  HorizontalDragGestureRecognizer
                >(HorizontalDragGestureRecognizer.new, (r) {
                  var dx = 0.0;
                  r.onStart = (_) => dx = 0;
                  r.onUpdate = (d) {
                    dx = (dx + d.delta.dx).clamp(0.0, travel);
                    onSwipe(dx / travel);
                  };
                  r.onEnd = (_) => onSwipeEnd();
                  r.onCancel = onSwipeEnd;
                }),
          },
          child: Container(
            decoration: BoxDecoration(
              color: const Color(0xFF2A2A2A),
              borderRadius: BorderRadius.circular(knob / 2),
            ),
            child: Stack(
              children: [
                Center(
                  child: Text(
                    hint ? 'Hold or swipe to stop' : 'Stop — hold or swipe',
                    style: TextStyle(
                      color: Colors.white.withValues(alpha: hint ? 0.95 : 0.6),
                      fontSize: (knob * 0.28).clamp(16.0, 30.0),
                    ),
                  ),
                ),
                Positioned(
                  left: swipe * travel,
                  top: 0,
                  bottom: 0,
                  child: Container(
                    width: knob,
                    decoration: const BoxDecoration(
                      color: Color(0xFFE5533D),
                      shape: BoxShape.circle,
                    ),
                    child: Icon(
                      Icons.alarm_off,
                      color: Colors.white,
                      size: knob * 0.5,
                    ),
                  ),
                ),
              ],
            ),
          ),
        );
      },
    );
  }
}

/// A small reminder while one of this display's alarms is snoozed: when it rings
/// again. Hold it to turn the alarm off.
class SnoozedAlarmChip extends StatelessWidget {
  const SnoozedAlarmChip({
    super.key,
    required this.alarm,
    required this.onStop,
  });

  final AlarmModel alarm;
  final VoidCallback onStop;

  @override
  Widget build(BuildContext context) {
    final at = alarm.next;
    final when = at == null ? '' : ' until ${formatClock(at.hour, at.minute)}';
    return RawGestureDetector(
      key: const Key('alarm-snoozed-chip'),
      gestures: {
        LongPressGestureRecognizer:
            GestureRecognizerFactoryWithHandlers<LongPressGestureRecognizer>(
              () => LongPressGestureRecognizer(duration: kAlarmHoldToStop),
              (r) => r.onLongPress = onStop,
            ),
      },
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 18, vertical: 10),
        decoration: BoxDecoration(
          color: Colors.black.withValues(alpha: 0.6),
          borderRadius: BorderRadius.circular(24),
          border: Border.all(color: const Color(0x66FFC46B)),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            const Icon(Icons.snooze, color: Color(0xFFFFC46B), size: 26),
            const SizedBox(width: 10),
            Flexible(
              child: Text(
                'Snoozed$when · hold to turn off',
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(color: Colors.white, fontSize: 22),
              ),
            ),
          ],
        ),
      ),
    );
  }
}
