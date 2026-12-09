// A subtle connection-status chip (Plan.MD §3, Phase 5 resilience: "a subtle
// disconnected status indicator"). Unobtrusive when healthy; clearly flags when
// the Mac orchestrator is unreachable so the ambient screen never feels broken.
//
// Issue #206: a small mic-off glyph rides beside the chip while the wake word is off
// (touch to talk still works), and a "Mic off" pill replaces the idle dot while
// Android has muted the microphone (e.g. the hardware Mute button) or the display has
// closed it for the dark (`AssistantState.micPaused`).
//
// Issue #213: a small moon rides beside the chip while this display is in do-not-disturb
// (`AssistantState.dnd`): notifications wait, timers ring without speaking.

import 'package:flutter/material.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';

class StatusIndicator extends StatelessWidget {
  const StatusIndicator({super.key, required this.state});

  final AssistantState state;

  /// The healthy-idle color: a plain green dot, no label.
  static const readyColor = Color(0xFF6FDC8C);

  /// The mic-off glyph's color: quiet, like the healthy dot's neighbours.
  static const wakeOffColor = Color(0xFFFFD59E);

  /// The do-not-disturb moon's color: a soft lavender.
  static const dndColor = Color(0xFFC5B8FF);

  @override
  Widget build(BuildContext context) {
    final chip = _chip();
    final glyphs = <Widget>[
      // Do not disturb: a small moon, so it's clear notifications are waiting.
      if (state.dnd.active)
        _glyph(
          const Key('status-dnd'),
          Icons.nightlight_round,
          'Do not disturb',
          dndColor,
        ),
      // Wake word off but the mic works: a small mic-off glyph beside the chip, so it's
      // clear the display won't answer its wake word (a long-press still talks).
      if (!state.wakeWordListening && !state.micOff)
        _glyph(
          const Key('status-wake-off'),
          Icons.mic_off,
          'Wake word off',
          wakeOffColor,
        ),
    ];
    if (glyphs.isEmpty) return chip;
    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        for (final g in glyphs) ...[g, const SizedBox(width: 8)],
        chip,
      ],
    );
  }

  Widget _glyph(Key key, IconData icon, String label, Color color) => Container(
    key: key,
    padding: const EdgeInsets.all(4),
    decoration: BoxDecoration(
      color: Colors.black.withValues(alpha: 0.35),
      shape: BoxShape.circle,
    ),
    child: Icon(icon, size: 14, semanticLabel: label, color: color),
  );

  Widget _chip() {
    final (color, label, icon) = _describe(state);
    if (label == null) {
      // Healthy and idle: just a small green dot — no text, no pill. A thin dark
      // ring keeps it visible against bright photos.
      return Container(
        key: const Key('status-ready-dot'),
        width: 14,
        height: 14,
        decoration: BoxDecoration(
          color: color,
          shape: BoxShape.circle,
          border: Border.all(
            color: Colors.black.withValues(alpha: 0.35),
            width: 1.5,
          ),
        ),
      );
    }
    return DecoratedBox(
      key: Key('status-pill-$label'),
      decoration: BoxDecoration(
        color: Colors.black.withValues(alpha: 0.35),
        borderRadius: BorderRadius.circular(999),
      ),
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 7),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(icon!, size: 14, color: color),
            const SizedBox(width: 6),
            Text(
              label,
              style: TextStyle(
                color: Colors.white.withValues(alpha: 0.85),
                fontSize: 12,
                fontWeight: FontWeight.w500,
                letterSpacing: 0.2,
              ),
            ),
          ],
        ),
      ),
    );
  }

  /// `(color, label, icon)`; a null label means "healthy idle" → the bare dot.
  (Color, String?, IconData?) _describe(AssistantState s) {
    if (s.phase == TurnPhase.error) {
      return (const Color(0xFFFFB4A2), 'Reconnecting', Icons.sync_problem);
    }
    // The mic is cut (the hardware Mute button, Android silenced the recording, or the
    // display closed it for the dark): nothing can be heard, so say so rather than show
    // a healthy dot.
    if (s.micOff && s.phase == TurnPhase.idle) {
      return (const Color(0xFFFF8A80), 'Mic off', Icons.mic_off);
    }
    if (!s.online && s.captureReady && s.phase == TurnPhase.idle) {
      return (const Color(0xFFFFD59E), 'Offline', Icons.cloud_off);
    }
    switch (s.phase) {
      case TurnPhase.listening:
        return (const Color(0xFF9BE7FF), 'Listening', Icons.mic);
      case TurnPhase.processing:
        return (const Color(0xFFB8C7FF), 'Processing', Icons.hourglass_top);
      case TurnPhase.connecting:
        return (const Color(0xFF9BE7FF), 'Connecting', Icons.wifi_tethering);
      case TurnPhase.thinking:
        return (const Color(0xFFB8C7FF), 'Thinking', Icons.auto_awesome);
      case TurnPhase.speaking:
        return (const Color(0xFFA8F0C6), 'Speaking', Icons.volume_up);
      case TurnPhase.idle:
      case TurnPhase.error:
        return (readyColor, null, null);
    }
  }
}
