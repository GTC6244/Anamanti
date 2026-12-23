// Ambient Smart Display — app entry point (Plan.MD §3, Phases 5–6).
//
// An always-on landscape screen showing an idle photo slideshow that gives way to
// a live transcript + streamed reply during a voice turn, with returned TTS audio
// played by the Rust engine. Phase 6 adds a settings screen (wake word, assistant
// backend + voice, photo source, memory) reachable from a discreet control on the
// ambient screen; changing device-local settings restarts the engine and refreshes
// the slideshow, while assistant/memory settings are applied on the Mac.

import 'dart:async';
import 'dart:io';
import 'dart:math';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:http/http.dart' as http;
import 'package:path_provider/path_provider.dart';

import 'package:anamanti_display/src/engine/alarm_data.dart';
import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/engine/dnd.dart';
import 'package:anamanti_display/src/engine/model_assets.dart';
import 'package:anamanti_display/src/engine/music_channel_controller.dart';
import 'package:anamanti_display/src/engine/notification_controller.dart';
import 'package:anamanti_display/src/engine/update_controller.dart';
import 'package:anamanti_display/src/engine/weather_channel_controller.dart';
import 'package:anamanti_display/src/engine/screen_brightness.dart';
import 'package:anamanti_display/src/engine/sleep_hours.dart';
import 'package:anamanti_display/src/engine/wake_trace.dart';
import 'package:anamanti_display/src/update/updater_channel.dart';
import 'package:anamanti_display/src/engine/wakeword_config.dart';
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/settings/orchestrator_client.dart';
import 'package:anamanti_display/src/settings/settings_store.dart';
import 'package:anamanti_display/src/slideshow/ambient_photos.dart';
import 'package:anamanti_display/src/slideshow/drive_photos.dart';
import 'package:anamanti_display/src/slideshow/google_oauth_config.dart';
import 'package:anamanti_display/src/slideshow/photo_source.dart';
import 'package:anamanti_display/src/ui/alarms_screen.dart';
import 'package:anamanti_display/src/ui/ambient_screen.dart';
import 'package:anamanti_display/src/ui/settings_screen.dart';
import 'package:anamanti_display/src/wakeword/wake_word_client.dart';
import 'package:anamanti_display/src/wakeword/wake_word_sync.dart';
import 'package:anamanti_display/src/ui/slideshow_view.dart';
import 'package:anamanti_display/src/rust/api/engine.dart'
    show
        MusicConfig,
        NotifyConfig,
        alarmsSnapshot,
        setAlarmStoreDir,
        snoozeAlarm,
        stopAlarm,
        WakeWordChannelConfig,
        WeatherConfig,
        deviceHardwareId,
        dismissTimer,
        noteUserActivity,
        noteWakeTrace,
        setCameraContext,
        setFontContext,
        setDoNotDisturb,
        setMicPaused,
        setMusicContext,
        setPlaceContext,
        setRecipeContext,
        setReplyGain,
        setWakeWordListening,
        setWeatherContext,
        startTouchTurn,
        startWakeTrace,
        stopListening,
        updateDiagnosticsTuning;
import 'package:anamanti_display/src/rust/api/settings.dart'
    show getCameraStream, musicControl;
import 'package:anamanti_display/src/rust/frb_generated.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  // Immersive full-screen kiosk: hide the Android status bar (top) and nav bar
  // (bottom) so the ambient photo fills the whole display. `immersiveSticky`
  // re-hides them automatically after the transient reveal from an edge swipe.
  await SystemChrome.setEnabledSystemUIMode(SystemUiMode.immersiveSticky);
  await RustLib.init();
  runApp(const AmbientDisplayApp());
}

class AmbientDisplayApp extends StatelessWidget {
  const AmbientDisplayApp({super.key});

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'Ambient Display',
      debugShowCheckedModeBanner: false,
      theme: ThemeData.dark(useMaterial3: true),
      home: const AmbientHome(),
    );
  }
}

/// Owns the app's long-lived state: the persisted [AppSettings], the two
/// controllers (voice turn + slideshow), and the orchestrator client. Starts the
/// native engine once the wake-word config is resolved from settings, and reacts to
/// settings changes by restarting the engine and refreshing the slideshow source.
class AmbientHome extends StatefulWidget {
  const AmbientHome({super.key});

  @override
  State<AmbientHome> createState() => _AmbientHomeState();
}

class _AmbientHomeState extends State<AmbientHome> {
  final SettingsStore _store = SettingsStore();
  // Rebuilt whenever the selected orchestrator changes (boot + settings apply) so
  // every control call is pinned to the chosen Mac.
  OrchestratorClient _client = const FrbOrchestratorClient();
  final SlideshowController _slideshow = SlideshowController();

  /// Actuates the window backlight from whether the screen is awake
  /// ([AssistantState.screenAwake]) — camera presence, an active voice turn, or a
  /// full-screen mode (Plan.MD §5). Long-lived across engine restarts so it only
  /// crosses the platform channel when the target brightness actually changes.
  final ScreenBrightnessController _brightness = ScreenBrightnessController();

  AppSettings _settings = const AppSettings();
  AssistantController? _assistant;

  /// [_assistant], as a listenable for Settings: applying a setting there can
  /// restart the engine (replacing the controller) while Settings stays open, and
  /// Audio Diagnostics must follow the new one.
  final ValueNotifier<AssistantController?> _assistantListenable =
      ValueNotifier<AssistantController?>(null);

  /// Proactive-notification channel (Approach A). Rebuilt alongside the assistant so
  /// it re-pins to the selected orchestrator when that changes.
  NotificationController? _notifications;
  WeatherChannelController? _weather;
  MusicChannelController? _music;

  /// Keeps this display on the household's custom wake word
  /// (plans/WakeWordTrainingPlan.md); re-pinned with the other channels.
  WakeWordSync? _wakeWordSync;
  final ValueNotifier<Map<String, dynamic>?> _wakeWordProgress = ValueNotifier(
    null,
  );
  String _modelsDir = '';

  /// In-app updater (plans/UpdaterPlan.md). Device-local, created once
  /// in [_boot] and only on the `selfUpdate` flavor — null on `fdroid`, so no update
  /// banner or Settings page appears there.
  UpdateController? _updates;

  /// Live access tokens for each Google backend (minted from the persisted refresh
  /// tokens on boot / after a re-link). Null when unlinked or never minted → local
  /// gradients; a failed re-mint keeps the previous token (see [_refreshGoogleTokens]).
  String? _ambientAccessToken;
  String? _driveAccessToken;

  /// The refresh tokens the access tokens above were minted from, so a failed
  /// re-mint keeps a token for the same link but never one from an earlier link.
  String? _ambientTokenFor;
  String? _driveTokenFor;

  /// Every 30 min: re-mints the access tokens (they expire ~1 h) and re-lists the
  /// source when due — Google Photos every time (its media URLs expire with the
  /// token), Drive every [kDriveRelistInterval] (its links are fetched per photo).
  Timer? _photoRefreshTimer;

  /// In-memory content-filter verdicts (issue #237) keyed by Drive file id, so a photo
  /// seen again this session isn't re-downloaded or re-scored. Rejects are additionally
  /// persisted in [AppSettings.rejectedPhotoIds] so they survive a re-list / reboot.
  final Map<String, bool> _photoVerdicts = {};

  /// After a score fails (Core unreachable / timeout), skip scoring until this time so
  /// an offline Core doesn't stall the slideshow a timeout per photo — the photos show
  /// unfiltered meanwhile (fail open). Cached verdicts still apply.
  DateTime? _scoreCooldownUntil;

  /// How long to pause scoring after a failure (fail-open cooldown).
  static const Duration _kScoreCooldown = Duration(minutes: 2);

  /// Cap on the persisted [AppSettings.rejectedPhotoIds] list so it can't grow
  /// unbounded on a long-running display with a large Drive folder (the list is saved
  /// to disk and re-hashed in full on every reject). When full, the oldest ids are
  /// dropped; a dropped photo is simply re-scored the next time it comes round.
  static const int _kMaxRejectedPhotoIds = 500;

  /// Shared client for downloading a photo's bytes to score.
  final http.Client _photoHttp = http.Client();

  /// When the Drive source was last listed successfully; null when never or when
  /// the last attempt failed (→ due again on the next tick). See [driveRelistDue].
  DateTime? _photosListedAt;

  /// The sample size of that listing ([driveSampleSize]), so a photo-interval change
  /// only re-lists when it needs a different size.
  int? _listedSampleSize;

  /// Serialises photo-source work (token re-mint + listing) so overlapping triggers
  /// — boot, the 30-min tick, Settings' reload, interval/source changes — never
  /// interleave, and each sees the latest settings when it runs.
  Future<void> _photoWork = Future<void>.value();

  /// The last state line written to the wake-word trace, so it only logs changes.
  String? _lastTraceState;

  /// The spoken-reply gain last sent to the engine (sleep hours lower it), so the
  /// native call only happens on a change.
  double? _lastReplyGain;

  @override
  void initState() {
    super.initState();
    // Show the ambient slideshow immediately, independent of settings/connectivity.
    _slideshow.start();
    _boot();
  }

  Future<void> _boot() async {
    await _startWakeTrace();
    await _startAlarmStore();
    _settings = await _store.load();
    // Apply this display's own photo-rotation cadence (device-local setting).
    _slideshow.setInterval(Duration(seconds: _settings.slideIntervalSecs));
    // Ensure this display has a stable, globally-unique identity before any channel
    // dials the Core (so two displays on one Core are distinguishable). Minted once
    // from the Wi-Fi MAC, persisted, and reused on every later boot.
    _settings = await _ensureDeviceId(_settings);
    // Pin the control client to the persisted orchestrator selection.
    _client = FrbOrchestratorClient(orchestratorKey: _settings.orchestratorKey);
    // Content filter (issue #237): score each Drive photo via the Core before showing
    // it. The hook reads `_settings` / `_client` live, so it is set once.
    _slideshow.filterHook = _scorePhoto;
    // Unpack the bundled wake-word models to the filesystem before the native
    // engine tries to load them (no-op on later runs / user-dropped models).
    await ensureWakeWordModels();
    _modelsDir = (await wakeWordModelDir()).path;
    // Start the engine + UI chrome (clock, status, settings gear) FIRST so the
    // screen is usable immediately. The photo/token refresh below is network-bound
    // (mDNS + a Wyoming control round trip to the orchestrator) and must never gate
    // the UI — otherwise a slow/older/unreachable orchestrator would leave the
    // screen stuck on the loading background with no chrome.
    await _startEngine();
    // Best-effort, off the critical path: mint Google tokens (incl. the Drive bundle
    // synced from the orchestrator) and apply the selected photo source. The
    // slideshow already shows local gradients until this resolves.
    unawaited(
      _queuePhotoWork(() async {
        await _refreshGoogleTokens();
        await _applyPhotoSource();
      }),
    );
    // Keep a linked Google source fresh: access tokens expire ~1 h, so re-mint every
    // 30 min (well inside that window). Drive photos fetch their link per photo with
    // the live token, so the Drive listing (a fresh random sample of the whole
    // library) is only re-read every 6 h; Google Photos links expire with the token,
    // so that source re-lists each time. The slideshow carries on either way.
    _photoRefreshTimer?.cancel();
    _photoRefreshTimer = Timer.periodic(
      const Duration(minutes: 30),
      (_) => unawaited(_reloadPhotos()),
    );
    // In-app updater: only wire it on the selfUpdate flavor (the fdroid flavor
    // reports false and ships without it). Off the critical path — the kiosk is
    // fully usable while the first check runs.
    unawaited(_startUpdater());
  }

  /// Create and start the updater controller when this build ships the self-updater.
  Future<void> _startUpdater() async {
    if (_updates != null) return;
    final channel = UpdaterChannel();
    if (!await channel.isSelfUpdateEnabled()) return;
    final updates = UpdateController(
      channel: channel,
      baseUrl: _settings.updateBaseUrl,
      autoUpdateEnabled: _settings.autoUpdateEnabled,
    );
    await updates.start();
    if (mounted) {
      setState(() => _updates = updates);
    } else {
      updates.dispose();
    }
  }

  /// Mint and persist this display's stable [AppSettings.deviceId] on first run.
  /// Prefers the Wi-Fi MAC-derived id from the Rust engine (`anamanti-<12 hex>`);
  /// if the MAC can't be read it falls back to a persisted random id so the device
  /// still has a stable, unique identity. A no-op once an id is already stored.
  Future<AppSettings> _ensureDeviceId(AppSettings s) async {
    if (s.deviceId.isNotEmpty) return s;
    var id = '';
    try {
      id = deviceHardwareId();
    } catch (_) {
      id = '';
    }
    if (id.isEmpty) {
      final rnd = Random.secure();
      final hex = List<int>.generate(
        12,
        (_) => rnd.nextInt(16),
      ).map((n) => n.toRadixString(16)).join();
      id = 'anamanti-$hex';
    }
    final next = s.copyWith(deviceId: id);
    await _store.save(next);
    return next;
  }

  /// Refresh the linked Google source in place (re-mint token + re-list). Keeps the
  /// current slideshow if the refresh fails (transient offline) rather than dropping
  /// to gradients.
  ///
  /// [relist] forces a fresh listing (Settings' reload); [resample] re-lists only if
  /// the photo interval now calls for a different Drive sample size. Otherwise a
  /// Drive listing is only re-read when [driveRelistDue] — in between, only the
  /// token is re-minted, which each photo's link lookup reads live.
  Future<void> _reloadPhotos({bool relist = false, bool resample = false}) =>
      _queuePhotoWork(() async {
        if (_settings.photoSource == PhotoSourceKind.local) return;
        await _refreshGoogleTokens();
        final ambient = _settings.photoSource == PhotoSourceKind.ambient;
        final ok = ambient
            ? (_ambientAccessToken?.isNotEmpty ?? false)
            : (_driveAccessToken?.isNotEmpty ?? false);
        final resized =
            resample &&
            _listedSampleSize != null &&
            _listedSampleSize != _driveSampleSize;
        final due =
            relist ||
            ambient ||
            resized ||
            driveRelistDue(listedAt: _photosListedAt, now: DateTime.now());
        if (ok && due) await _applyPhotoSource(keepCurrent: true);
      });

  /// Run [op] after any photo-source work already queued (see [_photoWork]).
  Future<void> _queuePhotoWork(Future<void> Function() op) {
    final next = _photoWork.then((_) => op()).catchError((Object _) {});
    _photoWork = next;
    return next;
  }

  /// The Drive sample size for this display's photo interval.
  int get _driveSampleSize =>
      driveSampleSize(Duration(seconds: _settings.slideIntervalSecs));

  /// Mint fresh access tokens from the persisted refresh tokens so the slideshow
  /// resumes a linked source without re-linking. Each backend uses its own OAuth
  /// client (Ambient = TV client; Drive = Desktop client). Clears a token when
  /// unconfigured/unlinked (→ local gradients) or re-linked. A failed re-mint
  /// (offline) keeps the previous token for the same link: it stays valid for up to
  /// an hour, and Drive photos read it live, so clearing it would freeze the
  /// slideshow. The old token is never cleared mid-refresh, either.
  Future<void> _refreshGoogleTokens() async {
    if (kGoogleOAuthConfigured &&
        _settings.ambientLinked &&
        _settings.ambientRefreshToken.isNotEmpty) {
      final refreshToken = _settings.ambientRefreshToken;
      if (_ambientTokenFor != refreshToken) _ambientAccessToken = null;
      final client = AmbientApiClient();
      try {
        _ambientAccessToken = (await client.refresh(refreshToken)).accessToken;
        _ambientTokenFor = refreshToken;
      } catch (_) {
        // Keep the previous token for this link (see above).
      } finally {
        client.close();
      }
    } else {
      _ambientAccessToken = null;
      _ambientTokenFor = null;
    }
    // Drive is orchestrator-owned: pull the latest client creds + refresh token +
    // folder ids from the Mac (which runs consent), then mint an access token
    // on-device. The APK ships no Drive credentials — they arrive over Wyoming.
    if (_settings.photoSource == PhotoSourceKind.drive) {
      await _syncDriveFromOrchestrator();
    }
    if (_settings.driveConfigured &&
        _settings.driveLinked &&
        _settings.driveRefreshToken.isNotEmpty) {
      // Drive's refresh must use the Desktop client that issued the token (synced
      // from the orchestrator).
      final refreshToken = _settings.driveRefreshToken;
      if (_driveTokenFor != refreshToken) _driveAccessToken = null;
      final client = AmbientApiClient(
        clientId: _settings.driveClientId,
        clientSecret: _settings.driveClientSecret,
      );
      try {
        _driveAccessToken = (await client.refresh(refreshToken)).accessToken;
        _driveTokenFor = refreshToken;
      } catch (_) {
        // Keep the previous token for this link (see above).
      } finally {
        client.close();
      }
    } else {
      _driveAccessToken = null;
      _driveTokenFor = null;
    }
  }

  /// Pull the Google Drive bundle (client creds + refresh token + folder ids) from
  /// the orchestrator, which owns consent, and persist it so the slideshow keeps
  /// working offline afterward. Silently keeps the last-synced values if the Mac is
  /// unreachable, or if the orchestrator has no Drive credentials configured.
  Future<void> _syncDriveFromOrchestrator() async {
    try {
      final t = await _client.fetchDriveToken();
      // Orchestrator not set up for Drive: keep our values.
      if (!t.configured) return;
      final next = t.applyTo(_settings);
      if (next != _settings) {
        _settings = next;
        await _store.save(_settings);
      }
    } catch (_) {
      // Offline / unreachable: keep the persisted bundle.
    }
  }

  /// List the user's picked Google Photos via the Ambient API for the slideshow.
  Future<List<PhotoItem>> _listAmbientMedia({
    required String accessToken,
  }) async {
    final client = AmbientApiClient();
    try {
      return await client.listMediaItems(accessToken);
    } finally {
      client.close();
    }
  }

  /// [keepCurrent]: a refresh of the same source — keep the photo on screen and
  /// carry on, rather than restarting the slideshow (see [SlideshowController.setSource]).
  ///
  /// Only a successful Drive listing starts the 6-hour clock ([_photosListedAt]);
  /// with no token, offline, or an empty listing it stays null, so the next 30-minute
  /// tick tries again instead of leaving gradients up for hours.
  Future<void> _applyPhotoSource({bool keepCurrent = false}) async {
    final sampleSize = _driveSampleSize;
    var quickSeen = 0;
    // Build the selected Google source from its live token; with no token
    // (unlinked/offline) this resolves to the local ambient source.
    PhotoSource build({int? maxScanned}) => photoSourceFromSettings(
      _settings,
      ambientLister: _listAmbientMedia,
      // Sample enough photos to last until the next re-list at this display's
      // photo interval, so none repeat in between.
      driveLister: ({required accessToken, required folderIds, currentToken}) =>
          listDrivePhotos(
            accessToken: accessToken,
            folderIds: folderIds,
            currentToken: currentToken,
            maxPhotos: sampleSize,
            maxScanned: maxScanned,
            onCounted: maxScanned == null ? null : (n) => quickSeen = n,
          ),
      ambientAccessToken: _ambientAccessToken,
      driveAccessToken: _driveAccessToken,
      driveCurrentToken: () => _driveAccessToken ?? '',
    );
    final source = build();
    final isDrive = source is DrivePhotoSource;
    var keep = keepCurrent;
    if (isDrive && !_slideshow.showingSourcePhotos) {
      // Nothing of this source on screen yet (boot, a new link): scanning a large
      // library takes many requests, so show a quick first batch meanwhile.
      final quickOk = await _slideshow.setSource(
        build(maxScanned: kDriveQuickScan),
      );
      if (quickOk && quickSeen < kDriveQuickScan) {
        // The quick scan reached the end: it already was the full listing.
        _photosListedAt = DateTime.now();
        _listedSampleSize = sampleSize;
        return;
      }
      keep = true;
    }
    final ok = await _slideshow.setSource(source, keepCurrent: keep);
    _photosListedAt = ok && isDrive ? DateTime.now() : null;
    _listedSampleSize = ok && isDrive ? sampleSize : null;
  }

  /// Content filter for the Drive slideshow (issue #237): decide whether to show
  /// [item] by asking the Core to score its bytes. FAILS OPEN — returns `true` (show)
  /// whenever filtering is off, the source isn't Drive, the photo has no id/url, the
  /// download fails, or the Core is unreachable. A reject is cached in-memory and
  /// persisted ([AppSettings.rejectedPhotoIds]) so a later re-list skips it without
  /// re-downloading or re-scoring; cached verdicts apply offline too.
  Future<bool> _scorePhoto(PhotoItem item) async {
    if (!_settings.filterPhotos ||
        _settings.photoSource != PhotoSourceKind.drive) {
      return true;
    }
    final id = item.id;
    final url = item.imageUrl;
    if (id == null || id.isEmpty || url == null) return true;

    if (_settings.rejectedPhotoIds.contains(id)) return false;
    final cached = _photoVerdicts[id];
    if (cached != null) return cached;

    // After a recent failure, skip scoring (show unfiltered) so an offline Core doesn't
    // cost a timeout per photo.
    final cooldown = _scoreCooldownUntil;
    if (cooldown != null && DateTime.now().isBefore(cooldown)) return true;

    final Uint8List bytes;
    try {
      final resp = await _photoHttp
          .get(Uri.parse(url), headers: item.headers)
          .timeout(const Duration(seconds: 10));
      if (resp.statusCode != 200 || resp.bodyBytes.isEmpty) return true;
      bytes = resp.bodyBytes;
    } catch (_) {
      return true; // fail open on a download error
    }

    final PhotoScoreView score;
    try {
      // Bound the round-trip: if the Core goes unresponsive mid-request (e.g. it
      // restarts while this score is in flight), the call can otherwise hang forever,
      // and because the slideshow awaits this hook that stalls the whole slideshow
      // until the app restarts. A timeout makes a hung score fail open like any other
      // Core error.
      score = await _client
          .scorePhoto(id, bytes)
          .timeout(const Duration(seconds: 8));
    } catch (_) {
      _scoreCooldownUntil = DateTime.now().add(_kScoreCooldown);
      return true; // fail open when the Core is unreachable or too slow to answer
    }
    _scoreCooldownUntil = null;
    _photoVerdicts[id] = score.accepted;
    if (!score.accepted && !_settings.rejectedPhotoIds.contains(id)) {
      // Append, then bound the list (drop the oldest ids) so it never grows without
      // limit. A dropped id is just re-scored the next time that photo appears.
      var rejected = [..._settings.rejectedPhotoIds, id];
      if (rejected.length > _kMaxRejectedPhotoIds) {
        rejected = rejected.sublist(rejected.length - _kMaxRejectedPhotoIds);
      }
      final next = _settings.copyWith(rejectedPhotoIds: rejected);
      _settings = next;
      unawaited(_store.save(next));
    }
    return score.accepted;
  }

  Future<void> _startEngine() async {
    final config = await buildWakeWordConfigFrom(_settings);
    if (!mounted) return;
    _assistant?.dispose();
    final assistant = AssistantController(
      config: config,
      // A voice turn counts as activity: reset the screen-dim countdown (and
      // brighten a dimmed screen) so a hands-free conversation keeps the display awake.
      onUserActivity: noteUserActivity,
      // Tell the orchestrator what the recipe screen is showing (tab + scroll) so it
      // can drive it by voice — switch tabs, scroll, close.
      setRecipeContext: setRecipeContext,
      setWeatherContext: setWeatherContext,
      setPlaceContext: setPlaceContext,
      // Live camera view (plans/CameraPlan.md): tell the orchestrator a camera view is up
      // (so "stop" closes it), and pull the stream URL from the pinned Core on each open.
      // The URL embeds the NVR credentials — it stays in memory, never persisted/logged.
      setCameraContext: setCameraContext,
      fetchCameraStream: (camera) => getCameraStream(
        orchestratorKey: _settings.orchestratorKey,
        discoveryTimeoutSecs: BigInt.zero,
        camera: camera,
      ),
      // On-screen music transport/volume → a short-lived control round-trip to the
      // pinned Core (errors are logged, never surfaced to the UI). The returned future
      // completes with the round-trip so volume changes can coalesce; other callers
      // ignore it.
      musicControl: ({required String action, int? value}) =>
          musicControl(
            orchestratorKey: _settings.orchestratorKey,
            action: action,
            value: value,
            discoveryTimeoutSecs: BigInt.zero,
          ).then(
            (msg) {
              if (msg.isNotEmpty) debugPrint('music control: $msg');
            },
            onError: (Object e, StackTrace _) =>
                debugPrint('music control error: $e'),
          ),
      // Tell the orchestrator what the music screen is showing (track + which view) so it
      // can drive it by voice (`music_screen`) and answer "what's this song?".
      setMusicContext: setMusicContext,
      // Voice "increase font" / "decrease font": tell the orchestrator the current
      // global scale each turn, and apply + persist a requested adjustment here.
      setFontContext: setFontContext,
      // The timer "Cancel timer" button: turn the timer off in the engine, which
      // stops a ringing alarm's 5-second repeats.
      dismissNativeTimer: (id) => dismissTimer(id: id),
      // The alarm clock (#212): the ringing screen's Snooze / Stop go to the engine,
      // which applies them at once (Core or not) and tells the Core.
      alarmActions: AlarmActions(
        snooze: (id, minutes) => snoozeAlarm(id: id, minutes: minutes),
        stop: (id) => stopAlarm(id: id),
        snapshot: alarmsSnapshot,
      ),
      onFontAdjust: _onFontAdjust,
      fontScale: _settings.fontScale,
      // Touch to talk (issue #206): a long-press / the mic button starts a turn as if
      // the wake word fired, and the wake word's on/off state reaches the engine
      // (which then skips wake-word inference entirely).
      startTouchTurn: startTouchTurn,
      // A tap while listening ends the turn (no restart, no follow-up).
      stopListening: stopListening,
      setWakeWordListening: (on) => setWakeWordListening(enabled: on),
      // The saved setting from the first push: a touch-only (Bedroom) display must
      // never tell a restarting engine to listen, even for a moment.
      wakeWordMode: _settings.wakeWordMode,
      // Mic off in the dark (sleep hours, Blackout, a dark room): the engine closes the
      // microphone and reopens it on a touch.
      setMicPaused: (paused) => setMicPaused(paused: paused),
      // Do not disturb (issue #213): the resolved state goes to the engine, which tells
      // the Core (it holds banners) and skips a timer's spoken "Time's up"; the manual
      // setting and meeting toggle are saved so a restart keeps them.
      setDoNotDisturb:
          ({
            required bool active,
            required String reason,
            required int untilMs,
          }) =>
              setDoNotDisturb(active: active, reason: reason, untilMs: untilMs),
      persistDnd: _saveDnd,
      // Local end-of-speech cue tuning (device-local, A/B-adjustable in settings):
      // flip to a "processing" indicator the instant the user stops talking.
      endpointCueEnabled: _settings.endpointCueEnabled,
      endpointSilence: Duration(milliseconds: _settings.endpointSilenceMs),
      endpointRmsThreshold: _settings.endpointRmsThreshold,
      // While the status is offline, poll the orchestrator every few seconds so
      // the UI recovers on its own (e.g. after the Mac restarts) instead of
      // waiting for the next wake word. A control-protocol fetch is a full
      // discover+connect handshake, so success means we're genuinely reachable.
      probeOrchestrator: () async {
        try {
          // Pin the probe to the selected orchestrator; otherwise the Offline
          // chip could clear against a *different* Mac while the pinned one is
          // still down (strict selection).
          await FrbOrchestratorClient(
            discoveryTimeoutSecs: 2,
            orchestratorKey: _settings.orchestratorKey,
          ).fetchSettings();
          return true;
        } catch (_) {
          return false;
        }
      },
    )..start();
    // Actuate the screen backlight whenever the screen wakes or sleeps. Driven by
    // `screenAwake` (not `userPresent` alone) so a camera approach, a voice turn, or
    // a full-screen mode all restore full brightness — matching exactly when the
    // away-face blackout lifts. The old controller (if any) was just disposed,
    // dropping its listeners.
    // Night dimming rides the same path: while the camera lux sensor reports the
    // lights are off (and the setting is on), both levels drop to their night values.
    assistant.addListener(() => _applyBrightness(assistant.state));
    // What a covered camera means (Clock mode vs the day/night schedule).
    assistant.updateCoveredCamera(
      _settings.coveredCameraMode,
      _settings.nightWindow,
    );
    // Sleep hours + the idle screen (issue #211), over the same night window.
    _applySleepSettings(assistant, _settings);
    // Do not disturb (issue #213): restore the saved manual setting + meeting toggle.
    assistant.updateDndSettings(
      calendarMeetings: _settings.calendarMeetings,
      manual: _settings.dndManual,
      meeting: _settings.meetingManual,
      restore: true,
    );

    // Proactive-notification channel: a persistent, device-dialed connection to the
    // pinned orchestrator that receives pushed visual notifications (Approach A).
    // Independent of the voice engine, but re-pinned here when the orchestrator
    // selection changes (which already triggers an engine restart).
    _notifications?.dispose();
    final notifications = NotificationController(
      config: NotifyConfig(
        orchestratorKey: _settings.orchestratorKey,
        discoveryTimeoutSecs: BigInt.zero,
        deviceId: _settings.deviceId,
        deviceName: _settings.deviceName,
        // This display's room, announced to the Core (`room_mode` on the hello).
        roomMode: _settings.roomMode.wireName,
      ),
      // The household quiet time rides the notify channel (issue #213).
      onQuietTime: assistant.applyQuietTime,
    )..start();
    // An `alert` banner wakes the screen, even in sleep hours (issue #213).
    notifications.addListener(
      () => assistant.setAlertShowing(notifications.alertShowing),
    );

    // Ambient weather channel: a persistent, device-dialed connection to the pinned
    // orchestrator that receives periodic current-conditions pushes (independent of
    // the voice engine). Each push refreshes the small icon + temperature beside the
    // idle clock via the assistant's ambient weather state. Re-pinned here on an
    // orchestrator change, like the notify channel.
    _weather?.dispose();
    final weather = WeatherChannelController(
      config: WeatherConfig(
        orchestratorKey: _settings.orchestratorKey,
        discoveryTimeoutSecs: BigInt.zero,
        deviceId: _settings.deviceId,
        deviceName: _settings.deviceName,
      ),
      onReport: assistant.applyWeatherPush,
      // The household's next calendar event for the clock face rides the same channel.
      onAgenda: assistant.applyAgendaPush,
    )..start();

    // Music now-playing channel: a persistent, device-dialed connection to the pinned
    // orchestrator that streams the current track + up-next queue (independent of the
    // voice engine). Each push updates the compact control overlay / full music screens;
    // an empty push dismisses them. Re-pinned here on an orchestrator change.
    _music?.dispose();
    final music = MusicChannelController(
      config: MusicConfig(
        orchestratorKey: _settings.orchestratorKey,
        discoveryTimeoutSecs: BigInt.zero,
        deviceId: _settings.deviceId,
        deviceName: _settings.deviceName,
      ),
      onPush: assistant.applyMusicPush,
    )..start();

    // Custom wake-word channel: the household's chosen wake word (downloaded and
    // switched to here when this display follows the household) + training progress.
    _wakeWordSync?.dispose();
    final wakeWordSync = WakeWordSync(
      config: WakeWordChannelConfig(
        orchestratorKey: _settings.orchestratorKey,
        discoveryTimeoutSecs: BigInt.zero,
        deviceId: _settings.deviceId,
        deviceName: _settings.deviceName,
      ),
      client: _wakeWordClient(_settings.orchestratorKey),
      settings: () => _settings,
      apply: (next) async {
        await _store.save(next);
        await _onSettingsApplied(next);
      },
      progress: _wakeWordProgress,
    )..start();

    setState(() {
      _assistant = assistant;
      _notifications = notifications;
      _weather = weather;
      _music = music;
      _wakeWordSync = wakeWordSync;
    });
    _assistantListenable.value = assistant;
    // Apply the sleep-hours side effects (backlight, reply volume, the older-Core banner
    // hold) for the starting state, now that the new notification controller is in
    // place.
    _applyBrightness(assistant.state);
  }

  /// Apply settings changed on the [SettingsScreen] (already persisted there):
  /// refresh the slideshow if the photo source changed, restart the engine if a
  /// setting baked into its config changed, and push capture gain / wake-word
  /// thresholds to the running engine live otherwise. Assistant + VAD settings are
  /// applied on the Mac by the settings screen itself.
  Future<void> _onSettingsApplied(AppSettings next) {
    // Settings applies changes as they're made, so applies can arrive while an
    // earlier one (e.g. an engine restart) is still running. Chain them so each
    // diff is computed against the fully-applied previous state.
    final applied = _applyChain.then((_) => _applySettingsNow(next));
    _applyChain = applied.catchError((Object _) {});
    return applied;
  }

  /// Serializes [_onSettingsApplied] calls (see there).
  Future<void> _applyChain = Future<void>.value();

  Future<void> _applySettingsNow(AppSettings next) async {
    if (!mounted) return;
    // The manual do-not-disturb + meeting toggle belong to the live controller (touch,
    // voice, expiry — saved by [_saveDnd]); the settings screen's copy may be stale, so
    // keep the live ones.
    if (next.dndManual != _settings.dndManual ||
        next.meetingManual != _settings.meetingManual) {
      next = next.copyWith(
        dndManual: _settings.dndManual,
        clearDndManual: _settings.dndManual == null,
        meetingManual: _settings.meetingManual,
        clearMeetingManual: _settings.meetingManual == null,
      );
      await _store.save(next);
    }
    // Capture gain and both wake-word thresholds are live-tunable on the running
    // engine (no restart): push them straight to it. They're also persisted in
    // `_settings`, so the next engine start re-seeds the same values.
    final liveTuneChanged =
        next.captureGainDb != _settings.captureGainDb ||
        next.threshold != _settings.threshold ||
        next.activeThreshold != _settings.activeThreshold;
    final engineChanged =
        next.orchestratorKey != _settings.orchestratorKey ||
        next.deviceName != _settings.deviceName ||
        // The room is announced on the notify channel's hello, so re-open it.
        next.roomMode != _settings.roomMode ||
        next.wakeWord != _settings.wakeWord ||
        next.smoothingWindow != _settings.smoothingWindow ||
        next.fireOnPeak != _settings.fireOnPeak ||
        next.playbackBufferSecs != _settings.playbackBufferSecs ||
        // Capture-path settings are baked into the engine config at start
        // (buildWakeWordConfigFrom), so they need a restart to take effect.
        next.useAudioRecord != _settings.useAudioRecord ||
        next.platformNs != _settings.platformNs ||
        next.platformAgc != _settings.platformAgc ||
        next.platformAec != _settings.platformAec ||
        next.endpointCueEnabled != _settings.endpointCueEnabled ||
        next.endpointSilenceMs != _settings.endpointSilenceMs ||
        next.endpointRmsThreshold != _settings.endpointRmsThreshold ||
        next.dimDelaySecs != _settings.dimDelaySecs ||
        // The lux sensor's darkness threshold is baked into the engine config.
        next.nightDarkLux != _settings.nightDarkLux;
    final photoChanged =
        next.photoSource != _settings.photoSource ||
        next.ambientRefreshToken != _settings.ambientRefreshToken ||
        next.ambientDeviceId != _settings.ambientDeviceId ||
        next.ambientLinked != _settings.ambientLinked ||
        next.driveRefreshToken != _settings.driveRefreshToken ||
        !listEquals(next.driveFolderIds, _settings.driveFolderIds) ||
        next.driveLinked != _settings.driveLinked;
    // Computed before the setState below reassigns `_settings`.
    final fontChanged = next.fontScale != _settings.fontScale;

    // setState so purely-presentational changes (e.g. the listening-ring toggle and
    // its reactivity/attack/release/decay dials, and the font-size slider) repaint
    // AmbientScreen even when neither the engine nor the photo source changed.
    setState(() {
      _settings = next;
      // Re-pin the control client to the (possibly new) orchestrator selection.
      _client = FrbOrchestratorClient(
        orchestratorKey: _settings.orchestratorKey,
      );
    });
    // A manual font-size change (the Settings slider) applies to the UI via the setState
    // above (the root MediaQuery re-reads `_settings.fontScale`); also mirror it to the
    // controller so the next turn's font context reports the new scale.
    if (fontChanged) {
      _assistant?.updateFontScale(next.fontScale);
    }
    // Night dimming on/off and the covered-camera choice are live: hand the latter to
    // the controller, then re-apply the backlight for the current state.
    _assistant?.updateCoveredCamera(next.coveredCameraMode, next.nightWindow);
    if (_assistant != null) _applySleepSettings(_assistant!, next);
    _applyBrightness(_assistant?.state);
    // Photo rotation time is live: retime the running slideshow (no-op if unchanged).
    final intervalChanged =
        _slideshow.interval != Duration(seconds: next.slideIntervalSecs);
    _slideshow.setInterval(Duration(seconds: next.slideIntervalSecs));
    if (photoChanged) {
      // A new/changed link means new refresh tokens: re-mint before rebuilding.
      // Queued behind any listing in flight; not awaited, so a long Drive scan never
      // holds up the rest of this settings apply (the slideshow keeps showing the
      // current photos until the new ones are listed).
      unawaited(
        _queuePhotoWork(() async {
          await _refreshGoogleTokens();
          await _applyPhotoSource();
        }),
      );
    } else if (intervalChanged && next.photoSource == PhotoSourceKind.drive) {
      // The Drive sample is sized to the interval (driveSampleSize): re-list if the
      // new interval needs a different size, so a faster one doesn't run through
      // the current sample and repeat.
      unawaited(_reloadPhotos(resample: true));
    }
    if (engineChanged) {
      await _startEngine();
    } else if (liveTuneChanged && _assistant != null) {
      updateDiagnosticsTuning(
        gainDb: next.captureGainDb,
        threshold: next.threshold,
        activeThreshold: next.activeThreshold,
      );
      // Also fold them into the controller's config, which an engine reconnect
      // reuses — otherwise a reconnect would re-seed the old values.
      _assistant!.updateLiveTuning(
        gainDb: next.captureGainDb,
        threshold: next.threshold,
        activeThreshold: next.activeThreshold,
      );
    }
    // Push the (possibly changed) update base URL / auto-update toggle to the updater.
    await _updates?.updateConfig(
      baseUrl: next.updateBaseUrl,
      autoUpdateEnabled: next.autoUpdateEnabled,
    );
  }

  /// Drive the backlight from the live assistant state: full/away levels from
  /// [AssistantState.screenAwake], dropped to the night levels while the room counts
  /// as dark ([AssistantState.effectiveRoomDark]: the camera lux sensor, or the night
  /// window when a covered camera is on the schedule) and
  /// [AppSettings.nightDimEnabled] is on. Deduped by
  /// the controller, so it's cheap to call on every state emit.
  ///
  /// Sleep hours (issue #211) ride the same path: [sleepBacklightFor] picks the dark /
  /// peek override (leaving it fades up with a sunrise) and spoken replies are quieter
  /// while [AssistantState.sleepActive]. Banners are held for do-not-disturb on the Core
  /// (issue #213); the notification controller only hears whether this display is in
  /// DND, for its compatibility hold with an older Core.
  void _applyBrightness(AssistantState? state) {
    if (state == null) return;
    // A ringing alarm, an alarm's sunrise or an `alert` banner wants the full screen,
    // not night dimming.
    final waking =
        state.alarmRinging || state.alarmSunrise || state.alertShowing;
    final dark =
        _settings.nightDimEnabled && state.effectiveRoomDark && !waking;
    final sleep = sleepBacklightFor(state);
    _brightness.apply(
      state.screenAwake,
      dark: dark,
      sleep: sleep,
      sunriseOver: state.alarmSunrise ? kAlarmSunriseLead : null,
    );
    _notifications?.setInDnd(state.dnd.active);
    // Photos nobody can see (clock face / sleep face) aren't fetched or decoded.
    _slideshow.setPaused(state.photosHidden);
    final gain = state.sleepActive ? kSleepReplyGain : 1.0;
    if (gain != _lastReplyGain) {
      _lastReplyGain = gain;
      try {
        setReplyGain(gain: gain);
      } catch (e) {
        debugPrint('reply gain unavailable: $e');
      }
    }
    final line = wakeTraceStateLine(
      state,
      dark: dark,
      // The level actually sent (a sunrise fade applied), not just the target.
      brightness: _brightness.currentLevel,
    );
    if (line != _lastTraceState) {
      _lastTraceState = line;
      noteWakeTrace(
        message: line,
        utcOffsetMins: DateTime.now().timeZoneOffset.inMinutes,
      );
    }
  }

  /// Save this display's manual do-not-disturb + meeting toggle (issue #213) when the
  /// controller changes them (touch, voice, or running out), so a restart keeps them.
  void _saveDnd({DndManual? manual, MeetingToggle? meeting}) {
    if (!mounted) return;
    final next = _settings.copyWith(
      dndManual: manual,
      clearDndManual: manual == null,
      meetingManual: meeting,
      clearMeetingManual: meeting == null,
    );
    setState(() => _settings = next);
    _store.save(next).catchError((Object e) {
      debugPrint('could not save do-not-disturb: $e');
    });
  }

  /// Hand the sleep-hours + idle-screen settings to [assistant] (live, no restart).
  void _applySleepSettings(AssistantController assistant, AppSettings s) {
    assistant.updateSleepSettings(
      enabled: s.sleepHoursEnabled,
      style: s.sleepStyle,
      idleScreen: s.idleScreen,
      darkOff: s.sleepDarkOff,
    );
    // When the wake word listens (issue #206) — live, it can depend on sleep hours.
    assistant.updateWakeWordMode(s.wakeWordMode);
    // Whether calendar events count as meetings here (issue #213) — live.
    assistant.updateDndSettings(calendarMeetings: s.calendarMeetings);
  }

  /// Start the wake-word trace. Diagnostics only, so a failure here (no storage, say)
  /// is logged and the app carries on without it.
  Future<void> _startWakeTrace() async {
    try {
      startWakeTrace(
        dir: await wakeTraceDir(),
        utcOffsetMins: DateTime.now().timeZoneOffset.inMinutes,
      );
    } catch (e) {
      debugPrint('wake trace unavailable: $e');
    }
  }

  /// Point the alarm clock at its saved list (issue #212) before the engine starts, so
  /// this display's alarms ring from it even if the Core never answers.
  Future<void> _startAlarmStore() async {
    try {
      final base = await getApplicationSupportDirectory();
      setAlarmStoreDir(dir: '${base.path}/alarms');
    } catch (e) {
      debugPrint('alarm store unavailable: $e');
    }
  }

  /// Apply a voice font-size command ("increase font" / "decrease font"): bump the global
  /// [AppSettings.fontScale] by one step (clamped), persist it, rebuild so the root
  /// [MediaQuery] re-scales all ambient text, and tell the controller the new value so the
  /// next turn's context reports it. A no-op at the min/max bound.
  Future<void> _onFontAdjust(String direction) async {
    final step = direction == 'decrease' ? -kFontScaleStep : kFontScaleStep;
    final next = (_settings.fontScale + step).clamp(
      kFontScaleMin,
      kFontScaleMax,
    );
    if (next == _settings.fontScale) return; // already at the bound
    _settings = _settings.copyWith(fontScale: next);
    await _store.save(_settings);
    if (!mounted) return;
    setState(() {});
    _assistant?.updateFontScale(next);
  }

  WakeWordClient _wakeWordClient(String orchestratorKey) => FrbWakeWordClient(
    orchestratorKey: orchestratorKey,
    modelsDir: _modelsDir,
    samplesDir: '${Directory(_modelsDir).parent.path}/wake_takes',
  );

  /// The alarm list (issue #212), from a tap on the clock face's next alarm.
  void _openAlarms(AssistantController assistant) {
    Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => AlarmsScreen(
          listenable: assistant,
          alarms: () => assistant.state.alarms,
          editor: FrbAlarmEditor(orchestratorKey: _settings.orchestratorKey),
        ),
      ),
    );
  }

  void _openSettings() {
    Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => SettingsScreen(
          initial: _settings,
          store: _store,
          client: _client,
          onApplied: _onSettingsApplied,
          // The live engine controller powers Audio Diagnostics' meters + voice
          // enrollment; a listenable so it follows engine restarts.
          assistant: _assistantListenable,
          // Re-pinning the Core in Settings switches Settings to the new Mac.
          clientForCore: (key) => FrbOrchestratorClient(orchestratorKey: key),
          // Capture gain + wake-word thresholds apply to the running engine as the
          // sliders move (no restart).
          onLiveTune: (gainDb, threshold, activeThreshold) =>
              updateDiagnosticsTuning(
                gainDb: gainDb,
                threshold: threshold,
                activeThreshold: activeThreshold,
              ),
          // The updater controller powers the Updates page (null on fdroid).
          updates: _updates,
          // Restart the engine after a Camera grant so the proximity sensor +
          // auto-brightness start immediately (Settings → Permissions).
          onRequestEngineRestart: _startEngine,
          onReloadPhotos: () => unawaited(_reloadPhotos(relist: true)),
          wakeWordClient: _wakeWordClient,
          wakeWordProgress: _wakeWordProgress,
        ),
      ),
    );
  }

  @override
  void dispose() {
    _photoRefreshTimer?.cancel();
    _assistant?.dispose();
    _assistantListenable.dispose();
    _notifications?.dispose();
    _weather?.dispose();
    _music?.dispose();
    _wakeWordSync?.dispose();
    _wakeWordProgress.dispose();
    _updates?.dispose();
    _slideshow.dispose();
    _photoHttp.close();
    _brightness.reset();
    _brightness.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final assistant = _assistant;
    final Widget content;
    if (assistant == null) {
      // Before the engine config resolves, still show the ambient slideshow so the
      // screen is never blank on startup.
      content = Scaffold(
        backgroundColor: Colors.black,
        body: SlideshowView(
          controller: _slideshow,
          fitPhotoWhole: _settings.fitPhotoWhole,
        ),
      );
    } else {
      // Apply the global voice-controlled font scale to every piece of ambient text at
      // once: Flutter's `Text` reads `textScaler` from the ambient `MediaQuery`, so this
      // single override scales all hardcoded font sizes under `AmbientScreen`. The pushed
      // `SettingsScreen` is a separate `Navigator` route (see `_openSettings`), outside
      // this subtree, so it stays at the default size.
      content = MediaQuery(
        data: MediaQuery.of(
          context,
        ).copyWith(textScaler: TextScaler.linear(_settings.fontScale)),
        child: AmbientScreen(
          assistant: assistant,
          slideshow: _slideshow,
          notifications: _notifications,
          updates: _updates,
          onOpenSettings: _openSettings,
          onTalk: assistant.startTouchTurn,
          onStopListening: assistant.stopListening,
          onOpenAlarms: () => _openAlarms(assistant),
          listeningRingEnabled: _settings.listeningRingEnabled,
          ringReactivity: _settings.ringReactivity,
          ringAttack: _settings.ringAttack,
          ringRelease: _settings.ringRelease,
          ringDecay: _settings.ringDecay,
          fitPhotoWhole: _settings.fitPhotoWhole,
        ),
      );
    }
    // Kiosk guard: never let the hardware/gesture Back button pop the root route,
    // which would drop the whole app to the Android launcher (it looked like the app
    // "died"). Pushed routes like SettingsScreen still pop normally — this only
    // blocks exiting the app from the ambient home screen.
    return PopScope(
      canPop: false,
      // A screen touch counts as user activity: reset the dim countdown (and brighten
      // a dimmed screen) — or, during sleep hours, show the very dim clock for a few
      // seconds. Translucent so it observes every touch without stealing it from the
      // widgets below (settings control, timer chips, notification banner).
      child: Listener(
        behavior: HitTestBehavior.translucent,
        onPointerDown: (_) {
          final a = _assistant;
          if (a != null) {
            a.noteTouch();
          } else {
            noteUserActivity();
          }
        },
        child: content,
      ),
    );
  }
}
