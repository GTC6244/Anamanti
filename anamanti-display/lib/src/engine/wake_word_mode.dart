// When this display listens for its wake word (issue #206).
//
// A per-display setting (Settings → Listening → Wake word → "Listen for the wake
// word"). Touch to talk always works — a long-press anywhere, or the mic button that
// appears with the settings gear after a touch — so a display can turn its wake word
// off entirely (an office display during calls; a bedside display, touch only by
// default, that must never open the mic on the TV or on room talk) and still be used.
//
// The resolved "is the wake word listening right now?" lives in one place,
// `AssistantState.wakeWordListening`, which also folds in the muted microphone. The
// controller pushes it to the engine (`setWakeWordListening`), which skips wake-word
// inference entirely while it is off and keeps the mic capturing so a touch starts a
// turn at once.

/// When the wake word listens on this display.
enum WakeWordMode {
  /// Always listening (the long-standing behaviour).
  alwaysOn,

  /// Never listening: touch to talk only. The Bedroom default. Absolute: a ringing
  /// alarm does not turn it on (the ringing screen snoozes on a tap and stops on a
  /// hold), unlike [offDuringSleepHours].
  off,

  /// Off while a meeting is on (`AssistantState.inMeeting`, issue #213): the manual
  /// "I'm in a meeting" toggle (touch or voice), or — where calendar events count as
  /// meetings, the office default — a household calendar event happening now.
  offDuringMeetings,

  /// Off during this display's sleep hours (`AssistantState.sleepActive`, issue #211).
  offDuringSleepHours;

  /// The mode a display starts with.
  static const defaultMode = WakeWordMode.alwaysOn;

  /// The label shown in Settings.
  String get label => switch (this) {
    WakeWordMode.alwaysOn => 'Always on',
    WakeWordMode.off => 'Off (touch only)',
    WakeWordMode.offDuringMeetings => 'Off during meetings',
    WakeWordMode.offDuringSleepHours => 'Off during sleep hours',
  };

  /// Whether the wake word listens under this mode right now, given whether a meeting
  /// is on and whether it is this display's sleep hours.
  bool listens({required bool inMeeting, required bool sleepHours}) =>
      switch (this) {
        WakeWordMode.alwaysOn => true,
        WakeWordMode.off => false,
        WakeWordMode.offDuringMeetings => !inMeeting,
        WakeWordMode.offDuringSleepHours => !sleepHours,
      };
}
