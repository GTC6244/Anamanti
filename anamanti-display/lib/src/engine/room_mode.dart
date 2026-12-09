// Which room a display lives in (issue #211; the room-mode epic #217).
//
// A per-display setting (Settings → Device → Connection → Room) that picks sensible
// defaults for that room and is announced to the Core as the optional `room_mode`
// field of the notify `anamanti-hello`, so Core features can find a room's display
// (e.g. the bedroom display for a wake-up alarm, #212). Kitchen is the default, so a
// display that never picks a room behaves exactly as before.

import 'package:anamanti_display/src/engine/wake_word_mode.dart';

/// The room a display is in.
enum RoomMode {
  /// The default: the photo slideshow idle screen, no sleep hours.
  kitchen,

  /// Same defaults as the kitchen today; a separate value so the Core can tell them apart.
  office,

  /// A bedside display: a clock-first idle face, sleep hours on and the wake word off
  /// (touch only).
  bedroom;

  /// The default room for a display that never picked one.
  static const defaultMode = RoomMode.kitchen;

  /// The value sent to the Core (`room_mode` on the notify `anamanti-hello`).
  String get wireName => name;

  /// The label shown in Settings.
  String get label => switch (this) {
    RoomMode.kitchen => 'Kitchen',
    RoomMode.office => 'Office',
    RoomMode.bedroom => 'Bedroom',
  };

  /// The idle screen this room starts with (photos everywhere but the bedroom).
  IdleScreen get defaultIdleScreen =>
      this == RoomMode.bedroom ? IdleScreen.clock : IdleScreen.photos;

  /// Whether this room starts with sleep hours on.
  bool get defaultSleepHours => this == RoomMode.bedroom;

  /// Whether this room starts with "In the dark: turn screen and mic off" on: the
  /// bedroom, where a dark room means everyone is asleep.
  bool get defaultSleepDarkOff => this == RoomMode.bedroom;

  /// Whether a calendar event happening now counts as a meeting by default (issue
  /// #213): in the office, so do-not-disturb and "Off during meetings" follow the
  /// household calendar.
  bool get defaultCalendarMeetings => this == RoomMode.office;

  /// When this room's wake word listens by default (issue #206): a desk display must
  /// not wake during calls, and a bedside display is touch only at all hours, so the
  /// microphone never opens unless someone touches the screen (a bedroom display
  /// caught room talk as false wake words in the afternoon when it was only off during
  /// sleep hours). Touch to talk always works.
  WakeWordMode get defaultWakeWordMode => switch (this) {
    RoomMode.kitchen => WakeWordMode.alwaysOn,
    RoomMode.office => WakeWordMode.offDuringMeetings,
    RoomMode.bedroom => WakeWordMode.off,
  };
}

/// What the idle (nobody-talking) screen shows (Settings → Display → Photos).
enum IdleScreen {
  /// The photo slideshow with the small clock in the corner (the long-standing default).
  photos,

  /// A large clock face (time, date and small status icons); no photos.
  clock,

  /// Photos by day, the clock face during the night hours.
  photosByDayClockByNight;

  /// The label shown in Settings.
  String get label => switch (this) {
    IdleScreen.photos => 'Photos',
    IdleScreen.clock => 'Clock',
    IdleScreen.photosByDayClockByNight => 'Photos by day, clock by night',
  };

  /// Whether the clock face is the idle screen, given whether it is [night] (inside
  /// the display's night hours).
  bool showsClock({required bool night}) => switch (this) {
    IdleScreen.photos => false,
    IdleScreen.clock => true,
    IdleScreen.photosByDayClockByNight => night,
  };
}
