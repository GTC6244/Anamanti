// Renders the idle photo slideshow with a slow cross-fade (Plan.MD §3, Phase 5).

import 'package:flutter/material.dart';

import 'package:anamanti_display/src/slideshow/photo_source.dart';

class SlideshowView extends StatelessWidget {
  const SlideshowView({
    super.key,
    required this.controller,
    this.fitPhotoWhole = false,
  });

  final SlideshowController controller;

  /// When true, each photo is shown whole (`BoxFit.contain`) with solid black
  /// letterbox/pillarbox bars instead of being cropped to fill the screen. Mirrors
  /// `AppSettings.fitPhotoWhole`.
  final bool fitPhotoWhole;

  @override
  Widget build(BuildContext context) {
    return GestureDetector(
      // Swipe left → next photo, swipe right → previous (manual navigation also
      // resets the auto-advance timer). `opaque` so drags anywhere on the photo are
      // captured, even over transparent gradient areas.
      behavior: HitTestBehavior.opaque,
      onHorizontalDragEnd: (details) {
        final v = details.primaryVelocity ?? 0;
        if (v < 0) {
          controller.next(userInitiated: true);
        } else if (v > 0) {
          controller.previous(userInitiated: true);
        }
      },
      child: AnimatedBuilder(
        animation: controller,
        builder: (context, _) {
          final item = controller.current;
          return AnimatedSwitcher(
            duration: const Duration(milliseconds: 1200),
            switchInCurve: Curves.easeInOut,
            switchOutCurve: Curves.easeInOut,
            child: _Slide(
              // Keying by index makes AnimatedSwitcher cross-fade between slides.
              key: ValueKey<int>(controller.index),
              item: item,
              fitWhole: fitPhotoWhole,
            ),
          );
        },
      ),
    );
  }
}

class _Slide extends StatelessWidget {
  const _Slide({super.key, required this.item, this.fitWhole = false});

  final PhotoItem? item;

  /// Whether to show the whole photo with black bars (`BoxFit.contain`) rather
  /// than cropping it to fill the screen (`BoxFit.cover`). See
  /// [SlideshowView.fitPhotoWhole].
  final bool fitWhole;

  @override
  Widget build(BuildContext context) {
    final url = item?.imageUrl;
    // In "fit whole photo" mode the bars around a remote image are solid black
    // (letterbox/pillarbox). Otherwise — and for the gradient-only local source,
    // which always fills the screen — the slide's gradient is the backdrop, which
    // also doubles as the fallback if the image fails to load.
    final blackBars = fitWhole && url != null;
    final gradient =
        item?.gradient ?? const [Color(0xFF1A2036), Color(0xFF0B0E1A)];
    final decoration = blackBars
        ? const BoxDecoration(color: Colors.black)
        : BoxDecoration(
            gradient: LinearGradient(
              begin: Alignment.topLeft,
              end: Alignment.bottomRight,
              colors: gradient,
            ),
          );

    return Container(
      decoration: decoration,
      child: url == null
          ? null
          : Image.network(
              url,
              headers: item?.headers,
              fit: fitWhole ? BoxFit.contain : BoxFit.cover,
              width: double.infinity,
              height: double.infinity,
              errorBuilder: (_, _, _) => const SizedBox.expand(),
              frameBuilder: (context, child, frame, wasSyncLoaded) {
                if (wasSyncLoaded) return child;
                return AnimatedOpacity(
                  opacity: frame == null ? 0 : 1,
                  duration: const Duration(milliseconds: 600),
                  child: child,
                );
              },
            ),
    );
  }
}
