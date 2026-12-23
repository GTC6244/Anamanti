// The idle ambient photo slideshow (Plan.MD §3, Phase 5; decision table: idle
// screen = photo slideshow from a chosen Google Photos/Drive folder).
//
// Design goals:
//  * The slideshow runs **independently of the assistant connection** — it keeps
//    cycling even when the Mac is unreachable (Plan.MD §3, Phase 5 resilience).
//  * The photo *source* is pluggable. [LocalPhotoSource] is an always-available
//    offline fallback (curated ambient gradients) so a fresh device shows a
//    pleasant idle screen before any account is linked; [GooglePhotoSource] is the
//    on-device OAuth source wired in the settings screen (Phase 6).
//  * Loading is resilient: if the configured source fails (no auth / offline) the
//    controller silently falls back to the local source.
//
// Google Photos linking uses the **Ambient API** (device-code + QR; the Echo Show
// has no Play Services). The flow + media listing + token refresh live in
// `ambient_photos.dart`; this file only defines the [PhotoSource] abstraction and
// the [AmbientMediaLister] seam, so it carries no network dependency and stays
// trivially testable.

import 'dart:async';
import 'dart:math';

import 'package:flutter/material.dart';

import 'package:anamanti_display/src/settings/app_settings.dart';

/// One slide: a remote image (with a graceful gradient fallback), a built-in
/// ambient gradient, or a *lazy* remote image whose link is fetched just before it
/// is shown. Kept intentionally small so sources can be mocked.
@immutable
class PhotoItem {
  const PhotoItem.network(this.imageUrl, {this.caption, this.headers, this.id})
    : gradient = _defaultGradient,
      resolve = null;

  const PhotoItem.gradient(this.gradient, {this.caption})
    : imageUrl = null,
      headers = null,
      id = null,
      resolve = null;

  /// A photo known only by [id] until [resolve] fetches a fresh link for it. For
  /// sources whose links and tokens expire within hours (Drive): the list can be
  /// read rarely while every photo still downloads with a live link.
  /// [SlideshowController] resolves it before putting it on screen.
  const PhotoItem.lazy(this.resolve, {required String this.id, this.caption})
    : imageUrl = null,
      headers = null,
      gradient = _defaultGradient;

  /// Stable id of the underlying photo (e.g. the Drive file id), when known.
  final String? id;

  /// For a lazy item, fetches the ready-to-show network item; null otherwise.
  final Future<PhotoItem> Function()? resolve;

  /// Whether this is a remote photo (now or once resolved), not a gradient.
  bool get isPhoto => imageUrl != null || resolve != null;

  /// Whether this is the same underlying photo as [other].
  bool samePhotoAs(PhotoItem other) =>
      id != null ? id == other.id : imageUrl == other.imageUrl;

  /// Remote image URL, or null for a pure gradient slide.
  final String? imageUrl;

  /// Optional HTTP headers used to fetch [imageUrl] (e.g. the Drive
  /// `Authorization: Bearer <token>` header for `?alt=media` downloads).
  final Map<String, String>? headers;

  /// Fallback / background gradient colors.
  final List<Color> gradient;

  /// Optional caption (e.g. album name, date).
  final String? caption;

  static const List<Color> _defaultGradient = [
    Color(0xFF1A2036),
    Color(0xFF0B0E1A),
  ];
}

/// Keeps a uniformly random sample of at most [capacity] items from a stream of
/// unknown length (reservoir sampling). Lets a lister walk a library of tens of
/// thousands of photos while holding only [capacity] of them, so every photo has an
/// equal chance of reaching the slideshow, not just the newest.
class ReservoirSampler<T> {
  ReservoirSampler(this.capacity, {Random? random})
    : _random = random ?? Random();

  /// Most items kept.
  final int capacity;
  final Random _random;
  final List<T> _items = [];
  int _seen = 0;

  /// How many items have been offered (the full library size once a scan ends).
  int get seen => _seen;

  void add(T item) {
    _seen++;
    if (_items.length < capacity) {
      _items.add(item);
      return;
    }
    final j = _random.nextInt(_seen);
    if (j < capacity) _items[j] = item;
  }

  /// The sample in random order, so the slideshow order is random too.
  List<T> shuffled() => List<T>.of(_items)..shuffle(_random);
}

/// Loads the user's picked Google Photos media items using an OAuth access token.
/// Implemented by `AmbientApiClient.listMediaItems` in `ambient_photos.dart`;
/// injected so [AmbientPhotoSource] and [photoSourceFromSettings] carry no network
/// dependency.
typedef AmbientMediaLister =
    Future<List<PhotoItem>> Function({required String accessToken});

/// Loads the images in a set of Drive folder IDs using an OAuth access token.
/// [currentToken] returns the live token when a lazy item later fetches its link
/// (the listing's token may have expired by then). Implemented by `listDrivePhotos`
/// in `drive_photos.dart`; injected so [DrivePhotoSource] and
/// [photoSourceFromSettings] carry no network dependency.
typedef DrivePhotoLister =
    Future<List<PhotoItem>> Function({
      required String accessToken,
      required List<String> folderIds,
      String Function()? currentToken,
    });

/// Decides whether a resolved slideshow photo should be shown (issue #237 content
/// filter). Returns `true` to show it, `false` to skip it (the slideshow advances to
/// the next photo, bounded by the controller's lookup-attempt cap). MUST fail open
/// (return `true`) on any error so the slideshow keeps running when the Core is
/// unreachable. Wired by the app layer (which owns the Core client + settings); the
/// controller stays network-free so it is trivially testable.
typedef PhotoFilterHook = Future<bool> Function(PhotoItem item);

/// A source of slideshow photos.
abstract class PhotoSource {
  /// Human-readable label shown in settings ("Local", "Google Photos: Family").
  String get label;

  /// Load the current set of photos. May throw if the source is unavailable
  /// (offline, not authorized); callers should fall back to [LocalPhotoSource].
  Future<List<PhotoItem>> loadPhotos();
}

/// Always-available offline source: a curated set of calm ambient gradients so the
/// idle screen looks intentional with no account linked and no network.
class LocalPhotoSource implements PhotoSource {
  const LocalPhotoSource();

  @override
  String get label => 'Local ambient';

  @override
  Future<List<PhotoItem>> loadPhotos() async {
    return const [
      PhotoItem.gradient([
        Color(0xFF243B55),
        Color(0xFF141E30),
      ], caption: 'Dusk'),
      PhotoItem.gradient([
        Color(0xFF3A1C71),
        Color(0xFF161226),
      ], caption: 'Aurora'),
      PhotoItem.gradient([
        Color(0xFF0F2027),
        Color(0xFF203A43),
      ], caption: 'Deep'),
      PhotoItem.gradient([
        Color(0xFF42275A),
        Color(0xFF1B1035),
      ], caption: 'Twilight'),
      PhotoItem.gradient([
        Color(0xFF16222A),
        Color(0xFF3A6073),
      ], caption: 'Slate'),
    ];
  }
}

/// On-device Google Photos source via the **Ambient API** (the purpose-built API
/// for ambient devices). Reads the media items the user selected in the Google
/// Photos app for this device, via the injected [lister]. Throws (→ caller falls
/// back to [LocalPhotoSource]) when there's no token.
class AmbientPhotoSource implements PhotoSource {
  const AmbientPhotoSource({required this.accessToken, required this.lister});

  /// OAuth access token (minted on boot from the persisted refresh token).
  final String accessToken;

  /// Injected media loader (see `AmbientApiClient.listMediaItems`).
  final AmbientMediaLister lister;

  @override
  String get label => 'Google Photos';

  @override
  Future<List<PhotoItem>> loadPhotos() async {
    if (accessToken.isEmpty) {
      throw StateError('Google Photos not linked — link it in settings');
    }
    return lister(accessToken: accessToken);
  }
}

/// On-device Google **Drive** source (interim, while the Ambient API is
/// partner-gated). Lists every image in the configured [folderIds] via the injected
/// [lister]. Throws (→ caller falls back to [LocalPhotoSource]) when there's no token
/// or no folder configured.
class DrivePhotoSource implements PhotoSource {
  const DrivePhotoSource({
    required this.accessToken,
    required this.folderIds,
    required this.lister,
    this.currentToken,
  });

  /// OAuth access token (minted on boot from the persisted Drive refresh token).
  final String accessToken;

  /// The live token, re-minted every 30 min — used when each photo's link is
  /// fetched, which can be hours after the listing. Defaults to [accessToken].
  final String Function()? currentToken;

  /// Drive folder IDs to pull images from.
  final List<String> folderIds;

  /// Injected Drive image loader (see `listDrivePhotos`).
  final DrivePhotoLister lister;

  @override
  String get label => 'Google Drive';

  @override
  Future<List<PhotoItem>> loadPhotos() async {
    if (accessToken.isEmpty) {
      throw StateError('Google Drive not linked — link it in settings');
    }
    if (folderIds.isEmpty) {
      throw StateError('No Drive folder configured');
    }
    return lister(
      accessToken: accessToken,
      folderIds: folderIds,
      currentToken: currentToken,
    );
  }
}

/// Build the [PhotoSource] the slideshow should use for the given [settings], based
/// on the selected [PhotoSourceKind]. Falls back to [LocalPhotoSource] whenever the
/// chosen Google source isn't linked or has no live access token, so the idle screen
/// is always populated. Access tokens are minted from the persisted refresh tokens
/// on boot; the listers are the concrete Ambient / Drive loaders.
PhotoSource photoSourceFromSettings(
  AppSettings settings, {
  required AmbientMediaLister ambientLister,
  required DrivePhotoLister driveLister,
  String? ambientAccessToken,
  String? driveAccessToken,
  String Function()? driveCurrentToken,
}) {
  switch (settings.photoSource) {
    case PhotoSourceKind.ambient:
      if (settings.ambientLinked &&
          ambientAccessToken != null &&
          ambientAccessToken.isNotEmpty) {
        return AmbientPhotoSource(
          accessToken: ambientAccessToken,
          lister: ambientLister,
        );
      }
    case PhotoSourceKind.drive:
      if (settings.driveLinked &&
          driveAccessToken != null &&
          driveAccessToken.isNotEmpty &&
          settings.driveFolderIds.isNotEmpty) {
        return DrivePhotoSource(
          accessToken: driveAccessToken,
          folderIds: settings.driveFolderIds,
          lister: driveLister,
          currentToken: driveCurrentToken,
        );
      }
    case PhotoSourceKind.local:
      break;
  }
  return const LocalPhotoSource();
}

/// Cycles through a [PhotoSource]'s photos on a timer, independent of the
/// assistant. Falls back to [LocalPhotoSource] if the configured source fails.
class SlideshowController extends ChangeNotifier {
  SlideshowController({
    PhotoSource? source,
    this._interval = const Duration(seconds: kDefaultSlideIntervalSecs),
  }) : _source = source ?? const LocalPhotoSource();

  PhotoSource _source;
  Duration _interval;

  /// Optional content filter (issue #237). When set, each resolved photo is passed to
  /// it before being shown; a `false` verdict skips the photo and advances. The app
  /// layer sets this (it owns the Core client); `null` ⇒ no filtering. The hook must
  /// fail open on error (see [PhotoFilterHook]).
  PhotoFilterHook? filterHook;

  /// Time each photo stays on screen before auto-advancing. Per-device, from
  /// [AppSettings.slideIntervalSecs]; change it live with [setInterval].
  Duration get interval => _interval;

  /// Change the auto-advance cadence (Settings → Display → Photos). If the slideshow
  /// is already running, the timer restarts so the current photo gets a full new
  /// interval. No-op when unchanged (so settings applies don't reset the cadence).
  void setInterval(Duration interval) {
    if (interval == _interval || interval <= Duration.zero) return;
    _interval = interval;
    if (_timer != null && !_disposed) _restartTimer();
  }

  List<PhotoItem> _photos = const [];
  int _index = 0;
  Timer? _timer;
  bool _disposed = false;

  /// The ready-to-show item for [_index] (a lazy item, resolved).
  PhotoItem? _shown;

  /// Bumped on every navigation / list change so a slow link lookup can't land
  /// after a newer one.
  int _nav = 0;

  /// The index a lazy photo is being fetched for, so a swipe during the fetch moves
  /// on from there. After an advance gives up, the last photo it tried, so the next
  /// advance carries on past the failures instead of retrying the same ones.
  int? _pending;

  /// The next lazy photo's link, fetched while the current one is on screen.
  ({PhotoItem item, Future<PhotoItem> photo, DateTime at})? _prefetch;

  /// A prefetched link older than this is fetched again (paused slideshows,
  /// long intervals) — links last hours, so this keeps well clear.
  static const Duration _kPrefetchMaxAge = Duration(minutes: 20);

  /// Photos tried in a row before giving up on an advance (deleted file, offline);
  /// the photo on screen then simply stays.
  static const int _kMaxLookupAttempts = 3;

  List<PhotoItem> get photos => _photos;

  /// Whether the list came from the source itself, not the gradient fallback.
  bool get showingSourcePhotos => _fromSource;
  bool _fromSource = false;

  /// The slide currently on screen (lazy photos already resolved), or null before
  /// the first photo is ready.
  PhotoItem? get current => _shown;

  int get index => _index;

  /// Load photos and begin cycling. Falls back to local ambient gradients if the
  /// configured source throws (offline / not authorized).
  Future<void> start() async {
    _started = true;
    await _reload();
    _restartTimer();
  }

  bool _started = false;
  bool _paused = false;

  /// Whether auto-advance is paused ([setPaused]).
  bool get paused => _paused;

  /// Pause (or resume) auto-advance while the photos can't be seen — the clock face idle
  /// screen or a sleep-hours face (issue #211) — so the device doesn't download and
  /// decode photos nobody sees. Resuming gives the current photo a full interval. A
  /// no-op when unchanged.
  void setPaused(bool paused) {
    if (paused == _paused || _disposed) return;
    _paused = paused;
    if (paused) {
      _timer?.cancel();
      _timer = null;
    } else if (_started) {
      _restartTimer();
    }
  }

  void _restartTimer() {
    _timer?.cancel();
    _timer = null;
    if (_paused) return;
    _timer = Timer.periodic(_interval, (_) => next());
  }

  /// Swap the source (e.g. after linking a Google account in settings) and reload.
  ///
  /// [keepCurrent] is for the periodic refresh of the same source (fresh tokens +
  /// a fresh random sample): the photo on screen stays put and the slideshow carries
  /// on into the new list instead of starting over, and a failed refresh keeps the
  /// current list rather than dropping to gradients.
  ///
  /// Returns whether [source] itself supplied the photos — false when it failed or
  /// was empty (gradients, or the kept list, are showing instead), so a caller can
  /// retry soon rather than treat the source as freshly listed.
  Future<bool> setSource(PhotoSource source, {bool keepCurrent = false}) async {
    _source = source;
    if (!keepCurrent) _index = 0;
    return _reload(keepCurrent: keepCurrent);
  }

  Future<bool> _reload({bool keepCurrent = false}) async {
    final keep = keepCurrent && (_shown?.isPhoto ?? false);
    List<PhotoItem> loaded;
    var fromSource = true;
    try {
      loaded = await _source.loadPhotos();
    } catch (_) {
      loaded = const [];
    }
    if (loaded.isEmpty) {
      if (keep) return false;
      fromSource = false;
      loaded = await const LocalPhotoSource().loadPhotos();
    }
    // The gradient fallback is a source of its own, but never "listed photos".
    if (_source is LocalPhotoSource) fromSource = false;
    if (_disposed) return false;
    _fromSource = fromSource;
    _nav++;
    _pending = null;
    if (keep && loaded.first.isPhoto) {
      // Lead the new list with the photo on screen so nothing visibly changes;
      // the next advance moves into the fresh sample.
      final showing = _photos[_index];
      _photos = [showing, ...loaded.where((p) => !p.samePhotoAs(showing))];
      _index = 0;
      _prefetchNext();
      notifyListeners();
    } else {
      _photos = loaded;
      if (_index >= _photos.length) _index = 0;
      _goTo(_index, 1);
    }
    return fromSource;
  }

  /// Advance to the next slide (wraps around). [userInitiated] (e.g. a swipe) resets
  /// the auto-advance timer so it waits a full interval after manual navigation.
  void next({bool userInitiated = false}) => _step(1, userInitiated);

  /// Go back to the previous slide (wraps around). See [next] re [userInitiated].
  void previous({bool userInitiated = false}) => _step(-1, userInitiated);

  void _step(int delta, bool userInitiated) {
    if (_photos.isEmpty || _disposed) return;
    if (userInitiated) _restartTimer();
    final target = ((_pending ?? _index) + delta) % _photos.length;
    // A one-photo list: it's already on screen — don't re-fetch it every interval.
    if (target == _index && _pending == null && _shown != null) return;
    _goTo(target, delta);
  }

  /// Show the slide at [target]. A ready item shows at once; a lazy one shows once
  /// its link is fetched, skipping in direction [delta] past photos that fail.
  void _goTo(int target, int delta) {
    final item = _photos[target];
    if (item.resolve == null) {
      _nav++;
      _pending = null;
      _show(target, item);
    } else {
      unawaited(_resolveAndShow(target, delta));
    }
  }

  Future<void> _resolveAndShow(int target, int delta) async {
    final nav = ++_nav;
    final list = _photos;
    _pending = target;
    for (var attempt = 0; attempt < _kMaxLookupAttempts; attempt++) {
      final item = list[target];
      PhotoItem? ready;
      try {
        ready = item.resolve == null ? item : await _lookup(item);
      } catch (_) {
        ready = null;
      }
      if (_disposed || nav != _nav) return;
      // Content filter (issue #237): score the resolved photo; a reject skips it and
      // the loop advances. Fails open (shows the photo) on any hook error.
      if (ready != null && ready.isPhoto && filterHook != null) {
        bool keep;
        try {
          keep = await filterHook!(ready);
        } catch (_) {
          keep = true;
        }
        if (_disposed || nav != _nav) return;
        if (!keep) ready = null;
      }
      if (ready != null) {
        _pending = null;
        _show(target, ready);
        return;
      }
      if (attempt < _kMaxLookupAttempts - 1) {
        target = (target + delta) % list.length;
      }
    }
    // Nothing could be fetched or every photo was filtered out: the photo on screen
    // stays, and the next advance starts past the photos just tried. Restarting from
    // the shown photo would retry the same ones forever — three cached filter rejects
    // in a row froze the slideshow on one photo.
    _pending = target;
  }

  Future<PhotoItem> _lookup(PhotoItem item) {
    final p = _prefetch;
    if (p != null &&
        identical(p.item, item) &&
        DateTime.now().difference(p.at) < _kPrefetchMaxAge) {
      return p.photo;
    }
    return item.resolve!();
  }

  void _show(int index, PhotoItem item) {
    _index = index;
    _shown = item;
    _prefetchNext();
    notifyListeners();
  }

  /// Start fetching the next lazy photo's link now, so advancing doesn't wait.
  void _prefetchNext() {
    _prefetch = null;
    if (_photos.length < 2) return;
    final item = _photos[(_index + 1) % _photos.length];
    if (item.resolve == null) return;
    // Errors surface when (if) the advance awaits it; don't report them here.
    final photo = item.resolve!()..ignore();
    _prefetch = (item: item, photo: photo, at: DateTime.now());
  }

  @override
  void dispose() {
    _disposed = true;
    _timer?.cancel();
    super.dispose();
  }
}
