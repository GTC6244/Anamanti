//! Stage 3 — CLIP scoring (issue #237).
//!
//! Given the vision encoder's 512-d output for a photo and the precomputed prompt
//! embeddings, compute the probability the photo matches a "keep" prompt: L2-normalize
//! the image embedding, take the cosine similarity to every prompt, scale by the CLIP
//! logit scale (conventionally 100.0), run a numerically-stable softmax across all
//! prompts, and sum the probability mass on the leading positive prompts. The caller
//! accepts the photo when that sum clears the keep threshold.

use super::embeddings::PromptEmbeddings;

/// L2-normalize `v` in place (no-op for a zero vector).
pub fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>().sqrt();
    if norm > 0.0 {
        let inv = (1.0 / norm) as f32;
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

/// The summed softmax probability of the positive ("keep") prompts for an image
/// embedding, in `0.0..=1.0`. `logit_scale` is the CLIP temperature (≈100.0). The image
/// embedding is L2-normalized here; the prompt rows are assumed already normalized (the
/// generator writes them that way).
///
/// Returns `0.0` when the embedding dimensionality doesn't match the prompts (a
/// misconfiguration — the caller fails open separately on decode/inference errors).
pub fn keep_probability(embedding: &[f32], prompts: &PromptEmbeddings, logit_scale: f64) -> f64 {
    if embedding.len() != prompts.dim || prompts.count() == 0 {
        return 0.0;
    }
    let mut img = embedding.to_vec();
    l2_normalize(&mut img);

    let count = prompts.count();
    let mut logits = Vec::with_capacity(count);
    for i in 0..count {
        let row = prompts.row(i);
        let cosine: f64 = row
            .iter()
            .zip(img.iter())
            .map(|(&p, &q)| (p as f64) * (q as f64))
            .sum();
        logits.push(cosine * logit_scale);
    }

    // Numerically-stable softmax.
    let max = logits.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let mut sum = 0.0f64;
    let mut exps = Vec::with_capacity(count);
    for &l in &logits {
        let e = (l - max).exp();
        exps.push(e);
        sum += e;
    }
    if sum <= 0.0 {
        return 0.0;
    }
    let positive: f64 = exps[..prompts.positive_count].iter().sum();
    (positive / sum).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::photo_filter::embeddings::PromptEmbeddings;

    /// Prompts: positive = +x axis, negative = -x axis (clearly separated in 2-d).
    fn prompts() -> PromptEmbeddings {
        PromptEmbeddings {
            dim: 2,
            positive_count: 1,
            vectors: vec![1.0, 0.0, -1.0, 0.0],
        }
    }

    #[test]
    fn l2_normalize_makes_unit_vectors() {
        let mut v = vec![3.0f32, 4.0];
        l2_normalize(&mut v);
        let norm = (v[0] * v[0] + v[1] * v[1]).sqrt();
        assert!((norm - 1.0).abs() < 1e-5);
    }

    #[test]
    fn image_like_positive_prompt_is_kept() {
        // An embedding pointing along +x is close to the positive prompt → high keep.
        let keep = keep_probability(&[5.0, 0.1], &prompts(), 100.0);
        assert!(keep > 0.99, "expected near-1 keep, got {keep}");
    }

    #[test]
    fn image_like_negative_prompt_is_rejected() {
        let keep = keep_probability(&[-5.0, 0.1], &prompts(), 100.0);
        assert!(keep < 0.01, "expected near-0 keep, got {keep}");
    }

    #[test]
    fn logit_scale_sharpens_the_decision() {
        // A faint lean toward the positive prompt: a larger logit scale pushes the
        // probability further from 0.5.
        let emb = [0.2f32, 0.0];
        let soft = keep_probability(&emb, &prompts(), 1.0);
        let sharp = keep_probability(&emb, &prompts(), 100.0);
        assert!(soft > 0.5 && soft < sharp);
        assert!(sharp > 0.99);
    }

    #[test]
    fn dimension_mismatch_scores_zero() {
        assert_eq!(keep_probability(&[1.0, 0.0, 0.0], &prompts(), 100.0), 0.0);
    }
}
