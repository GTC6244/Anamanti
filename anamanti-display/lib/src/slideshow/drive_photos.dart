// Google Drive image listing for the photo slideshow (interim source while the
// Google Photos Ambient API is partner-gated).
//
// Walks every image in the configured Drive folder IDs (and their subfolders, a
// few levels deep) and keeps a random sample of them as *lazy* [PhotoItem]s — just
// the file id + name. Thumbnail links and access tokens expire within hours, so
// the listing is only re-read every [kDriveRelistInterval]; each photo's
// screen-sized thumbnail link (or `?alt=media` fallback) is fetched with the live
// token just before it is shown ([fetchDrivePhoto]). Nothing is stored on the
// device; each photo downloads when it comes on screen. Works for folders the
// linked account owns *and* folders shared into it ("Shared with me"):
// `corpora=user` covers both. Needs the
// `drive.readonly` scope, which can only be granted via off-device (Mac) consent —
// the device just refreshes the resulting token.
//
// Matches the [DrivePhotoLister] typedef; networking is injectable for offline
// unit tests.

import 'dart:convert';
import 'dart:math';

import 'package:http/http.dart' as http;

import 'package:anamanti_display/src/slideshow/ambient_photos.dart'
    show AmbientApiException;
import 'package:anamanti_display/src/slideshow/photo_source.dart';

const String _kDriveFilesEndpoint = 'https://www.googleapis.com/drive/v3/files';

/// A Drive folder the user can choose from in the settings picker.
class DriveFolder {
  const DriveFolder({
    required this.id,
    required this.name,
    this.shared = false,
  });
  final String id;
  final String name;

  /// True if the folder is shared with the user (not owned by them).
  final bool shared;
}

/// List the account's Drive folders (owned + "Shared with me") so the user can pick
/// which to show, without hunting for folder IDs. Needs `drive.readonly`. Throws
/// [AmbientApiException] on an HTTP error.
Future<List<DriveFolder>> listDriveFolders({
  required String accessToken,
  http.Client? httpClient,
  String filesEndpoint = _kDriveFilesEndpoint,
  int maxFolders = 500,
}) async {
  final client = httpClient ?? http.Client();
  final authHeader = <String, String>{'Authorization': 'Bearer $accessToken'};
  final folders = <DriveFolder>[];
  try {
    String? pageToken;
    do {
      final params = <String, String>{
        'q':
            "mimeType = 'application/vnd.google-apps.folder' and trashed = false",
        'fields': 'nextPageToken,files(id,name,shared,ownedByMe)',
        'pageSize': '100',
        'orderBy': 'name',
        'corpora': 'user',
        'supportsAllDrives': 'true',
        'includeItemsFromAllDrives': 'true',
      };
      if (pageToken != null) params['pageToken'] = pageToken;
      final uri = Uri.parse(filesEndpoint).replace(queryParameters: params);
      final http.Response resp;
      try {
        resp = await client.get(uri, headers: authHeader);
      } catch (e) {
        throw AmbientApiException('Could not reach Google Drive: $e');
      }
      if (resp.statusCode != 200) {
        throw AmbientApiException(
          'Drive folder list failed (${resp.statusCode}).',
        );
      }
      final json = jsonDecode(resp.body);
      final files = (json is Map && json['files'] is List)
          ? json['files'] as List
          : const [];
      for (final f in files) {
        if (f is! Map) continue;
        final id = f['id'] as String?;
        if (id == null) continue;
        folders.add(
          DriveFolder(
            id: id,
            name: (f['name'] as String?) ?? id,
            shared: f['ownedByMe'] == false || f['shared'] == true,
          ),
        );
        if (folders.length >= maxFolders) return folders;
      }
      pageToken = (json is Map ? json['nextPageToken'] : null) as String?;
    } while (pageToken != null);
  } finally {
    if (httpClient == null) client.close();
  }
  return folders;
}

/// How many folder ids go into one `files.list` query
/// (`'a' in parents or 'b' in parents …`). Batching keeps a deep tree to a handful
/// of requests while the query string stays far below URL length limits.
const int _kParentsPerQuery = 40;

/// Subfolder levels searched below each chosen folder.
const int kDriveMaxDepth = 3;

/// Default (and smallest) size of the random sample returned — the slideshow holds
/// the whole list. Each re-list draws a new sample, so over time every photo in the
/// folders comes up. See [driveSampleSize].
const int kDriveMaxPhotos = 500;

/// Largest sample: one [kDriveRelistInterval] window at the fastest photo interval
/// (3 s). Sampled items are only a file id + name, so this is ~2 MB at most.
const int kDriveMaxSample = 7200;

/// How often the slideshow re-reads the Drive folder listing (a fresh random
/// sample). Links are fetched per photo, so only the 30-minute token refresh has to
/// run in between.
const Duration kDriveRelistInterval = Duration(hours: 6);

/// Whether a Drive listing made at [listedAt] is due to be re-read at [now]. Null
/// [listedAt] — never listed, or the last attempt failed — is always due, so a
/// display that booted offline recovers on the next 30-minute tick, not in 6 h.
/// A minute's slack lets the 12th 30-minute tick count as 6 h.
bool driveRelistDue({required DateTime? listedAt, required DateTime now}) =>
    listedAt == null ||
    now.difference(listedAt) >=
        kDriveRelistInterval - const Duration(minutes: 1);

/// Images scanned by a quick first listing ([listDrivePhotos]' `maxScanned`): one
/// page, so a display with nothing to show yet gets photos in a request or two
/// while the full scan of a large library follows.
const int kDriveQuickScan = 1000;

/// How many photos to sample so a display changing photo every [slideInterval]
/// shows no repeats before the next re-list: one [kDriveRelistInterval] window's
/// worth (2,160 at the default 10 s), clamped to [kDriveMaxPhotos, kDriveMaxSample].
int driveSampleSize(Duration slideInterval) {
  if (slideInterval <= Duration.zero) return kDriveMaxPhotos;
  final perWindow =
      (kDriveRelistInterval.inMicroseconds / slideInterval.inMicroseconds)
          .ceil();
  return perWindow.clamp(kDriveMaxPhotos, kDriveMaxSample);
}

/// List images across [folderIds] — and their subfolders, up to [maxDepth] levels
/// below each chosen folder — as lazy slideshow [PhotoItem]s: a uniformly random
/// sample of at most [maxPhotos] of every image found, in random order. Each item
/// fetches its link via [fetchDrivePhoto] with [currentToken] (default: the listing's
/// [accessToken]). Bounded for huge trees: at most [maxFolders] folders are searched
/// (the chosen ones first, then shallower before deeper). [onCounted] receives how
/// many images were found in total. [maxScanned] stops the image scan early (a
/// quick first listing, sampled from the first images Drive returns rather than
/// the whole library). Throws [AmbientApiException] on an HTTP error
/// (e.g. an expired/invalid token) so the slideshow controller falls back to local
/// gradients.
Future<List<PhotoItem>> listDrivePhotos({
  required String accessToken,
  required List<String> folderIds,
  http.Client? httpClient,
  String filesEndpoint = _kDriveFilesEndpoint,
  int maxDepth = kDriveMaxDepth,
  int maxFolders = 300,
  int maxPhotos = kDriveMaxPhotos,
  int maxDimension = 1600,
  Random? random,
  void Function(int found)? onCounted,
  String Function()? currentToken,
  int? maxScanned,
}) async {
  final tokenNow = currentToken ?? () => accessToken;
  final client = httpClient ?? http.Client();
  final authHeader = <String, String>{'Authorization': 'Bearer $accessToken'};
  final sample = ReservoirSampler<PhotoItem>(maxPhotos, random: random);
  try {
    // Breadth-first: the chosen folders, then each level of subfolders. `seen`
    // also guards against a folder reachable by two paths (multi-parent files).
    final folders = <String>[];
    final seen = <String>{};
    for (final rawId in folderIds) {
      final id = rawId.trim();
      if (id.isNotEmpty && folders.length < maxFolders && seen.add(id)) {
        folders.add(id);
      }
    }
    var frontier = List<String>.of(folders);
    for (
      var depth = 0;
      depth < maxDepth && frontier.isNotEmpty && folders.length < maxFolders;
      depth++
    ) {
      final next = <String>[];
      await _listChildren(
        client,
        filesEndpoint,
        authHeader,
        parents: frontier,
        filter: "mimeType = 'application/vnd.google-apps.folder'",
        fields: 'files(id)',
        onFile: (f) {
          final id = f['id'] as String?;
          if (id != null && seen.add(id)) {
            folders.add(id);
            next.add(id);
          }
          return folders.length < maxFolders;
        },
      );
      frontier = next;
    }

    await _listChildren(
      client,
      filesEndpoint,
      authHeader,
      parents: folders,
      filter: "mimeType contains 'image/'",
      fields: 'files(id,name)',
      onFile: (f) {
        final id = f['id'] as String?;
        if (id == null) return true;
        final name = f['name'] as String?;
        sample.add(
          PhotoItem.lazy(
            () => fetchDrivePhoto(
              id: id,
              accessToken: tokenNow(),
              caption: name,
              httpClient: httpClient,
              filesEndpoint: filesEndpoint,
              maxDimension: maxDimension,
            ),
            id: id,
            caption: name,
          ),
        );
        return maxScanned == null || sample.seen < maxScanned;
      },
    );
  } finally {
    if (httpClient == null) client.close();
  }
  onCounted?.call(sample.seen);
  return sample.shuffled();
}

/// Fetch a ready-to-show [PhotoItem] for one Drive image: its thumbnail link,
/// resized to [maxDimension], with the bearer header. Called just before the photo
/// is shown, as thumbnail links only last hours. Throws [AmbientApiException] on
/// an HTTP error (e.g. the file was deleted) or with no token.
Future<PhotoItem> fetchDrivePhoto({
  required String id,
  required String accessToken,
  String? caption,
  http.Client? httpClient,
  String filesEndpoint = _kDriveFilesEndpoint,
  int maxDimension = 1600,
}) async {
  if (accessToken.isEmpty) {
    throw AmbientApiException('Google Drive not linked.');
  }
  final client = httpClient ?? http.Client();
  final authHeader = <String, String>{'Authorization': 'Bearer $accessToken'};
  try {
    final uri = Uri.parse('$filesEndpoint/$id').replace(
      queryParameters: {'fields': 'thumbnailLink', 'supportsAllDrives': 'true'},
    );
    final http.Response resp;
    try {
      resp = await client.get(uri, headers: authHeader);
    } catch (e) {
      throw AmbientApiException('Could not reach Google Drive: $e');
    }
    if (resp.statusCode != 200) {
      throw AmbientApiException(
        'Drive photo lookup failed (${resp.statusCode}) for $id.',
      );
    }
    final json = jsonDecode(resp.body);
    final thumb = json is Map ? json['thumbnailLink'] as String? : null;
    // Prefer Drive's downscaled thumbnail (sized to the screen) over the
    // full-resolution original — a 24 MP `alt=media` download is too heavy for the
    // 1 GB device (slow + can OOM the decoder). Fall back to the original only when
    // no thumbnail is available.
    return PhotoItem.network(
      thumb != null
          ? _resizedThumb(thumb, maxDimension)
          : '$filesEndpoint/$id?alt=media',
      headers: authHeader,
      caption: caption,
      id: id,
    );
  } finally {
    if (httpClient == null) client.close();
  }
}

/// Page through the non-trashed children of [parents] matching [filter], batching
/// [_kParentsPerQuery] parents per query. [onFile] returns false to stop early.
Future<void> _listChildren(
  http.Client client,
  String filesEndpoint,
  Map<String, String> authHeader, {
  required List<String> parents,
  required String filter,
  required String fields,
  required bool Function(Map<dynamic, dynamic> file) onFile,
}) async {
  for (var i = 0; i < parents.length; i += _kParentsPerQuery) {
    final batch = parents.skip(i).take(_kParentsPerQuery);
    final inParents = batch.map((id) => "'$id' in parents").join(' or ');
    String? pageToken;
    do {
      final params = <String, String>{
        'q': '($inParents) and $filter and trashed = false',
        'fields': 'nextPageToken,$fields',
        'pageSize': '1000',
        'corpora': 'user',
        'supportsAllDrives': 'true',
        'includeItemsFromAllDrives': 'true',
      };
      if (pageToken != null) params['pageToken'] = pageToken;
      final uri = Uri.parse(filesEndpoint).replace(queryParameters: params);
      final http.Response resp;
      try {
        resp = await client.get(uri, headers: authHeader);
      } catch (e) {
        throw AmbientApiException('Could not reach Google Drive: $e');
      }
      if (resp.statusCode != 200) {
        throw AmbientApiException(
          'Drive listing failed (${resp.statusCode}) for folder ${batch.first}.',
        );
      }
      final json = jsonDecode(resp.body);
      final files = (json is Map && json['files'] is List)
          ? json['files'] as List
          : const [];
      for (final f in files) {
        if (f is Map && !onFile(f)) return;
      }
      pageToken = (json is Map ? json['nextPageToken'] : null) as String?;
    } while (pageToken != null);
  }
}

/// Drive `thumbnailLink`s end with a size param (`=s220`); swap it for a
/// screen-appropriate bound so the slideshow downloads ~200 KB images, not 24 MP
/// originals.
String _resizedThumb(String thumbnailLink, int maxDimension) {
  final eq = thumbnailLink.lastIndexOf('=');
  final base = eq >= 0 ? thumbnailLink.substring(0, eq) : thumbnailLink;
  return '$base=s$maxDimension';
}
