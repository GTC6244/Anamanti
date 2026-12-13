import 'dart:convert';
import 'dart:math';

import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';

import 'package:anamanti_display/src/slideshow/ambient_photos.dart'
    show AmbientApiException;
import 'package:anamanti_display/src/slideshow/drive_photos.dart';

const _endpoint = 'https://drive.example/v3/files';

void main() {
  test(
    'lists ids only; each photo fetches a resized thumbnailLink with the live '
    'token, falling back to alt=media',
    () async {
      final lookups = <String>[];
      final mock = MockClient((req) async {
        if (!req.url.queryParameters.containsKey('q')) {
          // Per-photo lookup: GET files/{id}?fields=thumbnailLink.
          lookups.add(req.headers['Authorization']!);
          expect(req.url.queryParameters['fields'], 'thumbnailLink');
          final id = req.url.pathSegments.last;
          return http.Response(
            jsonEncode({
              if (id == 'a1')
                'thumbnailLink': 'https://lh3.googleusercontent.com/x=s220',
            }),
            200,
          );
        }
        final q = req.url.queryParameters['q']!;
        expect(req.headers['Authorization'], 'Bearer TOKEN');
        expect(q, contains("mimeType contains 'image/'"));
        expect(
          req.url.queryParameters['fields'],
          'nextPageToken,files(id,name)',
        );
        // Both folders arrive in one batched `'a' in parents or 'b' in parents`.
        return http.Response(
          jsonEncode({
            'files': [
              if (q.contains("'folderA'")) {'id': 'a1', 'name': 'one.jpg'},
              if (q.contains("'folderB'")) {'id': 'b1', 'name': 'two.png'},
            ],
          }),
          200,
        );
      });

      var token = 'TOKEN';
      final items = await listDrivePhotos(
        accessToken: 'TOKEN',
        folderIds: const ['folderA', 'folderB'],
        httpClient: mock,
        filesEndpoint: _endpoint,
        maxDepth: 0, // image listing only; subfolders are covered below
        maxDimension: 1600,
        currentToken: () => token,
      );

      expect(items, hasLength(2));
      expect(
        items.every((i) => i.imageUrl == null && i.resolve != null),
        isTrue,
      );
      expect(lookups, isEmpty); // no per-photo calls until shown

      token = 'FRESH'; // re-minted after the listing
      final one = await items.firstWhere((i) => i.id == 'a1').resolve!();
      final two = await items.firstWhere((i) => i.id == 'b1').resolve!();
      expect(one.imageUrl, 'https://lh3.googleusercontent.com/x=s1600');
      expect(one.headers, {'Authorization': 'Bearer FRESH'});
      expect(one.caption, 'one.jpg');
      expect(
        two.imageUrl,
        '$_endpoint/b1?alt=media',
      ); // no thumbnail → fallback
      expect(lookups, ['Bearer FRESH', 'Bearer FRESH']);
    },
  );

  test('driveSampleSize covers one re-list window at the photo interval', () {
    // 6 h at 10 s = 2160 photos, no repeats before the next re-list.
    expect(driveSampleSize(const Duration(seconds: 10)), 2160);
    expect(driveSampleSize(const Duration(seconds: 7)), 3086); // rounds up
    // Never below the default sample (long intervals still allow swiping around).
    expect(driveSampleSize(const Duration(minutes: 10)), kDriveMaxPhotos);
    // The fastest allowed interval (3 s) is exactly the cap.
    expect(driveSampleSize(const Duration(seconds: 3)), kDriveMaxSample);
    expect(driveSampleSize(const Duration(seconds: 1)), kDriveMaxSample);
    expect(driveSampleSize(Duration.zero), kDriveMaxPhotos);
  });

  test('driveRelistDue: every 6 h, and at once after a failed listing', () {
    final t0 = DateTime(2026, 12, 13, 8);
    expect(driveRelistDue(listedAt: null, now: t0), isTrue);
    expect(
      driveRelistDue(listedAt: t0, now: t0.add(const Duration(minutes: 30))),
      isFalse,
    );
    expect(
      driveRelistDue(listedAt: t0, now: t0.add(const Duration(hours: 5))),
      isFalse,
    );
    // The 12th 30-minute tick lands a hair under 6 h — still due.
    expect(
      driveRelistDue(
        listedAt: t0,
        now: t0.add(const Duration(hours: 6) - const Duration(seconds: 2)),
      ),
      isTrue,
    );
  });

  test('fetchDrivePhoto throws on a non-200 or with no token', () async {
    final mock = MockClient((req) async => http.Response('gone', 404));
    expect(
      fetchDrivePhoto(
        id: 'x',
        accessToken: 'T',
        httpClient: mock,
        filesEndpoint: _endpoint,
      ),
      throwsA(isA<AmbientApiException>()),
    );
    expect(
      fetchDrivePhoto(
        id: 'x',
        accessToken: '',
        httpClient: mock,
        filesEndpoint: _endpoint,
      ),
      throwsA(isA<AmbientApiException>()),
    );
  });

  test('follows pagination via nextPageToken', () async {
    var calls = 0;
    final mock = MockClient((req) async {
      calls++;
      final page = req.url.queryParameters['pageToken'];
      if (page == null) {
        return http.Response(
          jsonEncode({
            'nextPageToken': 'P2',
            'files': [
              {'id': 'p1', 'name': '1.jpg'},
            ],
          }),
          200,
        );
      }
      expect(page, 'P2');
      return http.Response(
        jsonEncode({
          'files': [
            {'id': 'p2', 'name': '2.jpg'},
          ],
        }),
        200,
      );
    });

    final items = await listDrivePhotos(
      accessToken: 'TOKEN',
      folderIds: const ['f'],
      httpClient: mock,
      filesEndpoint: _endpoint,
      maxDepth: 0,
    );
    expect(calls, 2);
    expect(items.map((i) => i.id), unorderedEquals(['p1', 'p2']));
  });

  test('skips blank folder ids', () async {
    var calls = 0;
    final mock = MockClient((req) async {
      calls++;
      return http.Response(jsonEncode({'files': []}), 200);
    });
    final items = await listDrivePhotos(
      accessToken: 'TOKEN',
      folderIds: const ['', '   '],
      httpClient: mock,
      filesEndpoint: _endpoint,
    );
    expect(calls, 0);
    expect(items, isEmpty);
  });

  test('throws AmbientApiException on a non-200', () async {
    final mock = MockClient((req) async => http.Response('unauthorized', 401));
    expect(
      listDrivePhotos(
        accessToken: 'TOKEN',
        folderIds: const ['f'],
        httpClient: mock,
        filesEndpoint: _endpoint,
      ),
      throwsA(isA<AmbientApiException>()),
    );
  });

  group('subfolders', () {
    // A fake Drive tree: folder id → child folder ids; every folder holds one
    // image named after it.
    MockClient driveTree(
      Map<String, List<String>> children, {
      List<String>? queries,
    }) {
      return MockClient((req) async {
        final q = req.url.queryParameters['q']!;
        queries?.add(q);
        final parents = RegExp(
          r"'([^']+)' in parents",
        ).allMatches(q).map((m) => m.group(1)!);
        final isFolderQuery = q.contains('vnd.google-apps.folder');
        return http.Response(
          jsonEncode({
            'files': [
              for (final p in parents)
                if (isFolderQuery)
                  for (final c in children[p] ?? const <String>[]) {'id': c}
                else
                  {'id': 'img-$p', 'name': '$p.jpg'},
            ],
          }),
          200,
        );
      });
    }

    test('finds images up to three levels below the chosen folder', () async {
      final items = await listDrivePhotos(
        accessToken: 'TOKEN',
        folderIds: const ['root'],
        httpClient: driveTree({
          'root': ['l1'],
          'l1': ['l2'],
          'l2': ['l3'],
          'l3': ['l4'],
        }),
        filesEndpoint: _endpoint,
      );
      expect(
        items.map((i) => i.caption),
        unorderedEquals(['root.jpg', 'l1.jpg', 'l2.jpg', 'l3.jpg']),
      );
    });

    test('a folder reachable twice is searched once', () async {
      final items = await listDrivePhotos(
        accessToken: 'TOKEN',
        folderIds: const ['a', 'b'],
        httpClient: driveTree({
          'a': ['shared'],
          'b': ['shared'],
        }),
        filesEndpoint: _endpoint,
      );
      expect(
        items.map((i) => i.caption),
        unorderedEquals(['a.jpg', 'b.jpg', 'shared.jpg']),
      );
    });

    test(
      'thousands of folders are capped and batched into few requests',
      () async {
        final queries = <String>[];
        final items = await listDrivePhotos(
          accessToken: 'TOKEN',
          folderIds: const ['root'],
          httpClient: driveTree({
            'root': [for (var i = 0; i < 5000; i++) 'sub$i'],
          }, queries: queries),
          filesEndpoint: _endpoint,
          maxFolders: 300,
          maxPhotos: 1000,
        );
        // root + 299 subfolders; one folder query for root, then 300 / 40 = 8
        // batched image queries (no further folder levels once the cap is hit).
        expect(items, hasLength(300));
        expect(queries, hasLength(1 + 8));
      },
    );

    test('maxScanned stops the image scan early (quick first listing)', () async {
      final queries = <String>[];
      var found = 0;
      final items = await listDrivePhotos(
        accessToken: 'TOKEN',
        folderIds: const ['root'],
        httpClient: driveTree({
          'root': [for (var i = 0; i < 200; i++) 'sub$i'],
        }, queries: queries),
        filesEndpoint: _endpoint,
        maxScanned: 30,
        onCounted: (n) => found = n,
      );
      expect(found, 30);
      expect(items, hasLength(30));
      // 1 folder query + only the first batch of 40 parents (30 images), not all 6.
      expect(
        queries.where((q) => q.contains("contains 'image/'")),
        hasLength(1),
      );
    });

    test('returns a random sample of maxPhotos from the whole library', () async {
      final tree = driveTree({
        'root': [for (var i = 0; i < 50; i++) 'sub$i'],
      });
      Future<List<String?>> sample(
        int seed, {
        void Function(int)? onCounted,
      }) async => (await listDrivePhotos(
        accessToken: 'TOKEN',
        folderIds: const ['root'],
        httpClient: tree,
        filesEndpoint: _endpoint,
        maxPhotos: 10,
        random: Random(seed),
        onCounted: onCounted,
      )).map((i) => i.caption).toList();

      var found = 0;
      final a = await sample(1, onCounted: (n) => found = n);
      expect(a, hasLength(10));
      expect(a.toSet(), hasLength(10)); // no repeats
      expect(found, 51); // every image was scanned, not just the first 10
      // Not simply the first 10 listed, and a different draw gives a different set.
      expect(
        a.toSet(),
        isNot(equals({'root.jpg', for (var i = 0; i < 9; i++) 'sub$i.jpg'})),
      );
      expect((await sample(2)).toSet(), isNot(equals(a.toSet())));
    });
  });

  test(
    'listDriveFolders returns folders (owned + shared) for the picker',
    () async {
      final mock = MockClient((req) async {
        expect(
          req.url.queryParameters['q'],
          contains("mimeType = 'application/vnd.google-apps.folder'"),
        );
        return http.Response(
          jsonEncode({
            'files': [
              {
                'id': 'own1',
                'name': 'Family',
                'ownedByMe': true,
                'shared': false,
              },
              {
                'id': 'shr1',
                'name': 'Trip',
                'ownedByMe': false,
                'shared': true,
              },
            ],
          }),
          200,
        );
      });
      final folders = await listDriveFolders(
        accessToken: 'TOKEN',
        httpClient: mock,
        filesEndpoint: _endpoint,
      );
      expect(folders.map((f) => f.id), ['own1', 'shr1']);
      expect(folders.first.name, 'Family');
      expect(folders.first.shared, isFalse);
      expect(folders.last.shared, isTrue);
    },
  );
}
