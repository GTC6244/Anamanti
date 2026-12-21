//! Stage 1 — the blur gate (issue #237).
//!
//! The variance of the discrete Laplacian is the classic "is this image in focus?"
//! metric: a sharp image has strong high-frequency edges (large, varied Laplacian
//! response), a blurry one does not. We reject any photo whose variance falls below a
//! configurable threshold before spending an ONNX inference on it.

/// Variance of the 3×3 discrete Laplacian (`up + down + left + right - 4·center`) over
/// an 8-bit grayscale buffer, skipping the 1-pixel border (the kernel can't be centered
/// there). Higher ⇒ sharper. Returns `0.0` for an image too small to have an interior
/// (< 3 px on either side).
pub fn laplacian_variance(gray: &[f32], w: usize, h: usize) -> f64 {
    debug_assert_eq!(gray.len(), w * h);
    if w < 3 || h < 3 {
        return 0.0;
    }
    let at = |x: usize, y: usize| gray[y * w + x] as f64;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut n = 0u64;
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let lap = at(x, y - 1) + at(x, y + 1) + at(x - 1, y) + at(x + 1, y) - 4.0 * at(x, y);
            sum += lap;
            sum_sq += lap * lap;
            n += 1;
        }
    }
    if n == 0 {
        return 0.0;
    }
    let n = n as f64;
    let mean = sum / n;
    (sum_sq / n - mean * mean).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A high-contrast checkerboard is maximally "sharp": its Laplacian variance is far
    /// above any reasonable threshold.
    fn checkerboard(w: usize, h: usize) -> Vec<f32> {
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                if (x + y) % 2 == 0 {
                    0.0
                } else {
                    255.0
                }
            })
            .collect()
    }

    #[test]
    fn uniform_image_has_zero_variance() {
        let flat = vec![128.0f32; 32 * 32];
        assert_eq!(laplacian_variance(&flat, 32, 32), 0.0);
    }

    #[test]
    fn sharp_beats_blurred_by_a_wide_margin() {
        let sharp = checkerboard(32, 32);
        let sharp_var = laplacian_variance(&sharp, 32, 32);

        // A smooth left-to-right gradient stands in for a blurry (low high-frequency)
        // image: its Laplacian is ~0 everywhere.
        let gradient: Vec<f32> = (0..32 * 32)
            .map(|i| (i % 32) as f32 * (255.0 / 31.0))
            .collect();
        let blur_var = laplacian_variance(&gradient, 32, 32);

        assert!(sharp_var > 1000.0, "sharp variance too low: {sharp_var}");
        assert!(blur_var < 1.0, "smooth variance too high: {blur_var}");
        assert!(sharp_var > blur_var * 1000.0);
    }

    #[test]
    fn tiny_images_report_zero() {
        assert_eq!(laplacian_variance(&[1.0, 2.0, 3.0, 4.0], 2, 2), 0.0);
    }
}
