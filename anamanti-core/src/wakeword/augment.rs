//! Make a few hundred clips sound like thousands: speed and loudness changes, the
//! household's own room noise mixed underneath, synthetic room echo, and the dull
//! top end of a voice heard from across the room.
//!
//! Everything is seeded, so a project trains the same way on every run.

use rand::rngs::StdRng;
use rand::Rng;

/// The rate everything in the wake-word pipeline runs at.
pub const RATE: u32 = 16_000;

/// Windowed-sinc resampler (Blackman window, 16 zero crossings each side). Good
/// enough to bring Piper's 22.05 kHz down to 16 kHz without aliasing, and to stretch
/// clips for speed changes.
pub fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    const ZEROS: f32 = 16.0;
    let ratio = f64::from(to) / f64::from(from);
    // Cut off at the lower Nyquist (with a little margin) when downsampling.
    let cutoff = (ratio.min(1.0) * 0.95) as f32;
    let half = (ZEROS / cutoff).ceil() as isize;
    let out_len = ((input.len() as f64) * ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let center = i as f64 / ratio;
        let c = center.floor() as isize;
        let frac = (center - c as f64) as f32;
        let mut acc = 0.0f32;
        let mut norm = 0.0f32;
        for k in -half..=half {
            let idx = c + k;
            let x = (k as f32 - frac) * cutoff;
            let w_pos = (k as f32 - frac) / (half as f32 + 1.0);
            if w_pos.abs() >= 1.0 {
                continue;
            }
            let window = 0.42
                + 0.5 * (std::f32::consts::PI * w_pos).cos()
                + 0.08 * (2.0 * std::f32::consts::PI * w_pos).cos();
            let sinc = if x.abs() < 1e-6 {
                1.0
            } else {
                (std::f32::consts::PI * x).sin() / (std::f32::consts::PI * x)
            };
            let h = sinc * window;
            norm += h;
            if idx >= 0 && (idx as usize) < input.len() {
                acc += input[idx as usize] * h;
            }
        }
        out.push(if norm.abs() > 1e-6 { acc / norm } else { 0.0 });
    }
    out
}

/// Play `clip` `factor` times faster (and correspondingly higher), as a different
/// talker speaking a little quicker would.
pub fn change_speed(clip: &[f32], factor: f32) -> Vec<f32> {
    let to = (RATE as f32 / factor).round() as u32;
    resample(clip, RATE, to)
}

pub fn gain_db(clip: &mut [f32], db: f32) {
    let g = 10f32.powf(db / 20.0);
    for s in clip {
        *s = (*s * g).clamp(-32768.0, 32767.0);
    }
}

pub fn rms(x: &[f32]) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
}

/// Mix a random stretch of `noise` under `clip` at `snr_db` (signal-to-noise).
pub fn mix_noise(clip: &mut [f32], noise: &[f32], snr_db: f32, rng: &mut StdRng) {
    if noise.is_empty() || clip.is_empty() {
        return;
    }
    let start = if noise.len() > clip.len() {
        rng.gen_range(0..noise.len() - clip.len())
    } else {
        0
    };
    let seg: Vec<f32> = (0..clip.len())
        .map(|i| noise[(start + i) % noise.len()])
        .collect();
    let (s, n) = (rms(clip), rms(&seg));
    if n < 1e-3 || s < 1e-3 {
        return;
    }
    let scale = s / (n * 10f32.powf(snr_db / 20.0));
    for (c, v) in clip.iter_mut().zip(seg) {
        *c = (*c + v * scale).clamp(-32768.0, 32767.0);
    }
}

/// Convolve with a synthetic room: a direct path plus exponentially decaying noise
/// whose decay reaches -60 dB after `rt60` seconds. The output keeps the input's
/// length and loudness.
pub fn reverb(clip: &[f32], rt60: f32, rng: &mut StdRng) -> Vec<f32> {
    let len = ((rt60 * RATE as f32) as usize).clamp(1, RATE as usize);
    let decay = (-6.9078 / (rt60 * RATE as f32)).exp(); // ln(1000) = 6.9078
    let mut ir = vec![0f32; len];
    ir[0] = 1.0;
    let mut env = 0.6f32;
    for v in ir.iter_mut().skip(40) {
        env *= decay;
        *v = rng.gen_range(-1.0f32..1.0) * env;
    }
    let before = rms(clip);
    let mut out = vec![0f32; clip.len()];
    for (i, &x) in clip.iter().enumerate() {
        if x == 0.0 {
            continue;
        }
        let end = (i + len).min(out.len());
        for (o, h) in out[i..end].iter_mut().zip(&ir) {
            *o += x * h;
        }
    }
    let after = rms(&out);
    if after > 1e-6 {
        let g = before / after;
        for v in &mut out {
            *v = (*v * g).clamp(-32768.0, 32767.0);
        }
    }
    out
}

/// One-pole low-pass at `cutoff_hz`, run forwards then backwards so it adds no lag
/// (a lagging filter would shift where the phrase ends inside its window).
pub fn low_pass(clip: &mut [f32], cutoff_hz: f32) {
    let a = (-2.0 * std::f32::consts::PI * cutoff_hz / RATE as f32).exp();
    let mut y = 0.0;
    for s in clip.iter_mut() {
        y = (1.0 - a) * *s + a * y;
        *s = y;
    }
    y = 0.0;
    for s in clip.iter_mut().rev() {
        y = (1.0 - a) * *s + a * y;
        *s = y;
    }
}

/// Audio to mix under clips: the household's background and speech recordings.
pub struct NoiseBank<'a> {
    pub recordings: Vec<&'a [f32]>,
}

/// One random augmentation of a clip: some combination of speed, room, distance,
/// noise and loudness. With `light`, only gentle changes (used for real takes, which
/// already carry the room).
pub fn augment(clip: &[f32], bank: &NoiseBank, light: bool, rng: &mut StdRng) -> Vec<f32> {
    let mut x = if rng.gen_bool(0.7) {
        let range = if light { 0.06 } else { 0.12 };
        change_speed(clip, 1.0 + rng.gen_range(-range..range))
    } else {
        clip.to_vec()
    };
    if !light && rng.gen_bool(0.5) {
        x = reverb(&x, rng.gen_range(0.15..0.7), rng);
    }
    if rng.gen_bool(if light { 0.2 } else { 0.4 }) {
        low_pass(&mut x, rng.gen_range(3500.0..7000.0));
    }
    if !bank.recordings.is_empty() && rng.gen_bool(0.8) {
        let noise = bank.recordings[rng.gen_range(0..bank.recordings.len())];
        let snr = if light {
            rng.gen_range(5.0..25.0)
        } else {
            rng.gen_range(0.0..20.0)
        };
        mix_noise(&mut x, noise, snr, rng);
    }
    gain_db(&mut x, rng.gen_range(-8.0..6.0));
    x
}

/// Samples per feature step: placements are padded to whole steps, because the
/// feature extractor (like the device) only scores complete 80 ms chunks.
const STEP: usize = 1280;

/// Pad `clip` with quiet in front so the clip's end lands `tail_samples` before the
/// end of the result, and the result is at least `min_len` long. This is how a take
/// is placed in the classifier's window: the device scores it as the phrase ends.
/// The result is a whole number of 80 ms steps, padded at the front, so no part of
/// the clip falls into a dropped partial chunk.
pub fn place_at_end(
    clip: &[f32],
    min_len: usize,
    tail_samples: usize,
    rng: &mut StdRng,
    floor: f32,
) -> Vec<f32> {
    let body = clip.len() + tail_samples;
    let total = min_len.max(body).div_ceil(STEP) * STEP;
    let lead = total - body;
    let mut out = Vec::with_capacity(total);
    // Low-level noise rather than digital silence, which the device never hears.
    out.extend((0..lead).map(|_| rng.gen_range(-floor..floor)));
    out.extend_from_slice(clip);
    out.extend((0..tail_samples).map(|_| rng.gen_range(-floor..floor)));
    out
}

pub fn to_f32(pcm: &[i16]) -> Vec<f32> {
    pcm.iter().map(|&s| f32::from(s)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    fn tone(freq: f32, rate: u32, secs: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 10_000.0)
            .collect()
    }

    /// Strength of `freq` in `x` (single-bin DFT, normalized).
    fn level_at(x: &[f32], freq: f32, rate: u32) -> f32 {
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (i, &v) in x.iter().enumerate() {
            let ph = 2.0 * std::f64::consts::PI * f64::from(freq) * i as f64 / f64::from(rate);
            re += f64::from(v) * ph.cos();
            im += f64::from(v) * ph.sin();
        }
        ((re * re + im * im).sqrt() / x.len() as f64) as f32
    }

    #[test]
    fn resampling_keeps_a_tone_and_its_length() {
        let x = tone(1000.0, 22_050, 1.0);
        let y = resample(&x, 22_050, 16_000);
        assert_eq!(y.len(), 16_000);
        assert!(level_at(&y, 1000.0, 16_000) > 4000.0);
    }

    #[test]
    fn resampling_down_removes_what_cannot_be_represented() {
        // 10 kHz can't exist at 16 kHz; it must not fold back down to 6 kHz.
        let y = resample(&tone(10_000.0, 22_050, 1.0), 22_050, 16_000);
        assert!(
            level_at(&y, 6_000.0, 16_000) < 200.0,
            "{}",
            level_at(&y, 6_000.0, 16_000)
        );
    }

    #[test]
    fn faster_speech_is_shorter_and_higher() {
        let x = tone(500.0, RATE, 1.0);
        let y = change_speed(&x, 1.25);
        assert!((y.len() as f32 - 12_800.0).abs() < 2.0);
        assert!(level_at(&y, 625.0, RATE) > 4000.0);
    }

    #[test]
    fn noise_lands_at_the_requested_snr() {
        let mut rng = StdRng::seed_from_u64(1);
        let clean = tone(300.0, RATE, 0.5);
        let noise: Vec<f32> = (0..RATE).map(|_| rng.gen_range(-1000.0..1000.0)).collect();
        let mut mixed = clean.clone();
        mix_noise(&mut mixed, &noise, 10.0, &mut rng);
        let added: Vec<f32> = mixed.iter().zip(&clean).map(|(m, c)| m - c).collect();
        let snr = 20.0 * (rms(&clean) / rms(&added)).log10();
        assert!((snr - 10.0).abs() < 0.5, "snr {snr}");
    }

    #[test]
    fn reverb_and_low_pass_keep_length_and_loudness() {
        let mut rng = StdRng::seed_from_u64(2);
        let x = tone(400.0, RATE, 0.5);
        let y = reverb(&x, 0.5, &mut rng);
        assert_eq!(y.len(), x.len());
        assert!((rms(&y) / rms(&x) - 1.0).abs() < 0.05);

        let mut hi = tone(6000.0, RATE, 0.5);
        low_pass(&mut hi, 1000.0);
        assert!(rms(&hi) < 2000.0);
    }

    #[test]
    fn augmentation_is_deterministic_per_seed() {
        let x = tone(300.0, RATE, 0.8);
        let noise = vec![100.0f32; 4000];
        let bank = NoiseBank {
            recordings: vec![&noise],
        };
        let a = augment(&x, &bank, false, &mut StdRng::seed_from_u64(9));
        let b = augment(&x, &bank, false, &mut StdRng::seed_from_u64(9));
        assert_eq!(a, b);
        let c = augment(&x, &bank, false, &mut StdRng::seed_from_u64(10));
        assert_ne!(a, c);
    }

    #[test]
    fn a_clip_is_placed_at_the_end_of_its_window() {
        let mut rng = StdRng::seed_from_u64(3);
        let clip = vec![5000.0f32; 100];
        let out = place_at_end(&clip, 2560, 50, &mut rng, 1.0);
        // 2560 is already whole steps: 2410 of lead-in, the clip, 50 of tail.
        assert_eq!(out.len(), 2560);
        assert_eq!(out[2410], 5000.0);
        assert_eq!(out[2509], 5000.0);
        assert!(out[2409].abs() <= 1.0 && out[2510].abs() <= 1.0);
        // A length that isn't whole steps is padded up at the front, never cut.
        let odd = place_at_end(&vec![5000.0f32; 3000], 1000, 10, &mut rng, 1.0);
        assert_eq!(odd.len(), 3840);
        assert_eq!(odd[3840 - 11], 5000.0);
    }
}
