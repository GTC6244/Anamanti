import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/slideshow/photo_source.dart';
import 'package:anamanti_display/src/ui/slideshow_view.dart';

/// Serves one in-memory image, so the slide's real ImageStream path runs without
/// a network.
class _TestImageProvider extends ImageProvider<_TestImageProvider> {
  _TestImageProvider(this.image);
  final ui.Image image;

  @override
  Future<_TestImageProvider> obtainKey(ImageConfiguration configuration) =>
      SynchronousFuture(this);

  @override
  ImageStreamCompleter loadImage(
    _TestImageProvider key,
    ImageDecoderCallback decode,
  ) => OneFrameImageStreamCompleter(
    SynchronousFuture(ImageInfo(image: image.clone())),
  );
}

Future<List<PhotoItem>> _onePhoto({required String accessToken}) async => [
  const PhotoItem.network('https://photo/1'),
];

void main() {
  // The Echo Show 8 screen.
  const box = Size(1280, 800); // 16:10

  group('slideFit', () {
    test('always covers when not in fit-whole mode', () {
      expect(
        slideFit(fitWhole: false, box: box, image: const Size(3000, 4000)),
        BoxFit.cover,
      );
    });

    test('contains until the photo size is known', () {
      expect(slideFit(fitWhole: true, box: box), BoxFit.contain);
    });

    test('zooms to fill when bars would be 20% or less', () {
      // 4:3 landscape on 16:10: bars = 1 - 1.333/1.6 = 16.7%.
      expect(
        slideFit(fitWhole: true, box: box, image: const Size(4000, 3000)),
        BoxFit.cover,
      );
      // 16:9 on 16:10: bars top/bottom = 1 - 1.6/1.778 = 10%.
      expect(
        slideFit(fitWhole: true, box: box, image: const Size(1920, 1080)),
        BoxFit.cover,
      );
      // Exactly 20%: 1.28:1 on 1.6:1.
      expect(
        slideFit(fitWhole: true, box: box, image: const Size(1280, 1000)),
        BoxFit.cover,
      );
    });

    test('keeps black bars when they would be over 20%', () {
      // 3:2 portrait on 16:10: bars = 1 - 0.667/1.6 = 58%.
      expect(
        slideFit(fitWhole: true, box: box, image: const Size(2000, 3000)),
        BoxFit.contain,
      );
      // 1:1 square: bars = 1 - 1/1.6 = 37.5%.
      expect(
        slideFit(fitWhole: true, box: box, image: const Size(1000, 1000)),
        BoxFit.contain,
      );
      // Wide panorama 3:1: bars = 1 - 1.6/3 = 47%.
      expect(
        slideFit(fitWhole: true, box: box, image: const Size(3000, 1000)),
        BoxFit.contain,
      );
    });
  });

  group('SlideshowView', () {
    // Pump a slideshow showing one [width]×[height] photo on the 1280×800 screen;
    // returns the test image, whose open handles reveal leaks.
    Future<ui.Image> pumpPhoto(
      WidgetTester tester, {
      required int width,
      required int height,
      required bool fitWhole,
    }) async {
      tester.view.physicalSize = const Size(1280, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      imageCache.clear();
      // Uncached, so tests sharing a size don't share (and miscount) handles.
      final image = (await tester.runAsync(
        () => createTestImage(width: width, height: height, cache: false),
      ))!;
      final controller = SlideshowController(
        source: const AmbientPhotoSource(accessToken: 'AT', lister: _onePhoto),
      );
      addTearDown(controller.dispose);
      // setSource, not start(): no auto-advance timer outliving the test.
      await controller.setSource(
        const AmbientPhotoSource(accessToken: 'AT', lister: _onePhoto),
      );
      final provider = _TestImageProvider(image);
      await tester.pumpWidget(
        MaterialApp(
          home: SlideshowView(
            controller: controller,
            fitPhotoWhole: fitWhole,
            imageProviderFor: (_) => provider,
          ),
        ),
      );
      await tester.pumpAndSettle();
      return image;
    }

    BoxFit? shownFit(WidgetTester tester) =>
        tester.widget<Image>(find.byType(Image)).fit;

    testWidgets('fit whole: a 4:3 photo zooms to fill (bars would be 17%)', (
      tester,
    ) async {
      await pumpPhoto(tester, width: 400, height: 300, fitWhole: true);
      expect(shownFit(tester), BoxFit.cover);
    });

    testWidgets('fit whole: a portrait photo keeps its bars', (tester) async {
      await pumpPhoto(tester, width: 300, height: 400, fitWhole: true);
      expect(shownFit(tester), BoxFit.contain);
    });

    testWidgets('fill mode always covers', (tester) async {
      await pumpPhoto(tester, width: 300, height: 400, fitWhole: false);
      expect(shownFit(tester), BoxFit.cover);
    });

    testWidgets('reading the photo size releases its image handle', (
      tester,
    ) async {
      // Fit-whole mode attaches a listener to read the photo's size; a listener
      // owns the handle it's given. Once the slide is gone and caches are cleared,
      // only the test's own handle may remain.
      final image = await pumpPhoto(
        tester,
        width: 400,
        height: 300,
        fitWhole: true,
      );
      expect(shownFit(tester), BoxFit.cover); // the listener did run
      await tester.pumpWidget(const SizedBox());
      imageCache
        ..clear()
        ..clearLiveImages();
      await tester.pump();
      expect(image.debugGetOpenHandleStackTraces(), hasLength(1));
    });
  });
}
