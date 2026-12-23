// The always-on ambient display screen (Plan.MD §3, Phase 5; §5 proximity).
//
// Layered, landscape-first layout tuned for the 8-inch Echo Show:
//  * Background: the idle photo slideshow (always running).
//  * A scrim + live conversation panel fades in while a turn is active.
//  * A subtle clock (idle) and connection-status chip sit in the corners.
//  * **Away / "off" mode:** when the camera proximity sensor reports nobody is in
//    front of the display (and no turn is active), everything hides and only a
//    large, dimmed, centered clock remains — a calm at-a-glance face. Someone
//    approaching flips `userPresent` back and the full ambient screen returns.
//  * **Clock face idle screen** (issue #211): when the idle screen is the clock
//    (`AssistantState.clockIdle` — Settings → Display → Photos → Idle screen), the
//    slideshow is blacked out and a large clock with the date and small status icons
//    (temperature, the next calendar event if due soon, the next alarm) takes its place.
//  * **Sleep hours** (issue #211): a top-most black layer (`AssistantState.sleepFace`)
//    — fully black, or a warm red clock, or the brief very dim clock after a touch.
//    The listening ring is muted while sleep hours are on. Banners wait on the Core
//    (do-not-disturb, issue #213); an `alert` banner lifts the sleep face
//    (`AssistantState.alertShowing`) so it is seen.
//  * **Touch to talk** (issue #206): a long-press anywhere starts a turn (also during
//    sleep hours, over the clock face, and over full-screen modes), as does the mic
//    button that appears beside the settings gear after a touch. A single tap keeps
//    its meaning (reveal the controls / the sleep peek) and swipes still page the
//    slideshow — except while a reply is playing, when any tap barges in.
//
// The screen is driven by two [ChangeNotifier]s — [AssistantController] for the
// voice turn (and proximity presence) and [SlideshowController] for the idle
// imagery — so the photo cycle is fully decoupled from connectivity and keeps
// running when the Mac is offline.

import 'dart:async';

import 'package:flutter/material.dart';

import 'package:anamanti_display/src/engine/agenda_data.dart';
import 'package:anamanti_display/src/engine/alarm_data.dart';
import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/notification_controller.dart';
import 'package:anamanti_display/src/engine/update_controller.dart';
import 'package:anamanti_display/src/engine/weather_data.dart';
import 'package:anamanti_display/src/slideshow/photo_source.dart';
import 'package:anamanti_display/src/ui/camera_view.dart';
import 'package:anamanti_display/src/ui/conversation_view.dart';
import 'package:anamanti_display/src/ui/listening_overlay.dart';
import 'package:anamanti_display/src/ui/music_control_overlay.dart';
import 'package:anamanti_display/src/ui/next_up_view.dart';
import 'package:anamanti_display/src/ui/notification_banner.dart';
import 'package:anamanti_display/src/ui/now_playing_view.dart';
import 'package:anamanti_display/src/ui/recipe_view.dart';
import 'package:anamanti_display/src/ui/update_banner.dart';
import 'package:anamanti_display/src/ui/slideshow_view.dart';
import 'package:anamanti_display/src/ui/status_indicator.dart';
import 'package:anamanti_display/src/ui/alarm_ringing_view.dart';
import 'package:anamanti_display/src/ui/timers_overlay.dart';
import 'package:anamanti_display/src/ui/weather_icons.dart';
import 'package:anamanti_display/src/ui/place_view.dart';
import 'package:anamanti_display/src/ui/dnd_controls.dart';
import 'package:anamanti_display/src/ui/seven_day_view.dart';
import 'package:anamanti_display/src/ui/weather_view.dart';

class AmbientScreen extends StatelessWidget {
  const AmbientScreen({
    super.key,
    required this.assistant,
    required this.slideshow,
    this.notifications,
    this.updates,
    this.onOpenSettings,
    this.onTalk,
    this.onStopListening,
    this.onOpenAlarms,
    this.listeningRingEnabled = true,
    this.ringReactivity = 1.0,
    this.ringAttack = 0.65,
    this.ringRelease = 0.08,
    this.ringDecay = 0.99,
    this.fitPhotoWhole = false,
    this.cameraPlayerFactory = defaultCameraPlayer,
  });

  final AssistantController assistant;
  final SlideshowController slideshow;

  /// Whether the glowing "listening" ring pops up while listening, and its tuning
  /// (see [ListeningOverlay]) — user-adjustable in Speech Processing settings.
  /// Purely presentational; defaults keep tests/other callers unchanged.
  final bool listeningRingEnabled;
  final double ringReactivity;
  final double ringAttack;
  final double ringRelease;
  final double ringDecay;

  /// Whether the idle slideshow shows each photo whole with black bars rather than
  /// cropping it to fill the screen. Mirrors `AppSettings.fitPhotoWhole`.
  final bool fitPhotoWhole;

  /// Builds the live camera view's video player. Injectable so widget tests never
  /// need a platform video implementation; production uses [defaultCameraPlayer].
  final CameraPlayerFactory cameraPlayerFactory;

  /// Proactive notifications pushed by the orchestrator (Approach A). When null (as
  /// in widget tests that only exercise the turn UI) no banner is shown.
  final NotificationController? notifications;

  /// In-app updater (plans/UpdaterPlan.md). When null (widget tests,
  /// or the fdroid flavor) no update banner is shown.
  final UpdateController? updates;

  /// Opens the settings screen (Phase 6). When null, no settings control is shown
  /// (e.g. in widget tests that only exercise the reactive turn UI).
  final VoidCallback? onOpenSettings;

  /// Touch to talk (issue #206): starts a turn as if the wake word had fired —
  /// [AssistantController.startTouchTurn] in the app. Called on a long-press anywhere,
  /// on the mic button, and on a tap while a reply is playing (a barge-in). When null
  /// no touch-to-talk gesture or button exists.
  final VoidCallback? onTalk;

  /// Touch to stop listening: called on a tap anywhere while the device is listening
  /// (the listening ring's window) and no reply is audible —
  /// [AssistantController.stopListening] in the app. When null a tap while listening
  /// does nothing.
  final VoidCallback? onStopListening;

  /// Opens the alarm list (issue #212) — a tap on the clock face's next alarm. When
  /// null the alarm slot isn't tappable.
  final VoidCallback? onOpenAlarms;

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      backgroundColor: Colors.black,
      body: _TouchReveal(
        builder: (context, touched) => AnimatedBuilder(
          animation: assistant,
          builder: (context, _) {
            final state = assistant.state;
            // Keep the panel (and dimmed scrim) up not just while the turn is active
            // but for as long as the reply audio is still playing, so the text stays
            // on screen until it stops being read aloud.
            final active = state.displayActive;
            // Recipe mode: a parsed recipe is on screen (persists across turns while
            // cooking). It takes the screen over the idle presentation but yields to an
            // active voice turn (the conversation panel draws above it).
            final recipeActive = state.recipeActive;
            // Weather mode: the full-screen forecast is on screen. Like recipe mode it
            // takes over the idle presentation but yields to an active voice turn.
            final weatherActive = state.weatherActive;
            final placeActive = state.placeActive;
            // Live camera view (plans/CameraPlan.md), opened by voice via the Core.
            final cameraActive = state.cameraActive;
            // Core-pushed full-screen modes (recipe/weather/place/camera). These win over
            // the device-toggled music screen, which is suppressed while one is up.
            final coreMode =
                recipeActive || weatherActive || placeActive || cameraActive;
            // Music: `musicActive` means a track is playing. Which widget shows follows the
            // display's style (`musicDisplayStyle`, chosen per display by the Core),
            // or a view the user explicitly opened (tap / voice); a Core-pushed mode always
            // wins. `effectiveMusicScreen` resolves all of that in one place.
            final musicScreen = state.effectiveMusicScreen;
            final showNowPlaying = musicScreen == MusicScreen.nowPlaying;
            final showNextUp = musicScreen == MusicScreen.nextUp;
            final musicFullScreen = showNowPlaying || showNextUp;
            // Any full-screen mode that overlays the idle presentation.
            final modeActive = coreMode || musicFullScreen;
            // Away / "off" mode: nobody in front of the display and no active turn.
            // Only the big centered clock shows; everything else fades away. A turn
            // always wins (saying the wake word implies you're here), so off mode is
            // strictly the idle-and-absent case. Recipe/weather mode also imply
            // engagement, so they suppress the away face.
            // The inverse of [AssistantState.screenAwake] — the single source of truth
            // shared with the backlight actuator so the away-face and the physical
            // brightness always agree (equivalent to `!userPresent && !active &&
            // !modeActive`).
            final offMode = !state.screenAwake;
            // Sleep hours (issue #211): what the top-most sleep layer shows, if anything.
            final sleepFace = state.sleepFace;
            final sleeping = sleepFace != SleepFace.none;
            // The clock face is the idle screen (bedroom / clock-by-night).
            final clockIdle = state.clockIdle;
            final clockStatus = clockIdle ? _ClockStatus.of(state) : null;
            // The compact music control overlay rides the ambient screen when a track is
            // playing, no full music screen is up, no Core mode is up, no turn is active,
            // and someone is present.
            final musicOverlayVisible =
                state.musicActive &&
                !musicFullScreen &&
                !coreMode &&
                !active &&
                !offMode;
            // "Listening" cue: the device is actively listening to the user (wake word
            // or follow-up listen fired, through end-of-speech). Shows the big glowing
            // blue ring, which reacts to the live mic level. Suppressed when the user
            // has turned the ring off in settings.
            // Muted during sleep hours: no bright ring in a dark bedroom.
            final listening =
                state.listening && listeningRingEnabled && !state.sleepActive;
            // Timers: which of the two linked timer widgets shows is resolved in one
            // place by `effectiveTimerDisplay` ([TimerDisplayStyle]) — full screen while
            // idle, the compact chip row while a turn or any full-screen mode covers the
            // idle screen, neither in away mode.
            final timerDisplay = state.effectiveTimerDisplay;
            final fullTimersVisible =
                timerDisplay == TimerDisplayStyle.fullscreen;
            final compactTimersVisible =
                timerDisplay == TimerDisplayStyle.compact;
            // Whether the conversation panel (and its dim scrim) owns the screen: during
            // a turn, unless a just-set timer has the big timers up instead
            // (`timerSpotlight`, folded into `effectiveTimerDisplay`).
            final panelActive = active && !fullTimersVisible;
            // The settings gear shows only after a touch, and is blocked ONLY by a
            // full-screen widget: the turn's conversation panel, a full-screen mode
            // (recipe/weather/place/music now-playing/up-next), or the big
            // screen-filling idle timers — and not in away mode. Partial overlays
            // (the compact music bar, the listening ring, banners) never block it.
            final fullScreenWidget = active || modeActive || fullTimersVisible;
            final showSettings =
                touched && !fullScreenWidget && !offMode && !sleeping;
            // The awake clock face (the clock idle screen while someone is here). Yields
            // like the small idle clock does: to a turn, a mode, and the big timers.
            final clockFaceVisible =
                clockIdle &&
                !offMode &&
                !active &&
                !modeActive &&
                state.timers.isEmpty;
            // Touch to talk. A long-press anywhere starts a turn; a quick tap keeps its
            // usual meaning and a horizontal swipe still pages the slideshow (the
            // gesture arena gives a moving finger to the drag and a short touch to the
            // tap). While the assistant's reply is audible, any tap barges in instead;
            // while it is listening, a tap stops listening.
            final talk = onTalk;
            // The alarm clock (issue #212): a ringing alarm takes the whole screen; a
            // snoozed one leaves a small reminder (held to turn it off).
            final ringingAlarm = state.ringingAlarm;
            AlarmModel? snoozedAlarm;
            for (final a in state.alarms) {
              if (a.own && a.snoozed) snoozedAlarm ??= a;
            }
            final replyAudible =
                state.audioPlaying || state.phase == TurnPhase.speaking;
            return GestureDetector(
              key: const Key('touch-to-talk'),
              behavior: HitTestBehavior.translucent,
              onLongPress: talk,
              onTap: talk != null && replyAudible
                  ? talk
                  : state.listening
                  ? onStopListening
                  : null,
              child: Stack(
                fit: StackFit.expand,
                children: [
                  // Idle imagery, always cycling underneath.
                  SlideshowView(
                    controller: slideshow,
                    fitPhotoWhole: fitPhotoWhole,
                  ),

                  // Away mode blacks out the slideshow so only the big clock remains; so
                  // does the clock idle screen (photos off).
                  IgnorePointer(
                    child: AnimatedContainer(
                      key: const Key('photo-blackout'),
                      duration: const Duration(milliseconds: 500),
                      color: Colors.black.withValues(
                        alpha: offMode || clockIdle ? 1.0 : 0.0,
                      ),
                    ),
                  ),

                  // Dim scrim that deepens while a turn is active so text stays legible.
                  // Pointer-transparent so idle swipes reach the slideshow below.
                  IgnorePointer(
                    child: AnimatedContainer(
                      duration: const Duration(milliseconds: 400),
                      color: Colors.black.withValues(
                        alpha: panelActive ? 0.55 : 0.15,
                      ),
                    ),
                  ),

                  // Big, screen-filling timers — the idle presentation
                  // (`TimerDisplayStyle.fullscreen`), and also mid-turn the moment a new
                  // timer is set (`timerSpotlight`). Fades out while the conversation or a
                  // full-screen mode is up (survives as the compact overlay below) and in
                  // away mode (only the clock shows). Ignores pointers when hidden so it never steals
                  // taps meant for the conversation.
                  AnimatedOpacity(
                    opacity: fullTimersVisible ? 1 : 0,
                    duration: const Duration(milliseconds: 300),
                    child: IgnorePointer(
                      ignoring: !fullTimersVisible,
                      child: FullScreenTimersView(
                        timers: state.timers,
                        onDismiss: assistant.dismissTimer,
                      ),
                    ),
                  ),

                  // Recipe mode: a full-screen 3-tab cooking view. Sits above the idle
                  // presentation but below the conversation panel, so a voice turn mid-cook
                  // ("next step", a follow-up) still overlays it. Dismissed by voice
                  // ("done cooking") or the view's own close control.
                  AnimatedOpacity(
                    opacity: recipeActive ? 1 : 0,
                    duration: const Duration(milliseconds: 250),
                    child: IgnorePointer(
                      ignoring: !recipeActive,
                      child: recipeActive
                          ? RecipeView(
                              key: ValueKey(
                                state.recipe!.sourceUrl.isNotEmpty
                                    ? state.recipe!.sourceUrl
                                    : state.recipe!.title,
                              ),
                              recipe: state.recipe!,
                              onClose: assistant.dismissRecipe,
                              tab: state.recipeTab,
                              onTabSelected: assistant.setRecipeTab,
                              scrollSeq: state.recipeScrollSeq,
                              scrollDir: state.recipeScrollDir,
                              onScrollPositionChanged:
                                  assistant.reportRecipeScrollPosition,
                              highlightedStep: state.recipeStep,
                              stepSeq: state.recipeStepSeq,
                              onStepSelected: assistant.selectRecipeStep,
                            )
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // Weather mode: a full-screen forecast. The default hourly view (today's
                  // big conditions panel + a 10-hour row) or, when the report's layout is
                  // "week", the separate 7-day forecast widget (7 columns of highs/lows).
                  // Same precedence as recipe mode — above the idle presentation, below the
                  // conversation panel, so a voice turn still overlays it. Dismissed by
                  // voice or the view's own close control.
                  AnimatedOpacity(
                    opacity: weatherActive ? 1 : 0,
                    duration: const Duration(milliseconds: 250),
                    child: IgnorePointer(
                      ignoring: !weatherActive,
                      child: weatherActive
                          ? (state.weather!.isWeek
                                ? SevenDayView(
                                    key: ValueKey(
                                      'week:${state.weather!.locationLabel}',
                                    ),
                                    weather: state.weather!,
                                    onClose: assistant.dismissWeather,
                                  )
                                : WeatherView(
                                    key: ValueKey(state.weather!.locationLabel),
                                    weather: state.weather!,
                                    onClose: assistant.dismissWeather,
                                  ))
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // Place mode: a full-screen place card (photo + details). Same precedence
                  // as recipe/weather mode — above the idle presentation, below the
                  // conversation panel. Dismissed by voice or the view's own close control.
                  AnimatedOpacity(
                    opacity: placeActive ? 1 : 0,
                    duration: const Duration(milliseconds: 250),
                    child: IgnorePointer(
                      ignoring: !placeActive,
                      child: placeActive
                          ? PlaceView(
                              key: ValueKey(state.place!.name),
                              place: state.place!,
                              onClose: assistant.dismissPlace,
                            )
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // Camera mode: the full-screen live camera view (video only). Same
                  // precedence as the place card — above the idle presentation, below the
                  // conversation panel. Keyed on the open sequence so a new show (or a
                  // reopen) builds a fresh player, and the player is disposed as soon as the
                  // view closes. Dismissed by the ✕, voice "stop", or the 60 s auto-close.
                  AnimatedOpacity(
                    opacity: cameraActive ? 1 : 0,
                    duration: const Duration(milliseconds: 250),
                    child: IgnorePointer(
                      ignoring: !cameraActive,
                      child: cameraActive
                          ? CameraView(
                              key: ValueKey('camera:${state.camera!.seq}'),
                              session: state.camera!,
                              onClose: assistant.dismissCamera,
                              playerFactory: cameraPlayerFactory,
                            )
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // Music now-playing: a full-screen view (artwork + transport + volume),
                  // shown while the full-screen preference is set (and someone is there), or
                  // opened by tapping the compact control overlay. Same precedence as the
                  // Core-pushed modes — above the idle presentation, below the conversation
                  // panel — and suppressed while a Core mode is up. The minimize control
                  // returns to the compact bar (music keeps playing).
                  AnimatedOpacity(
                    opacity: showNowPlaying ? 1 : 0,
                    duration: const Duration(milliseconds: 250),
                    child: IgnorePointer(
                      ignoring: !showNowPlaying,
                      child: showNowPlaying
                          ? NowPlayingView(
                              // Radio keys on the station so a new song from the
                              // stream doesn't rebuild the whole view.
                              key: ValueKey(
                                state.music!.isRadio
                                    ? 'now-playing:radio:${state.music!.stationId}'
                                    : 'now-playing:${state.music!.trackTitle}',
                              ),
                              music: state.music!,
                              onClose: assistant.closeMusicScreen,
                              onPlayPause: assistant.playPauseMusic,
                              onNext: assistant.nextTrack,
                              onPrevious: assistant.previousTrack,
                              onVolume: assistant.setMusicVolume,
                              onShowQueue: assistant.showMusicQueue,
                            )
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // Music up-next: the full-screen queue list, reached from the now-playing
                  // view's "Up next" control. Back returns to now-playing; close returns to
                  // the overlay.
                  AnimatedOpacity(
                    opacity: showNextUp ? 1 : 0,
                    duration: const Duration(milliseconds: 250),
                    child: IgnorePointer(
                      ignoring: !showNextUp,
                      child: showNextUp
                          ? NextUpView(
                              key: const ValueKey('next-up'),
                              music: state.music!,
                              onClose: assistant.closeMusicScreen,
                              onBack: assistant.backToNowPlaying,
                              onSelect: assistant.skipToQueueTrack,
                            )
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // The live conversation panel fades in for the duration of a turn.
                  AnimatedOpacity(
                    opacity: panelActive ? 1 : 0,
                    duration: const Duration(milliseconds: 300),
                    child: IgnorePointer(
                      ignoring: !panelActive,
                      child: Padding(
                        padding: const EdgeInsets.all(28),
                        child: ConversationView(state: state),
                      ),
                    ),
                  ),

                  // "Listening" cue: a large glowing blue ring centered on screen while
                  // the device is listening to the user — from the wake word until
                  // end-of-speech — reacting to the live mic level. Draws above the
                  // conversation panel and below the status chip / settings / banner.
                  // Pointer-transparent — a touch should still reach the slideshow /
                  // dismiss controls beneath it. The ring widget only exists while shown
                  // so its pulse controller isn't spinning during the whole idle day.
                  IgnorePointer(
                    child: AnimatedOpacity(
                      key: const Key('listening-cue'),
                      opacity: listening ? 1 : 0,
                      duration: const Duration(milliseconds: 250),
                      child: listening
                          ? ListeningOverlay(
                              level: state.micLevel,
                              reactivity: ringReactivity,
                              attack: ringAttack,
                              release: ringRelease,
                              decay: ringDecay,
                            )
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // "Stopped listening" note: a few seconds of centered text after a tap
                  // stops listening, where the ring was, saying how to start again.
                  // Visual only (no sound) and pointer-transparent.
                  IgnorePointer(
                    child: AnimatedOpacity(
                      key: const Key('stopped-listening-notice'),
                      opacity: state.stoppedListening ? 1 : 0,
                      duration: const Duration(milliseconds: 250),
                      child: state.stoppedListening
                          ? _StoppedListeningNotice(
                              wakeWordOn: state.wakeWordListening,
                            )
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // Bottom strip: the idle clock (time + weather) on the left, and the
                  // bottom-widget slot to its right. LAYOUT RULE (plans/DisplayUI.md,
                  // "Bottom-edge layout rule"): no bottom widget may ever cover the
                  // time/weather — they share this Row, so the slot can only take the
                  // space the clock leaves, right-aligned in line with it. Add any future
                  // bottom widget to the slot, never as its own bottom Positioned.
                  Positioned(
                    left: 28,
                    right: 20,
                    bottom: 24,
                    child: Row(
                      crossAxisAlignment: CrossAxisAlignment.center,
                      children: [
                        // Idle clock. Yields to the big timer display, to a turn, and to
                        // away mode (where the large centered clock takes over).
                        AnimatedOpacity(
                          key: const Key('idle-clock'),
                          opacity:
                              (active ||
                                  offMode ||
                                  clockIdle ||
                                  modeActive ||
                                  state.timers.isNotEmpty)
                              ? 0
                              : 1,
                          duration: const Duration(milliseconds: 300),
                          child: _AmbientClock(weather: state.weatherCurrent),
                        ),
                        const SizedBox(width: 24),
                        // Bottom-widget slot, right-aligned. Today: the compact music
                        // control bar (artwork + title + transport + volume) that rides
                        // the ambient screen while a track plays; tapping it opens the
                        // full now-playing screen. Hidden during a turn, in away mode,
                        // and while any full screen is up.
                        Expanded(
                          child: AnimatedOpacity(
                            key: const Key('music-overlay'),
                            opacity: musicOverlayVisible ? 1 : 0,
                            duration: const Duration(milliseconds: 250),
                            child: IgnorePointer(
                              ignoring: !musicOverlayVisible,
                              child: musicOverlayVisible
                                  ? Align(
                                      alignment: Alignment.centerRight,
                                      child: MusicControlOverlay(
                                        music: state.music!,
                                        onPlayPause: assistant.playPauseMusic,
                                        onNext: assistant.nextTrack,
                                        onPrevious: assistant.previousTrack,
                                        onVolume: assistant.setMusicVolume,
                                        onTap: assistant.openNowPlaying,
                                        onExpand: assistant.expandMusic,
                                      ),
                                    )
                                  : const SizedBox.shrink(),
                            ),
                          ),
                        ),
                      ],
                    ),
                  ),

                  // Away-mode face: a large, dimmed, centered clock. Fades in when the
                  // proximity sensor reports the room is empty; the low opacity (on top
                  // of the already-dimmed backlight) keeps it calm and glare-free.
                  IgnorePointer(
                    child: AnimatedOpacity(
                      key: const Key('away-face'),
                      opacity: offMode ? 1 : 0,
                      duration: const Duration(milliseconds: 500),
                      child: Center(
                        child: _AmbientClock(large: true, status: clockStatus),
                      ),
                    ),
                  ),

                  // Clock face idle screen (issue #211): the big clock with the date and
                  // the status icons, at full strength while someone is here. Its next-alarm
                  // icon opens the alarm list (#212).
                  IgnorePointer(
                    ignoring: !clockFaceVisible || onOpenAlarms == null,
                    child: AnimatedOpacity(
                      key: const Key('clock-face'),
                      opacity: clockFaceVisible ? 1 : 0,
                      duration: const Duration(milliseconds: 400),
                      child: clockIdle
                          ? Center(
                              child: _AmbientClock(
                                large: true,
                                alpha: 0.92,
                                status: clockStatus,
                                onAlarmTap: onOpenAlarms,
                              ),
                            )
                          : const SizedBox.shrink(),
                    ),
                  ),

                  // Connection-status chip, top-right. Hidden in away mode.
                  Positioned(
                    right: 20,
                    top: 18,
                    child: AnimatedOpacity(
                      opacity: offMode ? 0 : 1,
                      duration: const Duration(milliseconds: 300),
                      child: StatusIndicator(state: state),
                    ),
                  ),

                  // Discreet settings control, top-left. Hidden by default: it appears
                  // only for a few seconds after the screen is touched, and only when no
                  // full-screen widget is up (turn panel, full-screen mode, or big idle
                  // timers) and we're not in away mode.
                  if (onOpenSettings != null)
                    Positioned(
                      left: 12,
                      top: 10,
                      child: AnimatedOpacity(
                        opacity: showSettings ? 0.7 : 0,
                        duration: const Duration(milliseconds: 300),
                        child: IconButton(
                          key: const Key('open-settings'),
                          tooltip: 'Settings',
                          onPressed: showSettings ? onOpenSettings : null,
                          icon: Icon(
                            Icons.settings,
                            color: Colors.white.withValues(alpha: 0.9),
                          ),
                        ),
                      ),
                    ),

                  // Touch to talk: a mic button beside the gear, revealed by the same touch
                  // and hidden by the same full-screen widgets.
                  if (talk != null)
                    Positioned(
                      left: onOpenSettings != null ? 60 : 12,
                      top: 10,
                      child: AnimatedOpacity(
                        opacity: showSettings ? 0.7 : 0,
                        duration: const Duration(milliseconds: 300),
                        child: IconButton(
                          key: const Key('touch-talk-button'),
                          tooltip: 'Talk',
                          onPressed: showSettings ? talk : null,
                          icon: Icon(
                            state.micOff ? Icons.mic_off : Icons.mic,
                            color: Colors.white.withValues(alpha: 0.9),
                          ),
                        ),
                      ),
                    ),

                  // Do not disturb (issue #213): a moon button beside the gear and the
                  // mic, revealed by the same touch; its menu turns do-not-disturb on
                  // or off and starts or ends a meeting.
                  if (onOpenSettings != null)
                    Positioned(
                      left: 12 + 48.0 + (talk != null ? 48 : 0),
                      top: 10,
                      child: AnimatedOpacity(
                        opacity: showSettings ? 0.7 : 0,
                        duration: const Duration(milliseconds: 300),
                        child: DndQuickButton(
                          assistant: assistant,
                          enabled: showSettings,
                        ),
                      ),
                    ),

                  // Proactive notification banner, top layer so it sits above the
                  // conversation and clock. Rebuilds independently on its own controller,
                  // and shows even in away mode (an alert should draw attention). Do not
                  // disturb (sleep hours included) is decided on the Core, which holds
                  // banners for this display and lets alerts through (issue #213), so
                  // whatever arrives is shown.
                  if (notifications != null)
                    ListenableBuilder(
                      listenable: notifications!,
                      builder: (context, _) {
                        final note = notifications!.current;
                        return AnimatedSwitcher(
                          duration: const Duration(milliseconds: 250),
                          child: note == null
                              ? const SizedBox.shrink()
                              : NotificationBanner(
                                  key: ValueKey(note.id),
                                  notification: note,
                                  onDismiss: notifications!.dismiss,
                                  onTap: notifications!.tap,
                                  items: notifications!.heldItems,
                                  expanded: notifications!.expanded,
                                ),
                        );
                      },
                    ),

                  // Update banner, top-most. Rebuilds on its own controller; shows an
                  // "update available" prompt and the download/install progress.
                  if (updates != null && !state.sleepActive)
                    ListenableBuilder(
                      listenable: updates!,
                      builder: (context, _) {
                        final visible = updates!.bannerVisible;
                        return AnimatedSwitcher(
                          duration: const Duration(milliseconds: 250),
                          child: !visible
                              ? const SizedBox.shrink()
                              : UpdateBanner(
                                  key: const ValueKey('update-banner'),
                                  controller: updates!,
                                  onAction: () {
                                    switch (updates!.status) {
                                      case UpdateStatus.available:
                                        updates!.download();
                                      case UpdateStatus.readyToInstall:
                                        updates!.install();
                                      case UpdateStatus.error:
                                        updates!.retry();
                                      default:
                                        break;
                                    }
                                  },
                                  onDismiss: updates!.dismissBanner,
                                ),
                        );
                      },
                    ),

                  // Compact timer badge, top-center — the TOP-MOST layer so a running timer
                  // always has z-order precedence over every other overlay and banner. Shown
                  // whenever timers run and the big screen-filling presentation is hidden (a
                  // turn is active or a full-screen mode is up), so the timer stays glanceable
                  // instead of disappearing behind the conversation, music, recipe, weather,
                  // or place views. Padded clear of the settings button (top-left) and status
                  // chip (top-right).
                  Positioned(
                    top: 16,
                    left: 64,
                    right: 120,
                    child: AnimatedOpacity(
                      opacity: compactTimersVisible ? 1 : 0,
                      duration: const Duration(milliseconds: 300),
                      child: IgnorePointer(
                        ignoring: !compactTimersVisible,
                        child: Align(
                          alignment: Alignment.topCenter,
                          child: CompactTimersOverlay(
                            timers: state.timers,
                            onDismiss: assistant.dismissTimer,
                          ),
                        ),
                      ),
                    ),
                  ),

                  // A snoozed alarm's reminder, top-center under the timer badge.
                  if (snoozedAlarm != null && ringingAlarm == null && !sleeping)
                    Positioned(
                      top: 72,
                      left: 0,
                      right: 0,
                      child: Center(
                        child: SnoozedAlarmChip(
                          alarm: snoozedAlarm,
                          onStop: () => assistant.stopAlarm(snoozedAlarm!.id),
                        ),
                      ),
                    ),

                  // Sleep hours (issue #211), above everything: fully black, the warm red
                  // clock, or — after a touch — the very dim clock that fades back. It takes
                  // touches (so a tap in the dark can't press anything underneath); the app
                  // shell still sees them and starts the peek. The peek also shows a dim
                  // settings button, so sleep hours (or wrong night hours) can always be
                  // changed without waiting for morning.
                  IgnorePointer(
                    ignoring: !sleeping,
                    child: AnimatedOpacity(
                      key: const Key('sleep-overlay'),
                      opacity: sleeping ? 1 : 0,
                      duration: const Duration(milliseconds: 800),
                      child: Stack(
                        fit: StackFit.expand,
                        children: [
                          AbsorbPointer(
                            child: ColoredBox(
                              color: Colors.black,
                              child: AnimatedOpacity(
                                key: const Key('sleep-clock'),
                                opacity:
                                    sleepFace == SleepFace.dimClock ||
                                        sleepFace == SleepFace.peek
                                    ? 1
                                    : 0,
                                duration: const Duration(milliseconds: 1200),
                                child: Center(
                                  child: _AmbientClock(
                                    large: true,
                                    color: kSleepClockColor,
                                    alpha: sleepFace == SleepFace.peek
                                        ? 0.55
                                        : 0.35,
                                    showDate: false,
                                  ),
                                ),
                              ),
                            ),
                          ),
                          if (onOpenSettings != null &&
                              sleepFace == SleepFace.peek)
                            Positioned(
                              left: 12,
                              top: 10,
                              child: IconButton(
                                key: const Key('sleep-open-settings'),
                                tooltip: 'Settings',
                                onPressed: onOpenSettings,
                                icon: Icon(
                                  Icons.settings,
                                  color: kSleepClockColor.withValues(
                                    alpha: 0.55,
                                  ),
                                ),
                              ),
                            ),
                        ],
                      ),
                    ),
                  ),

                  // A ringing alarm (issue #212), above everything: a big Snooze, and a
                  // Stop that needs a hold or a swipe. A ringing alarm already ends the
                  // sleep face (it lights the screen), so nothing hides it.
                  if (ringingAlarm != null)
                    Positioned.fill(
                      child: AlarmRingingView(
                        key: ValueKey('alarm-ringing-${ringingAlarm.id}'),
                        alarm: ringingAlarm,
                        onSnooze: () => assistant.snoozeAlarm(ringingAlarm.id),
                        onStop: () => assistant.stopAlarm(ringingAlarm.id),
                      ),
                    ),
                ],
              ),
            );
          },
        ),
      ),
    );
  }
}

/// Tracks whether the screen was touched recently: any pointer-down anywhere flips
/// `touched` to true for [revealFor], re-armed by each new touch. Uses a
/// translucent [Listener] so it observes touches without consuming them — swipes
/// and taps still reach the slideshow and controls beneath.
/// The note shown after a tap stops listening ([AssistantState.stoppedListening]).
/// How to start again depends on whether this display listens for its wake word.
class _StoppedListeningNotice extends StatelessWidget {
  const _StoppedListeningNotice({required this.wakeWordOn});

  final bool wakeWordOn;

  @override
  Widget build(BuildContext context) {
    return Center(
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 36, vertical: 24),
        decoration: BoxDecoration(
          color: Colors.black.withValues(alpha: 0.6),
          borderRadius: BorderRadius.circular(24),
        ),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const Text(
              'Stopped listening',
              style: TextStyle(
                color: Colors.white,
                fontSize: 40,
                fontWeight: FontWeight.w400,
              ),
            ),
            const SizedBox(height: 8),
            Text(
              wakeWordOn
                  ? "I'll wake again when you ask."
                  : "Touch and hold the screen when you need me.",
              style: const TextStyle(color: Colors.white70, fontSize: 24),
            ),
          ],
        ),
      ),
    );
  }
}

class _TouchReveal extends StatefulWidget {
  const _TouchReveal({required this.builder});

  final Widget Function(BuildContext context, bool touched) builder;

  /// How long the touch-revealed controls stay up after the last touch.
  static const revealFor = Duration(seconds: 5);

  @override
  State<_TouchReveal> createState() => _TouchRevealState();
}

class _TouchRevealState extends State<_TouchReveal> {
  bool _touched = false;
  Timer? _hide;

  void _onTouch(PointerDownEvent _) {
    _hide?.cancel();
    _hide = Timer(_TouchReveal.revealFor, () {
      if (mounted) setState(() => _touched = false);
    });
    if (!_touched) setState(() => _touched = true);
  }

  @override
  void dispose() {
    _hide?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Listener(
      behavior: HitTestBehavior.translucent,
      onPointerDown: _onTouch,
      child: widget.builder(context, _touched),
    );
  }
}

/// The warm red used for the clock during sleep hours (gentle on night vision).
const Color kSleepClockColor = Color(0xFFFF3D1F);

/// What the clock face's status row shows; each slot is hidden when empty.
class _ClockStatus {
  const _ClockStatus({this.weather, this.nextEvent, this.nextAlarm});

  factory _ClockStatus.of(AssistantState state) => _ClockStatus(
    weather: state.weatherCurrent,
    nextEvent: state.nextEvent,
    nextAlarm: state.nextAlarm,
  );

  final WeatherData? weather;
  final AgendaEvent? nextEvent;
  final DateTime? nextAlarm;
}

/// A minimal ticking clock for the idle screen. In [large] mode it renders as the
/// big centered face (the dimmed away-mode clock, the clock idle screen, or the sleep
/// clock) — time, date unless [showDate] is off, and the [status] row when given;
/// otherwise it's the small bottom-left idle clock (time + the weather chip).
class _AmbientClock extends StatefulWidget {
  const _AmbientClock({
    this.large = false,
    this.weather,
    this.status,
    this.color = Colors.white,
    this.alpha = 0.5,
    this.showDate = true,
    this.onAlarmTap,
  });

  /// A tap on the next-alarm status item (opens the alarm list), or null.
  final VoidCallback? onAlarmTap;

  /// Render the large centered variant.
  final bool large;

  /// The large variant's status icons (temperature, next event, next alarm), or null
  /// for none (the classic away face).
  final _ClockStatus? status;

  /// The large variant's text colour and opacity (white at 0.5 = the away face).
  final Color color;
  final double alpha;

  /// Whether the large variant shows the date under the time.
  final bool showDate;

  /// Current ambient conditions for the small icon + temperature beside the time
  /// (idle variant only). `null` hides the indicator (weather off / not yet fetched).
  final WeatherData? weather;

  @override
  State<_AmbientClock> createState() => _AmbientClockState();
}

class _AmbientClockState extends State<_AmbientClock> {
  late final Stream<DateTime> _ticks = Stream<DateTime>.periodic(
    const Duration(seconds: 1),
    (_) => DateTime.now(),
  );

  static const _months = [
    'January',
    'February',
    'March',
    'April',
    'May',
    'June',
    'July',
    'August',
    'September',
    'October',
    'November',
    'December',
  ];

  String _fmt(DateTime t) {
    final h = t.hour % 12 == 0 ? 12 : t.hour % 12;
    final m = t.minute.toString().padLeft(2, '0');
    final ampm = t.hour < 12 ? 'AM' : 'PM';
    return '$h:$m $ampm';
  }

  String _fmtDate(DateTime t) => '${_months[t.month - 1]} ${t.day}, ${t.year}';

  @override
  Widget build(BuildContext context) {
    return StreamBuilder<DateTime>(
      stream: _ticks,
      builder: (context, snap) {
        final now = snap.data ?? DateTime.now();
        if (widget.large) {
          // The big face. FittedBox guards the widest times ("12:00 PM") against
          // overflow on the 8-inch panel.
          final ink = widget.color.withValues(alpha: widget.alpha);
          final status = widget.status;
          final statusItems = status == null
              ? const <Widget>[]
              : _statusItems(status, now, ink);
          return FittedBox(
            fit: BoxFit.scaleDown,
            child: Padding(
              padding: const EdgeInsets.symmetric(horizontal: 24),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                children: [
                  Text(
                    _fmt(now),
                    style: TextStyle(
                      color: ink,
                      fontSize: 168,
                      fontWeight: FontWeight.w200,
                      letterSpacing: 2.0,
                    ),
                  ),
                  if (widget.showDate)
                    Text(
                      _fmtDate(now),
                      style: TextStyle(
                        color: ink,
                        fontSize: 48,
                        fontWeight: FontWeight.w200,
                        letterSpacing: 2.0,
                      ),
                    ),
                  if (statusItems.isNotEmpty)
                    Padding(
                      padding: const EdgeInsets.only(top: 20),
                      child: Row(
                        key: const Key('clock-status'),
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          for (var i = 0; i < statusItems.length; i++) ...[
                            if (i > 0) const SizedBox(width: 36),
                            statusItems[i],
                          ],
                        ],
                      ),
                    ),
                ],
              ),
            ),
          );
        }
        final weather = widget.weather;
        return Row(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.center,
          children: [
            Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  _fmt(now),
                  style: TextStyle(
                    color: Colors.white.withValues(alpha: 0.92),
                    fontSize: 50,
                    fontWeight: FontWeight.w300,
                    letterSpacing: 1.0,
                  ),
                ),
                Text(
                  _fmtDate(now),
                  style: TextStyle(
                    color: Colors.white.withValues(alpha: 0.92),
                    fontSize: 22,
                    fontWeight: FontWeight.w300,
                    letterSpacing: 0.5,
                  ),
                ),
              ],
            ),
            if (weather != null) _weatherChip(weather),
          ],
        );
      },
    );
  }

  /// The clock face's status icons: the next alarm, the current temperature, and the
  /// next calendar event if it starts soon. Empty slots are left out.
  List<Widget> _statusItems(_ClockStatus status, DateTime now, Color ink) {
    final style = TextStyle(
      color: ink,
      fontSize: 34,
      fontWeight: FontWeight.w300,
    );
    Widget item(Key key, IconData icon, String text) => Row(
      key: key,
      mainAxisSize: MainAxisSize.min,
      children: [
        Icon(icon, size: 34, color: ink),
        const SizedBox(width: 10),
        ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 520),
          child: Text(text, style: style, overflow: TextOverflow.ellipsis),
        ),
      ],
    );
    final alarm = status.nextAlarm;
    final weather = status.weather;
    final event = status.nextEvent;
    return [
      if (alarm != null && alarm.isAfter(now))
        GestureDetector(
          behavior: HitTestBehavior.opaque,
          onTap: widget.onAlarmTap,
          child: item(
            const Key('clock-status-alarm'),
            Icons.alarm,
            _fmt(alarm),
          ),
        ),
      if (weather != null)
        item(
          const Key('clock-status-weather'),
          weatherIcon(
            weather.current.weatherCode,
            isDay: weather.current.isDay,
          ),
          '${weather.current.temp}${weather.unitSuffix}',
        ),
      if (event != null && event.isSoon(now))
        item(
          const Key('clock-status-event'),
          Icons.event,
          '${_fmt(event.start)} ${event.title}',
        ),
    ];
  }

  /// The small weather indicator beside the time: a condition icon + current
  /// temperature, sourced from the periodic ambient push.
  Widget _weatherChip(WeatherData weather) {
    final c = weather.current;
    return Padding(
      padding: const EdgeInsets.only(left: 16),
      child: Row(
        key: const Key('idle-weather'),
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(
            weatherIcon(c.weatherCode, isDay: c.isDay),
            size: 34,
            color: weatherIconColor(c.weatherCode, isDay: c.isDay),
          ),
          const SizedBox(width: 6),
          Text(
            '${c.temp}${weather.unitSuffix}',
            style: TextStyle(
              color: Colors.white.withValues(alpha: 0.92),
              fontSize: 32,
              fontWeight: FontWeight.w400,
            ),
          ),
        ],
      ),
    );
  }
}
