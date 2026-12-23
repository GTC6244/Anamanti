//! Stage 2 — CLIP preprocessing (issue #237).
//!
//! Turn a decoded 8-bit RGB image into the `[1, 3, 256, 256]` f32 NCHW tensor
//! MobileCLIP2-S0's vision encoder expects: resize the shortest edge to 256 (bilinear),
//! center-crop 256×256, and scale to `[0, 1]` (just `/255`).
//!
//! **Normalization: mean 0 / std 1, i.e. plain `[0, 1]` — NOT CLIP ImageNet mean/std.**
//! MobileCLIP exports (open_clip sets `image_mean=(0,0,0)`, `image_std=(1,1,1)`) bake no
//! mean/std into preprocessing. Applying CLIP ImageNet mean/std here (as an early version
//! did, following the model card's misleading example) de-aligned the image embedding
//! from the text-prompt space: cosine similarities collapsed to ~0.05 and nearly every
//! photo was rejected, freezing the slideshow (issue #237 regression). With `[0, 1]`,
//! a landscape matches "a photo of a landscape" at cosine ~0.24 as expected.

use super::imageops::resize_rgb_bilinear;

/// Square input edge of the MobileCLIP2-S0 vision encoder.
pub const INPUT_SIZE: usize = 256;

/// Preprocess a packed 8-bit RGB image (`w*h*3` bytes) into the vision encoder's
/// `[1, 3, 256, 256]` f32 NCHW tensor (length `3 * 256 * 256`), with pixels scaled to
/// `[0, 1]`. An empty/degenerate image yields an all-zero tensor rather than panicking.
pub fn preprocess_rgb(rgb: &[u8], w: usize, h: usize) -> Vec<f32> {
    let size = INPUT_SIZE;
    // Resize the shortest edge to `size`, keeping aspect ratio, so the center crop has a
    // full `size`×`size` to take from.
    let (rw, rh) = if w == 0 || h == 0 {
        (size, size)
    } else if w <= h {
        (size, ((h as f64) * size as f64 / w as f64).round() as usize)
    } else {
        (((w as f64) * size as f64 / h as f64).round() as usize, size)
    };
    let rw = rw.max(size);
    let rh = rh.max(size);
    let resized = if w == 0 || h == 0 {
        vec![0u8; rw * rh * 3]
    } else {
        resize_rgb_bilinear(rgb, w, h, rw, rh)
    };

    // Center-crop size×size.
    let cx = (rw - size) / 2;
    let cy = (rh - size) / 2;

    let plane = size * size;
    let mut out = vec![0f32; 3 * plane];
    for y in 0..size {
        for x in 0..size {
            let src = ((cy + y) * rw + (cx + x)) * 3;
            for c in 0..3 {
                out[c * plane + y * size + x] = resized[src + c] as f32 / 255.0;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_has_the_nchw_shape() {
        let rgb = vec![120u8; 300 * 200 * 3];
        let t = preprocess_rgb(&rgb, 300, 200);
        assert_eq!(t.len(), 3 * INPUT_SIZE * INPUT_SIZE);
    }

    #[test]
    fn uniform_image_normalizes_to_the_expected_per_channel_constant() {
        // A solid mid-gray image: every output pixel equals 128/255 ([0,1], no mean/std).
        let rgb = vec![128u8; 400 * 400 * 3];
        let t = preprocess_rgb(&rgb, 400, 400);
        let plane = INPUT_SIZE * INPUT_SIZE;
        let expected = 128.0f32 / 255.0;
        for c in 0..3 {
            // Check a few interior samples (bilinear resize of a uniform image is exact).
            for &idx in &[0usize, plane / 2, plane - 1] {
                let got = t[c * plane + idx];
                assert!(
                    (got - expected).abs() < 1e-3,
                    "channel {c} idx {idx}: got {got}, want {expected}"
                );
            }
        }
    }

    #[test]
    fn pixels_are_scaled_to_zero_one() {
        // Extremes map to the [0,1] bounds (no mean-subtraction shifting them off).
        let white = preprocess_rgb(&[255u8; 300 * 300 * 3], 300, 300);
        let black = preprocess_rgb(&[0u8; 300 * 300 * 3], 300, 300);
        assert!((white[0] - 1.0).abs() < 1e-6, "white -> 1.0, got {}", white[0]);
        assert!(black[0].abs() < 1e-6, "black -> 0.0, got {}", black[0]);
    }

    #[test]
    fn non_square_image_is_cropped_not_squished() {
        // A wide image resized shortest-edge-to-256 then center-cropped is still valid
        // and fully populated (no zero rows from an under-sized crop region).
        let rgb = vec![200u8; 1000 * 250 * 3];
        let t = preprocess_rgb(&rgb, 1000, 250);
        assert_eq!(t.len(), 3 * INPUT_SIZE * INPUT_SIZE);
        let expected = 200.0f32 / 255.0;
        assert!((t[0] - expected).abs() < 1e-3);
    }
}
