//! Tiny, dependency-free image math shared by the blur gate and the CLIP
//! preprocessor (issue #237). Keeping resize + grayscale here (rather than leaning on
//! the `image` crate's `imageops`) means the preprocessing pipeline is pure and fully
//! unit-testable without decoding a real file or pulling an onnxruntime binary.

/// Bilinear resize of a tightly-packed 8-bit RGB buffer (`w*h*3` bytes, row-major) to
/// `dw*dh`. Uses half-pixel-centered sampling (the OpenCV / Pillow convention), which
/// is what CLIP preprocessing assumes. `dw`/`dh` must be non-zero.
pub fn resize_rgb_bilinear(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    debug_assert_eq!(src.len(), sw * sh * 3);
    let mut out = vec![0u8; dw * dh * 3];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    let scale_x = sw as f64 / dw as f64;
    let scale_y = sh as f64 / dh as f64;
    for dy in 0..dh {
        let sy = ((dy as f64 + 0.5) * scale_y - 0.5).max(0.0);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = sy - y0 as f64;
        for dx in 0..dw {
            let sx = ((dx as f64 + 0.5) * scale_x - 0.5).max(0.0);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = sx - x0 as f64;
            let o = (dy * dw + dx) * 3;
            for c in 0..3 {
                let p00 = src[(y0 * sw + x0) * 3 + c] as f64;
                let p01 = src[(y0 * sw + x1) * 3 + c] as f64;
                let p10 = src[(y1 * sw + x0) * 3 + c] as f64;
                let p11 = src[(y1 * sw + x1) * 3 + c] as f64;
                let top = p00 * (1.0 - wx) + p01 * wx;
                let bot = p10 * (1.0 - wx) + p11 * wx;
                let v = top * (1.0 - wy) + bot * wy;
                out[o + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Convert a packed 8-bit RGB buffer to an 8-bit (as `f32`, `0.0..=255.0`) grayscale
/// buffer with the Rec. 601 luma weights — the standard the blur gate's Laplacian
/// variance runs on.
pub fn rgb_to_gray(src: &[u8], w: usize, h: usize) -> Vec<f32> {
    debug_assert_eq!(src.len(), w * h * 3);
    let mut out = vec![0f32; w * h];
    for (px, g) in src.chunks_exact(3).zip(out.iter_mut()) {
        *g = 0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32;
    }
    out
}

/// The target dimensions that fit `(w, h)` inside `max`×`max` without upscaling,
/// preserving aspect ratio (each at least 1). Used to downscale a photo before the
/// blur gate so its variance is measured at a bounded, consistent resolution.
pub fn fit_within(w: usize, h: usize, max: usize) -> (usize, usize) {
    if w <= max && h <= max {
        return (w.max(1), h.max(1));
    }
    let scale = (max as f64 / w as f64).min(max as f64 / h as f64);
    (
        ((w as f64 * scale).round() as usize).max(1),
        ((h as f64 * scale).round() as usize).max(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_of_a_uniform_image_stays_uniform() {
        let src = [40u8, 90, 160].repeat(8 * 8);
        let out = resize_rgb_bilinear(&src, 8, 8, 4, 4);
        assert_eq!(out.len(), 4 * 4 * 3);
        for px in out.chunks_exact(3) {
            assert_eq!(px, [40, 90, 160]);
        }
    }

    #[test]
    fn grayscale_of_pure_colors_uses_luma_weights() {
        let white = rgb_to_gray(&[255, 255, 255], 1, 1)[0];
        assert!((white - 255.0).abs() < 0.01);
        let red = rgb_to_gray(&[255, 0, 0], 1, 1)[0];
        assert!((red - 0.299 * 255.0).abs() < 0.01);
    }

    #[test]
    fn fit_within_preserves_aspect_and_never_upscales() {
        assert_eq!(fit_within(1920, 1080, 640), (640, 360));
        assert_eq!(fit_within(300, 400, 640), (300, 400));
        assert_eq!(fit_within(640, 640, 640), (640, 640));
    }
}
