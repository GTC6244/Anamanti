//! Stage 2 — CLIP preprocessing (issue #237).
//!
//! Turn a decoded 8-bit RGB image into the `[1, 3, 256, 256]` f32 NCHW tensor
//! MobileCLIP2-S0's vision encoder expects, following the model card exactly: resize
//! the shortest edge to 256 (bilinear), center-crop 256×256, scale to `0..1`, then
//! apply the CLIP ImageNet per-channel mean/std normalization.

use super::imageops::resize_rgb_bilinear;

/// Square input edge of the MobileCLIP2-S0 vision encoder.
pub const INPUT_SIZE: usize = 256;

/// CLIP ImageNet normalization mean, per RGB channel (applied after `/255`).
pub const CLIP_MEAN: [f32; 3] = [0.481_454_66, 0.457_827_5, 0.408_210_73];
/// CLIP ImageNet normalization standard deviation, per RGB channel.
pub const CLIP_STD: [f32; 3] = [0.268_629_54, 0.261_302_6, 0.275_777_1];

/// Preprocess a packed 8-bit RGB image (`w*h*3` bytes) into the vision encoder's
/// `[1, 3, 256, 256]` f32 NCHW tensor (length `3 * 256 * 256`). An empty/degenerate
/// image yields an all-zero (post-normalization: mean-subtracted) tensor rather than
/// panicking.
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
                let v = resized[src + c] as f32 / 255.0;
                out[c * plane + y * size + x] = (v - CLIP_MEAN[c]) / CLIP_STD[c];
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
        // A solid mid-gray image: every output pixel in channel c equals
        // (128/255 - mean[c]) / std[c].
        let rgb = vec![128u8; 400 * 400 * 3];
        let t = preprocess_rgb(&rgb, 400, 400);
        let plane = INPUT_SIZE * INPUT_SIZE;
        for c in 0..3 {
            let expected = (128.0f32 / 255.0 - CLIP_MEAN[c]) / CLIP_STD[c];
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
    fn non_square_image_is_cropped_not_squished() {
        // A wide image resized shortest-edge-to-256 then center-cropped is still valid
        // and fully populated (no zero rows from an under-sized crop region).
        let rgb = vec![200u8; 1000 * 250 * 3];
        let t = preprocess_rgb(&rgb, 1000, 250);
        assert_eq!(t.len(), 3 * INPUT_SIZE * INPUT_SIZE);
        let expected = (200.0f32 / 255.0 - CLIP_MEAN[0]) / CLIP_STD[0];
        assert!((t[0] - expected).abs() < 1e-3);
    }
}
