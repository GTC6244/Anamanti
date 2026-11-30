//! How good a trained wake word is, and the threshold it should ship with.
//!
//! Two numbers, the ones openWakeWord reports: the **false-reject rate** on
//! held-out real takes (how often a household member says it and nothing happens)
//! and **false accepts per hour** on audio that isn't the wake word (how often it
//! wakes by itself). The threshold is the lowest one that keeps every negative set
//! at or under the target false-accept rate, so a model leans towards hearing you.

use serde::{Deserialize, Serialize};

/// Seconds of audio between consecutive classifier windows at stride 1.
pub const WINDOW_HOP_SECS: f32 = super::features::EMBEDDING_HOP_SECS;

/// Ignore repeat crossings for this long after one, as the display's 1.5 s
/// cooldown does (we use the stricter 1 s so estimates err high).
const DEBOUNCE_SECS: f32 = 1.0;

const THRESHOLD_FLOOR: f32 = 0.2;
const THRESHOLD_CEILING: f32 = 0.9;

/// Scores over continuous negative audio, in time order.
pub struct NegativeScores<'a> {
    pub name: &'a str,
    pub scores: &'a [f32],
    /// Embeddings between consecutive windows when they were cut.
    pub stride: usize,
}

impl NegativeScores<'_> {
    pub fn hours(&self) -> f32 {
        self.scores.len() as f32 * self.stride as f32 * WINDOW_HOP_SECS / 3600.0
    }

    /// Debounced crossings of `threshold`.
    pub fn false_accepts(&self, threshold: f32) -> usize {
        let hop = self.stride as f32 * WINDOW_HOP_SECS;
        let debounce = (DEBOUNCE_SECS / hop).ceil() as usize;
        let mut count = 0;
        let mut i = 0;
        while i < self.scores.len() {
            if self.scores[i] >= threshold {
                count += 1;
                i += debounce.max(1);
            } else {
                i += 1;
            }
        }
        count
    }

    pub fn per_hour(&self, threshold: f32) -> f32 {
        let h = self.hours();
        if h <= 0.0 {
            0.0
        } else {
            self.false_accepts(threshold) as f32 / h
        }
    }
}

/// Fraction of positive takes whose best score falls under `threshold`.
pub fn false_reject_rate(positive_scores: &[f32], threshold: f32) -> f32 {
    if positive_scores.is_empty() {
        return 0.0;
    }
    positive_scores.iter().filter(|&&s| s < threshold).count() as f32 / positive_scores.len() as f32
}

/// The lowest threshold (0.01 steps, within [0.3, 0.9]) whose worst negative set
/// stays at or under `target_per_hour`; the ceiling if none does.
pub fn pick_threshold(negatives: &[NegativeScores], target_per_hour: f32) -> f32 {
    let mut t = THRESHOLD_FLOOR;
    while t < THRESHOLD_CEILING {
        if negatives.iter().all(|n| n.per_hour(t) <= target_per_hour) {
            return round2(t);
        }
        t += 0.01;
    }
    THRESHOLD_CEILING
}

/// The lowest threshold at which no negative set has more than `allowed` false
/// accepts; the ceiling if none.
fn threshold_allowing(negatives: &[NegativeScores], allowed: usize) -> f32 {
    let mut t = THRESHOLD_FLOOR;
    while t < THRESHOLD_CEILING {
        if negatives.iter().all(|n| n.false_accepts(t) <= allowed) {
            return round2(t);
        }
        t += 0.01;
    }
    THRESHOLD_CEILING
}

/// The bar while a turn is playing: higher, to keep the device from waking on its
/// own voice.
pub fn active_threshold(threshold: f32) -> f32 {
    round2((threshold + 0.15).min(0.95))
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

/// The summary shipped with a model and shown to the family.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Metrics {
    pub threshold: f32,
    pub active_threshold: f32,
    /// Held-out real takes the household recorded.
    pub frr_real: f32,
    pub n_real_val: usize,
    /// Held-out synthetic takes.
    pub frr_synth: f32,
    /// False accepts per hour, per negative set (name → rate).
    pub fa_per_hour: Vec<(String, f32)>,
    pub hours_evaluated: f32,
    pub quality: Quality,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Good,
    Ok,
    Weak,
}

/// Evaluate at the picked threshold.
pub fn evaluate(
    real_val: &[f32],
    synth_val: &[f32],
    negatives: &[NegativeScores],
    target_per_hour: f32,
) -> Metrics {
    // With only minutes of held-out household audio, one stray hit reads as many per
    // hour, so the strict pick can land far too high. If it would miss more than one
    // take in five, allow a single false accept per set instead.
    let strict = pick_threshold(negatives, target_per_hour);
    let positives: Vec<f32> = real_val.iter().chain(synth_val).copied().collect();
    let threshold = if false_reject_rate(&positives, strict) > 0.2 {
        threshold_allowing(negatives, 1).min(strict)
    } else {
        strict
    };
    let frr_real = false_reject_rate(real_val, threshold);
    let frr_synth = false_reject_rate(synth_val, threshold);
    let fa: Vec<(String, f32)> = negatives
        .iter()
        .map(|n| (n.name.to_string(), n.per_hour(threshold)))
        .collect();
    let worst_fa = fa.iter().map(|(_, r)| *r).fold(0.0, f32::max);
    // Real takes are what a family will feel; fall back to synthetic ones if none
    // were held out.
    let frr = if real_val.is_empty() {
        frr_synth
    } else {
        frr_real
    };
    let quality = if frr > 0.20 || worst_fa > 2.0 {
        Quality::Weak
    } else if frr > 0.08 || worst_fa > target_per_hour {
        Quality::Ok
    } else {
        Quality::Good
    };
    Metrics {
        threshold,
        active_threshold: active_threshold(threshold),
        frr_real,
        n_real_val: real_val.len(),
        frr_synth,
        fa_per_hour: fa,
        hours_evaluated: negatives.iter().map(NegativeScores::hours).sum(),
        quality,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_of_high_scores_is_one_false_accept() {
        // 0.08 s hop: 12.5 windows per second, so a 0.4 s burst counts once.
        let mut scores = vec![0.0; 45_000]; // one hour
        for s in &mut scores[100..105] {
            *s = 0.9;
        }
        scores[5000] = 0.95;
        let n = NegativeScores {
            name: "room",
            scores: &scores,
            stride: 1,
        };
        assert!((n.hours() - 1.0).abs() < 1e-3);
        assert_eq!(n.false_accepts(0.5), 2);
        assert!((n.per_hour(0.5) - 2.0).abs() < 1e-2);
        assert_eq!(n.false_accepts(0.92), 1);
    }

    #[test]
    fn threshold_is_the_lowest_that_meets_the_target() {
        let mut scores = vec![0.1; 45_000];
        scores[10] = 0.62; // one stray high score an hour
        scores[20_000] = 0.45;
        let negs = [NegativeScores {
            name: "room",
            scores: &scores,
            stride: 1,
        }];
        // Allowing 1/h: 0.46 already leaves only the 0.62 hit.
        assert_eq!(pick_threshold(&negs, 1.0), 0.46);
        // Allowing none: must clear the 0.62.
        assert_eq!(pick_threshold(&negs, 0.0), 0.63);
        // Quiet audio: the floor.
        let quiet = vec![0.0; 1000];
        let q = [NegativeScores {
            name: "q",
            scores: &quiet,
            stride: 1,
        }];
        assert_eq!(pick_threshold(&q, 0.5), 0.2);
    }

    #[test]
    fn quality_reflects_rejects_and_false_accepts() {
        let quiet = vec![0.0; 45_000];
        let negs = [NegativeScores {
            name: "room",
            scores: &quiet,
            stride: 1,
        }];
        let good = evaluate(&[0.9; 20], &[0.8; 50], &negs, 0.5);
        assert_eq!(good.threshold, 0.2);
        assert_eq!(good.active_threshold, 0.35);
        assert_eq!(good.quality, Quality::Good);

        // A short negative set with one stray hit at 0.7: the strict pick (0.71) would
        // miss most takes scoring 0.5, so one false accept is allowed instead.
        let mut few = vec![0.0; 4000];
        few[10] = 0.7;
        let short = [NegativeScores {
            name: "room",
            scores: &few,
            stride: 1,
        }];
        let relaxed = evaluate(&[0.5; 20], &[], &short, 0.5);
        assert_eq!(relaxed.threshold, 0.2);
        assert_eq!(relaxed.frr_real, 0.0);

        let mut shaky = vec![0.9; 20];
        shaky[..5].fill(0.1); // a quarter of real takes missed
        assert_eq!(evaluate(&shaky, &[], &negs, 0.5).quality, Quality::Weak);
    }
}
