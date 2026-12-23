import 'dart:math';

import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/settings/orchestrator_client.dart';
import 'package:anamanti_display/src/slideshow/photo_source.dart';

Future<List<PhotoItem>> _ambientLister({required String accessToken}) async {
  return [PhotoItem.network('https://photos/$accessToken')];
}

Future<List<PhotoItem>> _driveLister({
  required String accessToken,
  required List<String> folderIds,
  String Function()? currentToken,
}) async {
  return [for (final id in folderIds) PhotoItem.network('https://drive/$id')];
}

Future<List<PhotoItem>> _throwingAmbient({required String accessToken}) async {
  throw StateError('offline');
}

Future<List<PhotoItem>> _threeLister({required String accessToken}) async {
  return const [
    PhotoItem.network('a'),
    PhotoItem.network('b'),
    PhotoItem.network('c'),
  ];
}

PhotoSource _build(AppSettings s, {String? ambientToken, String? driveToken}) =>
    photoSourceFromSettings(
      s,
      ambientLister: _ambientLister,
      driveLister: _driveLister,
      ambientAccessToken: ambientToken,
      driveAccessToken: driveToken,
    );

void main() {
  group('photoSourceFromSettings — ambient', () {
    const linked = AppSettings(
      photoSource: PhotoSourceKind.ambient,
      ambientLinked: true,
      ambientRefreshToken: 'RT',
      ambientDeviceId: 'dev-1',
    );

    test('AmbientPhotoSource when linked + token', () {
      expect(_build(linked, ambientToken: 'AT'), isA<AmbientPhotoSource>());
    });
    test('local when no token', () {
      expect(_build(linked, ambientToken: null), isA<LocalPhotoSource>());
    });
    test('local when not linked', () {
      expect(
        _build(
          const AppSettings(photoSource: PhotoSourceKind.ambient),
          ambientToken: 'AT',
        ),
        isA<LocalPhotoSource>(),
      );
    });
  });

  group('photoSourceFromSettings — drive', () {
    const linked = AppSettings(
      photoSource: PhotoSourceKind.drive,
      driveLinked: true,
      driveRefreshToken: 'RT',
      driveFolderIds: ['f1', 'f2'],
    );

    test('DrivePhotoSource when linked + token + folders', () {
      expect(_build(linked, driveToken: 'AT'), isA<DrivePhotoSource>());
    });
    test('local when no folders', () {
      expect(
        _build(
          const AppSettings(
            photoSource: PhotoSourceKind.drive,
            driveLinked: true,
            driveRefreshToken: 'RT',
          ),
          driveToken: 'AT',
        ),
        isA<LocalPhotoSource>(),
      );
    });
    test('local when no token', () {
      expect(_build(linked, driveToken: null), isA<LocalPhotoSource>());
    });
  });

  test('local when photoSource is local', () {
    expect(
      _build(const AppSettings(), ambientToken: 'AT', driveToken: 'AT'),
      isA<LocalPhotoSource>(),
    );
  });

  group('sources load via injected listers', () {
    test('AmbientPhotoSource', () async {
      const src = AmbientPhotoSource(accessToken: 'AT', lister: _ambientLister);
      expect((await src.loadPhotos()).first.imageUrl, 'https://photos/AT');
    });
    test('DrivePhotoSource', () async {
      const src = DrivePhotoSource(
        accessToken: 'AT',
        folderIds: ['f1'],
        lister: _driveLister,
      );
      expect((await src.loadPhotos()).first.imageUrl, 'https://drive/f1');
    });
    test('DrivePhotoSource throws with no folders', () {
      const src = DrivePhotoSource(
        accessToken: 'AT',
        folderIds: [],
        lister: _driveLister,
      );
      expect(src.loadPhotos(), throwsStateError);
    });
  });

  test('SlideshowController next/previous wrap around the list', () async {
    final controller = SlideshowController(
      source: const AmbientPhotoSource(accessToken: 'AT', lister: _threeLister),
    );
    await controller.start();
    expect(controller.index, 0);
    controller.previous(); // wraps to last
    expect(controller.index, 2);
    controller.next(); // wraps back to 0
    expect(controller.index, 0);
    controller.next();
    expect(controller.index, 1);
    controller.dispose();
  });

  testWidgets('SlideshowController auto-advances on its interval, retimed live', (
    tester,
  ) async {
    final controller = SlideshowController(
      source: const AmbientPhotoSource(accessToken: 'AT', lister: _threeLister),
      interval: const Duration(seconds: 10),
    );
    await controller.start();
    expect(controller.interval, const Duration(seconds: 10));
    await tester.pump(const Duration(seconds: 10));
    expect(controller.index, 1);

    // Retiming restarts the timer: nothing at the old 10 s mark, advance at 30 s.
    controller.setInterval(const Duration(seconds: 30));
    expect(controller.interval, const Duration(seconds: 30));
    await tester.pump(const Duration(seconds: 10));
    expect(controller.index, 1);
    await tester.pump(const Duration(seconds: 20));
    expect(controller.index, 2);

    // Same value / non-positive are no-ops (don't reset the cadence).
    await tester.pump(const Duration(seconds: 20));
    controller.setInterval(const Duration(seconds: 30));
    controller.setInterval(Duration.zero);
    await tester.pump(const Duration(seconds: 10));
    expect(controller.index, 0); // wrapped 2 → 0 at the 30 s mark
    controller.dispose();
  });

  test(
    'SlideshowController.setInterval before start is used by start',
    () async {
      final controller = SlideshowController(
        source: const AmbientPhotoSource(
          accessToken: 'AT',
          lister: _threeLister,
        ),
      );
      expect(
        controller.interval,
        const Duration(seconds: kDefaultSlideIntervalSecs),
      );
      controller.setInterval(const Duration(seconds: 300));
      expect(controller.interval, const Duration(seconds: 300));
      controller.dispose();
    },
  );

  group('SlideshowController.setSource keepCurrent (periodic refresh)', () {
    Future<List<PhotoItem>> fresh({required String accessToken}) async =>
        const [PhotoItem.network('x'), PhotoItem.network('b')];

    test(
      'keeps the photo on screen and carries on into the new list',
      () async {
        final controller = SlideshowController(
          source: const AmbientPhotoSource(
            accessToken: 'AT',
            lister: _threeLister,
          ),
        );
        await controller.start();
        controller.next(); // on 'b'
        await controller.setSource(
          AmbientPhotoSource(accessToken: 'AT2', lister: fresh),
          keepCurrent: true,
        );
        expect(controller.current?.imageUrl, 'b'); // unchanged on screen
        expect(controller.photos.map((p) => p.imageUrl), ['b', 'x']); // no dup
        controller.next();
        expect(controller.current?.imageUrl, 'x');
        controller.dispose();
      },
    );

    test('a failed refresh keeps the current photos, not gradients', () async {
      final controller = SlideshowController(
        source: const AmbientPhotoSource(
          accessToken: 'AT',
          lister: _threeLister,
        ),
      );
      await controller.start();
      controller.next();
      await controller.setSource(
        const AmbientPhotoSource(accessToken: 'AT', lister: _throwingAmbient),
        keepCurrent: true,
      );
      expect(controller.photos.map((p) => p.imageUrl), ['a', 'b', 'c']);
      expect(controller.current?.imageUrl, 'b');
      controller.dispose();
    });

    test('reports whether the source itself supplied the photos', () async {
      final controller = SlideshowController();
      expect(
        await controller.setSource(
          const AmbientPhotoSource(accessToken: 'AT', lister: _threeLister),
        ),
        isTrue,
      );
      expect(controller.showingSourcePhotos, isTrue);
      // A failed refresh that keeps the current photos still reports failure, so
      // the caller retries soon.
      expect(
        await controller.setSource(
          const AmbientPhotoSource(accessToken: 'AT', lister: _throwingAmbient),
          keepCurrent: true,
        ),
        isFalse,
      );
      // Failing outright → gradients, and not source photos.
      expect(
        await controller.setSource(
          const AmbientPhotoSource(accessToken: 'AT', lister: _throwingAmbient),
        ),
        isFalse,
      );
      expect(controller.showingSourcePhotos, isFalse);
      expect(controller.current?.imageUrl, isNull);
      // The gradient source itself never counts as listed photos.
      expect(await controller.setSource(const LocalPhotoSource()), isFalse);
      controller.dispose();
    });

    test('without keepCurrent a new source starts from the top', () async {
      final controller = SlideshowController(
        source: const AmbientPhotoSource(
          accessToken: 'AT',
          lister: _threeLister,
        ),
      );
      await controller.start();
      controller.next();
      await controller.setSource(
        AmbientPhotoSource(accessToken: 'AT2', lister: fresh),
      );
      expect(controller.current?.imageUrl, 'x');
      controller.dispose();
    });
  });

  group('SlideshowController with lazy photos (Drive)', () {
    // A lazy photo whose link lookup is counted, and can be made to fail.
    late List<String> lookups;
    late Set<String> broken;
    PhotoItem lazy(String id) => PhotoItem.lazy(() async {
      lookups.add(id);
      if (broken.contains(id)) throw StateError('deleted');
      return PhotoItem.network('https://thumb/$id', id: id);
    }, id: id);

    setUp(() {
      lookups = [];
      broken = {};
    });

    Future<List<PhotoItem>> lazyLister({required String accessToken}) async => [
      lazy('a'),
      lazy('b'),
      lazy('c'),
    ];

    test('fetches the link before showing, and prefetches the next', () async {
      final controller = SlideshowController(
        source: AmbientPhotoSource(accessToken: 'AT', lister: lazyLister),
      );
      await controller.start();
      await pumpEventQueue();
      expect(controller.current?.imageUrl, 'https://thumb/a');
      expect(lookups, ['a', 'b']); // 'b' prefetched while 'a' is on screen

      controller.next();
      await pumpEventQueue();
      expect(controller.current?.imageUrl, 'https://thumb/b');
      expect(lookups, ['a', 'b', 'c']); // 'b' reused the prefetch
      controller.dispose();
    });

    test('skips a photo whose lookup fails', () async {
      broken = {'b'};
      final controller = SlideshowController(
        source: AmbientPhotoSource(accessToken: 'AT', lister: lazyLister),
      );
      await controller.start();
      await pumpEventQueue();
      controller.next();
      await pumpEventQueue();
      expect(controller.current?.imageUrl, 'https://thumb/c');
      expect(controller.index, 2);
      controller.dispose();
    });

    test('stays on the current photo when every lookup fails', () async {
      final controller = SlideshowController(
        source: AmbientPhotoSource(accessToken: 'AT', lister: lazyLister),
      );
      await controller.start();
      await pumpEventQueue();
      broken = {'a', 'b', 'c'};
      controller.next(); // 'b' prefetch succeeded earlier — break it too
      await pumpEventQueue();
      // The prefetched 'b' link was fetched before it broke, so it shows; after
      // that, nothing more can be fetched and 'b' stays.
      expect(controller.current?.imageUrl, 'https://thumb/b');
      controller.next();
      await pumpEventQueue();
      expect(controller.current?.imageUrl, 'https://thumb/b');
      controller.dispose();
    });

    test(
      'filterHook reject skips to the next accepted photo (issue #237)',
      () async {
        final controller = SlideshowController(
          source: AmbientPhotoSource(accessToken: 'AT', lister: lazyLister),
        );
        // Reject 'a', accept the rest. Fail open on any hook throw.
        controller.filterHook = (item) async => item.id != 'a';
        await controller.start();
        await pumpEventQueue();
        // 'a' resolved then was rejected → advanced to 'b'.
        expect(controller.current?.imageUrl, 'https://thumb/b');
        controller.dispose();
      },
    );

    test(
      'after three rejects in a row the next advance moves past them, not back '
      'onto them',
      () async {
        Future<List<PhotoItem>> five({required String accessToken}) async => [
          for (final id in ['a', 'b', 'c', 'd', 'e']) lazy(id),
        ];
        final controller = SlideshowController(
          source: AmbientPhotoSource(accessToken: 'AT', lister: five),
        );
        final scored = <String>[];
        controller.filterHook = (item) async {
          scored.add(item.id!);
          return !{'b', 'c', 'd'}.contains(item.id);
        };
        await controller.start();
        await pumpEventQueue();
        expect(controller.current?.imageUrl, 'https://thumb/a');

        // b, c, d all rejected: the attempt cap is hit and 'a' stays up.
        controller.next();
        await pumpEventQueue();
        expect(controller.current?.imageUrl, 'https://thumb/a');

        // The next tick must try 'e', not b, c, d again (which froze the slideshow).
        scored.clear();
        controller.next();
        await pumpEventQueue();
        expect(scored, ['e']);
        expect(controller.current?.imageUrl, 'https://thumb/e');
        controller.dispose();
      },
    );

    test('filterHook fails open when it throws (issue #237)', () async {
      final controller = SlideshowController(
        source: AmbientPhotoSource(accessToken: 'AT', lister: lazyLister),
      );
      controller.filterHook = (item) async => throw StateError('core offline');
      await controller.start();
      await pumpEventQueue();
      // A throwing hook must not hide the photo.
      expect(controller.current?.imageUrl, 'https://thumb/a');
      controller.dispose();
    });

    test('a one-photo list is not re-fetched every interval', () async {
      Future<List<PhotoItem>> one({required String accessToken}) async => [
        lazy('solo'),
      ];
      final controller = SlideshowController(
        source: AmbientPhotoSource(accessToken: 'AT', lister: one),
      );
      await controller.start();
      await pumpEventQueue();
      final shown = controller.current;
      controller.next();
      controller.next();
      await pumpEventQueue();
      expect(identical(controller.current, shown), isTrue);
      expect(lookups, ['solo']);
      controller.dispose();
    });

    test('a refresh keeps the lazy photo on screen without a lookup', () async {
      final controller = SlideshowController(
        source: AmbientPhotoSource(accessToken: 'AT', lister: lazyLister),
      );
      await controller.start();
      await pumpEventQueue();
      final shown = controller.current;
      Future<List<PhotoItem>> fresh({required String accessToken}) async => [
        lazy('x'),
        lazy('a'),
      ];
      await controller.setSource(
        AmbientPhotoSource(accessToken: 'AT', lister: fresh),
        keepCurrent: true,
      );
      expect(identical(controller.current, shown), isTrue);
      expect(controller.photos.map((p) => p.id), ['a', 'x']); // 'a' not twice
      controller.dispose();
    });
  });

  test('ReservoirSampler keeps a uniform sample of at most capacity', () {
    final counts = List<int>.filled(20, 0);
    final rnd = Random(7);
    for (var run = 0; run < 2000; run++) {
      final s = ReservoirSampler<int>(5, random: rnd);
      for (var i = 0; i < 20; i++) {
        s.add(i);
      }
      final picked = s.shuffled();
      expect(picked, hasLength(5));
      expect(s.seen, 20);
      for (final i in picked) {
        counts[i]++;
      }
    }
    // Each of the 20 should be picked ~2000 * 5/20 = 500 times — late items as
    // often as early ones.
    for (final c in counts) {
      expect(c, inInclusiveRange(400, 600));
    }
  });

  test(
    'SlideshowController falls back to local gradients when source throws',
    () async {
      const src = AmbientPhotoSource(
        accessToken: 'AT',
        lister: _throwingAmbient,
      );
      final controller = SlideshowController(source: src);
      await controller.start();
      expect(controller.photos, isNotEmpty);
      expect(controller.current?.imageUrl, isNull);
      controller.dispose();
    },
  );

  group('AppSettings persistence', () {
    test('round-trips ambient + drive fields', () {
      const s = AppSettings(
        photoSource: PhotoSourceKind.drive,
        ambientRefreshToken: 'a-rt',
        ambientDeviceId: 'dev-42',
        ambientLinked: true,
        driveRefreshToken: 'd-rt',
        driveFolderIds: ['abc', 'def'],
        driveFoldersLocal: true,
        driveLinked: true,
      );
      expect(AppSettings.fromJson(s.toJson()), s);
    });

    test('tolerates missing fields', () {
      final r = AppSettings.fromJson({'photoSource': 'drive'});
      expect(r.photoSource, PhotoSourceKind.drive);
      expect(r.driveFolderIds, isEmpty);
      expect(r.driveFoldersLocal, isFalse);
      expect(r.ambientLinked, isFalse);
      expect(r.driveLinked, isFalse);
    });
  });

  group('DriveTokenView.applyTo', () {
    const core = DriveTokenView(
      linked: true,
      configured: true,
      clientId: 'cid',
      clientSecret: 'secret',
      refreshToken: 'rt',
      folderIds: ['core-1'],
      scope: 'drive.readonly',
    );

    test('takes the Core folders when this display chose none', () {
      final r = core.applyTo(const AppSettings(driveFolderIds: ['old']));
      expect(r.driveFolderIds, ['core-1']);
      expect(r.driveRefreshToken, 'rt');
      expect(r.driveLinked, isTrue);
    });

    test('keeps folders chosen on this display', () {
      final r = core.applyTo(
        const AppSettings(driveFolderIds: ['mine'], driveFoldersLocal: true),
      );
      expect(r.driveFolderIds, ['mine']);
      expect(r.driveFoldersLocal, isTrue);
      expect(r.driveClientId, 'cid');
    });

    test('keeps existing folders when the Core has none', () {
      const empty = DriveTokenView(
        linked: true,
        configured: true,
        clientId: 'cid',
        clientSecret: 'secret',
        refreshToken: 'rt',
        folderIds: [],
        scope: 'drive.readonly',
      );
      final r = empty.applyTo(const AppSettings(driveFolderIds: ['old']));
      expect(r.driveFolderIds, ['old']);
    });
  });
}
