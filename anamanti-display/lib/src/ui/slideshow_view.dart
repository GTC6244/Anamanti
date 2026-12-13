// Renders the idle photo slideshow with a slow cross-fade (Plan.MD §3, Phase 5).

import 'package:flutter/material.dart';

import 'package:anamanti_display/src/slideshow/photo_source.dart';

class SlideshowView extends StatelessWidget {
  const SlideshowView({
    super.key,
    required this.controller,
    this.fitPhotoWhole = false,
    this.imageProviderFor,
  });

  final SlideshowController controller;

  /// Builds the image provider for a photo; defaults to a [NetworkImage] with the
  /// item's auth headers. A seam so tests can supply in-memory images.
  @visibleForTesting
  final ImageProvider Function(PhotoItem item)? imageProviderFor;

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
              // Keying by the shown item makes AnimatedSwitcher cross-fade between
              // slides — and not when a refresh keeps the same photo on screen.
              key: ObjectKey(item),
              item: item,
              fitWhole: fitPhotoWhole,
              imageProviderFor: imageProviderFor,
            ),
          );
        },
      ),
    );
  }
}

/// In "fit whole photo" mode, a photo whose black bars would take up at most this
/// fraction of the screen (on either axis) is zoomed to fill instead — cropping that
/// little of the photo looks better than thin bars.
const double kZoomToFillMaxBarFraction = 0.20;

/// The [BoxFit] for a photo of pixel size [image] shown in [box]. Cover unless
/// [fitWhole]; in fit-whole mode, contain — but cover when the bars (equally, the
/// crop) would be at most [kZoomToFillMaxBarFraction]. With the photo's size not yet
/// known, contain.
@visibleForTesting
BoxFit slideFit({required bool fitWhole, required Size box, Size? image}) {
  if (!fitWhole) return BoxFit.cover;
  if (image == null || image.isEmpty || box.isEmpty) return BoxFit.contain;
  final ratio = image.aspectRatio / box.aspectRatio;
  final barFraction = 1 - (ratio < 1 ? ratio : 1 / ratio);
  // Tiny tolerance so an exact 20% isn't lost to floating-point rounding.
  return barFraction <= kZoomToFillMaxBarFraction + 1e-9
      ? BoxFit.cover
      : BoxFit.contain;
}

class _Slide extends StatefulWidget {
  const _Slide({
    super.key,
    required this.item,
    this.fitWhole = false,
    this.imageProviderFor,
  });

  final PhotoItem? item;

  /// See [SlideshowView.imageProviderFor].
  final ImageProvider Function(PhotoItem item)? imageProviderFor;

  /// Whether to show the whole photo with black bars (`BoxFit.contain`) rather
  /// than cropping it to fill the screen (`BoxFit.cover`) — near-fitting photos
  /// still fill (see [slideFit]). See [SlideshowView.fitPhotoWhole].
  final bool fitWhole;

  @override
  State<_Slide> createState() => _SlideState();
}

class _SlideState extends State<_Slide> {
  ImageProvider? _provider;
  ImageStream? _stream;
  late final ImageStreamListener _listener = ImageStreamListener(
    (info, _) {
      final size = Size(
        info.image.width.toDouble(),
        info.image.height.toDouble(),
      );
      // A listener owns the image handle it is given (ImageStream.addListener);
      // only the size is needed, so release it now rather than at GC.
      info.dispose();
      if (!mounted || size == _imageSize) return;
      // A cached image reports synchronously from inside [_resolve]; a build is
      // already coming then, so just record it.
      if (_resolving) {
        _imageSize = size;
      } else {
        setState(() => _imageSize = size);
      }
    },
    // The Image widget's errorBuilder handles failures; this listener only reads
    // the size, so swallow errors rather than reporting them twice.
    onError: (_, _) {},
  );

  /// The photo's pixel size once decoded (drives [slideFit]).
  Size? _imageSize;
  bool _resolving = false;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    _resolve();
  }

  @override
  void didUpdateWidget(_Slide old) {
    super.didUpdateWidget(old);
    if (old.item?.imageUrl != widget.item?.imageUrl) {
      _detach();
      _provider = null;
      _imageSize = null;
      _resolve();
    } else if (old.fitWhole != widget.fitWhole) {
      _resolve();
    }
  }

  void _resolve() {
    final url = widget.item?.imageUrl;
    if (url == null) {
      _detach();
      return;
    }
    _provider ??=
        widget.imageProviderFor?.call(widget.item!) ??
        NetworkImage(url, headers: widget.item?.headers);
    // Only "fit whole photo" needs the photo's size (cover mode never shows bars).
    if (!widget.fitWhole) {
      _detach();
      return;
    }
    // Same provider + key as the Image below, so this shares its download/decode.
    final stream = _provider!.resolve(createLocalImageConfiguration(context));
    if (_stream == null || stream.key != _stream!.key) {
      _stream?.removeListener(_listener);
      _resolving = true;
      _stream = stream..addListener(_listener);
      _resolving = false;
    }
  }

  void _detach() {
    _stream?.removeListener(_listener);
    _stream = null;
  }

  @override
  void dispose() {
    _detach();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final item = widget.item;
    final url = item?.imageUrl;
    // In "fit whole photo" mode the bars around a remote image are solid black
    // (letterbox/pillarbox). Otherwise — and for the gradient-only local source,
    // which always fills the screen — the slide's gradient is the backdrop, which
    // also doubles as the fallback if the image fails to load.
    final blackBars = widget.fitWhole && url != null;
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
          : LayoutBuilder(
              builder: (context, constraints) => Image(
                image: _provider!,
                fit: slideFit(
                  fitWhole: widget.fitWhole,
                  box: constraints.biggest,
                  image: _imageSize,
                ),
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
            ),
    );
  }
}
