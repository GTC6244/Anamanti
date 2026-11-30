//! The wake-word classifier and its trainer, in plain Rust.
//!
//! The network is openWakeWord's "dnn" head, the part of a wake word that is
//! actually trained (the feature models are frozen and shared):
//!
//! ```text
//! [16,96] → flatten → Linear(1536→H) → LayerNorm → ReLU
//!         → n × [Linear(H→H) → LayerNorm → ReLU] → Linear(H→1) → sigmoid
//! ```
//!
//! About 50k parameters at H = 32, so gradients are written out by hand and the
//! matrix products go through `matrixmultiply`. Training follows openWakeWord's
//! recipe: weighted binary cross-entropy, Adam, a negative weight that ramps up over
//! training, and hard-example mining (negatives already scored under 0.001 and
//! positives already over 0.999 stop contributing).

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, ensure, Result};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::windows::WindowSource;

/// PyTorch's LayerNorm epsilon, also written into the exported graph.
pub const LN_EPS: f32 = 1e-5;

/// Shape of a classifier: input width, hidden width, and extra hidden blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dims {
    pub input: usize,
    pub hidden: usize,
    pub blocks: usize,
}

impl Dims {
    /// The production shape: openWakeWord's defaults (`layer_size` 32, 1 block).
    pub const DEFAULT: Dims = Dims {
        input: super::features::WINDOW_LEN,
        hidden: 32,
        blocks: 1,
    };

    fn layers(&self) -> Vec<(usize, usize)> {
        let mut l = vec![(self.input, self.hidden)];
        l.extend(std::iter::repeat_n((self.hidden, self.hidden), self.blocks));
        l
    }

    /// Total parameters, in the order [`Mlp::params`] stores them.
    pub fn param_count(&self) -> usize {
        let h = self.hidden;
        self.layers()
            .iter()
            .map(|(i, o)| i * o + o + 2 * h)
            .sum::<usize>()
            + h
            + 1
    }
}

/// Where one hidden layer's parameters live inside the flat vector.
#[derive(Clone, Copy)]
struct LayerAt {
    inp: usize,
    out: usize,
    w: usize, // [inp × out], row-major
    b: usize,
    gamma: usize,
    beta: usize,
}

/// The classifier. All parameters in one flat vector so Adam, checkpoints and the
/// ONNX export each walk a single slice.
#[derive(Clone, Debug, PartialEq)]
pub struct Mlp {
    pub dims: Dims,
    pub params: Vec<f32>,
}

impl Mlp {
    /// PyTorch-style init: weights and biases uniform in ±1/√fan_in, LayerNorm
    /// gains 1 and offsets 0.
    pub fn new(dims: Dims, rng: &mut StdRng) -> Self {
        let mut params = vec![0f32; dims.param_count()];
        let me = Self {
            dims,
            params: Vec::new(),
        };
        for l in me.layout() {
            let bound = 1.0 / (l.inp as f32).sqrt();
            for p in &mut params[l.w..l.b + l.out] {
                *p = rng.gen_range(-bound..bound);
            }
            params[l.gamma..l.gamma + l.out].fill(1.0);
        }
        let (w, b) = me.head();
        let bound = 1.0 / (dims.hidden as f32).sqrt();
        for p in &mut params[w..=b] {
            *p = rng.gen_range(-bound..bound);
        }
        Self { dims, params }
    }

    fn layout(&self) -> Vec<LayerAt> {
        let mut at = 0;
        self.dims
            .layers()
            .into_iter()
            .map(|(inp, out)| {
                let l = LayerAt {
                    inp,
                    out,
                    w: at,
                    b: at + inp * out,
                    gamma: at + inp * out + out,
                    beta: at + inp * out + 2 * out,
                };
                at = l.beta + out;
                l
            })
            .collect()
    }

    /// Offsets of the output layer's `[H]` weights and its bias.
    fn head(&self) -> (usize, usize) {
        let w = self.params_before_head();
        (w, w + self.dims.hidden)
    }

    fn params_before_head(&self) -> usize {
        let h = self.dims.hidden;
        self.dims
            .layers()
            .iter()
            .map(|(i, o)| i * o + o + 2 * h)
            .sum()
    }

    /// Named parameter tensors for the ONNX export, in graph order: per hidden layer
    /// `(W [inp,out], b, gamma, beta)`, then the head `(W [H,1], b)`.
    pub fn tensors(&self) -> (Vec<LayerParams<'_>>, &[f32], f32) {
        let layers = self
            .layout()
            .into_iter()
            .map(|l| LayerParams {
                inp: l.inp,
                out: l.out,
                w: &self.params[l.w..l.b],
                b: &self.params[l.b..l.gamma],
                gamma: &self.params[l.gamma..l.beta],
                beta: &self.params[l.beta..l.beta + l.out],
            })
            .collect();
        let (w, b) = self.head();
        (layers, &self.params[w..b], self.params[b])
    }

    /// Scores for a batch of `n` inputs (row-major `[n × input]`).
    pub fn predict(&self, x: &[f32], n: usize) -> Vec<f32> {
        let cache = self.forward(x, n);
        cache.logits.iter().map(|&z| sigmoid(z)).collect()
    }

    /// One score.
    pub fn score(&self, x: &[f32]) -> f32 {
        self.predict(x, 1)[0]
    }

    fn forward(&self, x: &[f32], n: usize) -> Cache {
        let mut acts: Vec<Vec<f32>> = vec![x.to_vec()];
        let mut xhats = Vec::new();
        let mut inv_std = Vec::new();
        let mut pre_relu = Vec::new();
        for l in self.layout() {
            let input = acts.last().unwrap();
            let mut z = vec![0f32; n * l.out];
            gemm(
                n,
                l.inp,
                l.out,
                input,
                false,
                &self.params[l.w..l.b],
                false,
                &mut z,
                0.0,
            );
            let b = &self.params[l.b..l.gamma];
            let g = &self.params[l.gamma..l.beta];
            let be = &self.params[l.beta..l.beta + l.out];
            let mut xhat = vec![0f32; n * l.out];
            let mut y = vec![0f32; n * l.out];
            let mut istd = vec![0f32; n];
            for r in 0..n {
                let row = &mut z[r * l.out..(r + 1) * l.out];
                for (v, bias) in row.iter_mut().zip(b) {
                    *v += bias;
                }
                let mean = row.iter().sum::<f32>() / l.out as f32;
                let var = row.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / l.out as f32;
                let s = 1.0 / (var + LN_EPS).sqrt();
                istd[r] = s;
                for j in 0..l.out {
                    let h = (row[j] - mean) * s;
                    xhat[r * l.out + j] = h;
                    y[r * l.out + j] = g[j] * h + be[j];
                }
            }
            let a: Vec<f32> = y.iter().map(|&v| v.max(0.0)).collect();
            xhats.push(xhat);
            inv_std.push(istd);
            pre_relu.push(y);
            acts.push(a);
        }
        let (w, b) = self.head();
        let h = self.dims.hidden;
        let mut logits = vec![0f32; n];
        gemm(
            n,
            h,
            1,
            acts.last().unwrap(),
            false,
            &self.params[w..b],
            false,
            &mut logits,
            0.0,
        );
        for z in &mut logits {
            *z += self.params[b];
        }
        Cache {
            acts,
            xhats,
            inv_std,
            pre_relu,
            logits,
        }
    }

    /// Gradient of `Σ_r dlogit[r] · logit_r` with respect to every parameter, given
    /// the forward cache. `dlogit` is the per-example loss gradient at the logit.
    fn backward(&self, cache: &Cache, dlogit: &[f32], n: usize, grad: &mut [f32]) {
        grad.fill(0.0);
        let layout = self.layout();
        let (w, b) = self.head();
        let h = self.dims.hidden;
        let top = cache.acts.last().unwrap();
        // Head: dW = topᵀ·dlogit, db = Σ dlogit, dtop = dlogit·Wᵀ.
        gemm(h, n, 1, top, true, dlogit, false, &mut grad[w..b], 0.0);
        grad[b] = dlogit.iter().sum();
        let mut dact = vec![0f32; n * h];
        gemm(
            n,
            1,
            h,
            dlogit,
            false,
            &self.params[w..b],
            true,
            &mut dact,
            0.0,
        );

        for (k, l) in layout.iter().enumerate().rev() {
            let y = &cache.pre_relu[k];
            let xhat = &cache.xhats[k];
            let istd = &cache.inv_std[k];
            // ReLU.
            for (d, &v) in dact.iter_mut().zip(y) {
                if v <= 0.0 {
                    *d = 0.0;
                }
            }
            // LayerNorm affine.
            let g = &self.params[l.gamma..l.beta];
            for r in 0..n {
                for j in 0..l.out {
                    let i = r * l.out + j;
                    grad[l.gamma + j] += dact[i] * xhat[i];
                    grad[l.beta + j] += dact[i];
                }
            }
            // LayerNorm normalization: dz = istd·(dx̂ − mean(dx̂) − x̂·mean(dx̂·x̂)).
            let mut dz = vec![0f32; n * l.out];
            for (r, &inv) in istd.iter().enumerate().take(n) {
                let s = r * l.out;
                let dxhat: Vec<f32> = (0..l.out).map(|j| dact[s + j] * g[j]).collect();
                let m1 = dxhat.iter().sum::<f32>() / l.out as f32;
                let m2 = (0..l.out).map(|j| dxhat[j] * xhat[s + j]).sum::<f32>() / l.out as f32;
                for j in 0..l.out {
                    dz[s + j] = inv * (dxhat[j] - m1 - xhat[s + j] * m2);
                }
            }
            // Linear.
            let input = &cache.acts[k];
            gemm(
                l.inp,
                n,
                l.out,
                input,
                true,
                &dz,
                false,
                &mut grad[l.w..l.b],
                0.0,
            );
            for r in 0..n {
                for j in 0..l.out {
                    grad[l.b + j] += dz[r * l.out + j];
                }
            }
            if k > 0 {
                let mut dprev = vec![0f32; n * l.inp];
                gemm(
                    n,
                    l.out,
                    l.inp,
                    &dz,
                    false,
                    &self.params[l.w..l.b],
                    true,
                    &mut dprev,
                    0.0,
                );
                dact = dprev;
            }
        }
    }

    /// Serialize parameters (dims header + little-endian f32s).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.params.len() * 4);
        for d in [self.dims.input, self.dims.hidden, self.dims.blocks] {
            out.extend((d as u32).to_le_bytes());
        }
        for p in &self.params {
            out.extend(p.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() >= 12, "truncated classifier");
        let u = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        let dims = Dims {
            input: u(0),
            hidden: u(4),
            blocks: u(8),
        };
        let params: Vec<f32> = bytes[12..]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        ensure!(
            params.len() == dims.param_count(),
            "classifier size mismatch"
        );
        Ok(Self { dims, params })
    }
}

/// One hidden layer's parameters, borrowed for export.
pub struct LayerParams<'a> {
    pub inp: usize,
    pub out: usize,
    pub w: &'a [f32],
    pub b: &'a [f32],
    pub gamma: &'a [f32],
    pub beta: &'a [f32],
}

struct Cache {
    acts: Vec<Vec<f32>>,
    xhats: Vec<Vec<f32>>,
    inv_std: Vec<Vec<f32>>,
    pre_relu: Vec<Vec<f32>>,
    logits: Vec<f32>,
}

pub fn sigmoid(z: f32) -> f32 {
    1.0 / (1.0 + (-z).exp())
}

/// `c = op(a)·op(b) + beta·c`, with `a` `[m×k]` and `b` `[k×n]` after the optional
/// transposes (each stored row-major in its untransposed shape).
#[allow(clippy::too_many_arguments)]
fn gemm(
    m: usize,
    k: usize,
    n: usize,
    a: &[f32],
    ta: bool,
    b: &[f32],
    tb: bool,
    c: &mut [f32],
    beta: f32,
) {
    debug_assert_eq!(a.len(), m * k);
    debug_assert_eq!(b.len(), k * n);
    debug_assert_eq!(c.len(), m * n);
    let (rsa, csa) = if ta { (1, m as isize) } else { (k as isize, 1) };
    let (rsb, csb) = if tb { (1, k as isize) } else { (n as isize, 1) };
    // SAFETY: the strides describe exactly the slices' row-major layouts checked above.
    unsafe {
        matrixmultiply::sgemm(
            m,
            k,
            n,
            1.0,
            a.as_ptr(),
            rsa,
            csa,
            b.as_ptr(),
            rsb,
            csb,
            beta,
            c.as_mut_ptr(),
            n as isize,
            1,
        );
    }
}

/// Training knobs. Defaults follow openWakeWord's, scaled to a household-sized set.
#[derive(Debug, Clone)]
pub struct TrainConfig {
    pub dims: Dims,
    pub steps: usize,
    pub batch_pos: usize,
    pub batch_neg: usize,
    pub lr: f32,
    /// The weight on negatives ramps linearly from 1 to this over training.
    pub max_negative_weight: f32,
    pub seed: u64,
}

impl Default for TrainConfig {
    fn default() -> Self {
        Self {
            dims: Dims::DEFAULT,
            steps: 12_000,
            batch_pos: 128,
            batch_neg: 384,
            lr: 1e-3,
            // Tuned on stand-in household voices (2026-11-29): 200 made the model
            // over-cautious once household near-miss recordings were added, 30 too lax.
            max_negative_weight: 80.0,
            seed: 1,
        }
    }
}

/// Weighted window sources the trainer samples batches from.
pub struct TrainSet<'a> {
    pub positives: Vec<(&'a dyn WindowSource, f32)>,
    pub negatives: Vec<(&'a dyn WindowSource, f32)>,
}

impl TrainSet<'_> {
    fn draw(sources: &[(&dyn WindowSource, f32)], rng: &mut StdRng, out: &mut [f32]) {
        let total: f32 = sources.iter().map(|(_, w)| w).sum();
        let mut pick = rng.gen_range(0.0..total);
        for (src, w) in sources {
            if pick < *w {
                src.read(rng.gen_range(0..src.rows()), out);
                return;
            }
            pick -= w;
        }
        let (src, _) = sources.last().unwrap();
        src.read(rng.gen_range(0..src.rows()), out);
    }
}

/// Adam optimizer state.
#[derive(Clone)]
struct Adam {
    m: Vec<f32>,
    v: Vec<f32>,
    t: i32,
}

impl Adam {
    fn new(n: usize) -> Self {
        Self {
            m: vec![0.0; n],
            v: vec![0.0; n],
            t: 0,
        }
    }

    fn step(&mut self, params: &mut [f32], grad: &[f32], lr: f32) {
        const B1: f32 = 0.9;
        const B2: f32 = 0.999;
        const EPS: f32 = 1e-8;
        self.t += 1;
        let c1 = 1.0 - B1.powi(self.t);
        let c2 = 1.0 - B2.powi(self.t);
        for i in 0..params.len() {
            self.m[i] = B1 * self.m[i] + (1.0 - B1) * grad[i];
            self.v[i] = B2 * self.v[i] + (1.0 - B2) * grad[i] * grad[i];
            params[i] -= lr * (self.m[i] / c1) / ((self.v[i] / c2).sqrt() + EPS);
        }
    }
}

/// Learning rate at `step`: 5% linear warm-up, then cosine decay to 1% of peak.
fn lr_at(cfg: &TrainConfig, step: usize) -> f32 {
    let warm = (cfg.steps / 20).max(1);
    if step < warm {
        return cfg.lr * (step + 1) as f32 / warm as f32;
    }
    let t = (step - warm) as f32 / (cfg.steps - warm).max(1) as f32;
    let min = cfg.lr * 0.01;
    min + (cfg.lr - min) * 0.5 * (1.0 + (std::f32::consts::PI * t).cos())
}

/// A resumable trainer: everything needed to continue after a Core restart.
pub struct Trainer {
    pub cfg: TrainConfig,
    pub net: Mlp,
    adam: Adam,
    pub step: usize,
    rng: StdRng,
}

/// What one training step reports.
#[derive(Debug, Clone, Copy)]
pub struct StepStats {
    pub loss: f32,
    /// Examples that still contributed after hard-example mining.
    pub hard: usize,
}

impl Trainer {
    pub fn new(cfg: TrainConfig) -> Self {
        let mut rng = StdRng::seed_from_u64(cfg.seed);
        let net = Mlp::new(cfg.dims, &mut rng);
        let adam = Adam::new(net.params.len());
        Self {
            cfg,
            net,
            adam,
            step: 0,
            rng,
        }
    }

    pub fn done(&self) -> bool {
        self.step >= self.cfg.steps
    }

    /// One batch: draw, forward, mine hard examples, backward, Adam.
    pub fn step(&mut self, set: &TrainSet) -> Result<StepStats> {
        ensure!(
            set.positives.iter().any(|(s, w)| s.rows() > 0 && *w > 0.0)
                && set.negatives.iter().any(|(s, w)| s.rows() > 0 && *w > 0.0),
            "training needs both positive and negative windows"
        );
        let positives: Vec<_> = set
            .positives
            .iter()
            .filter(|(s, w)| s.rows() > 0 && *w > 0.0)
            .copied()
            .collect();
        let negatives: Vec<_> = set
            .negatives
            .iter()
            .filter(|(s, w)| s.rows() > 0 && *w > 0.0)
            .copied()
            .collect();
        let d = self.cfg.dims.input;
        let n = self.cfg.batch_pos + self.cfg.batch_neg;
        let mut x = vec![0f32; n * d];
        for r in 0..n {
            let row = &mut x[r * d..(r + 1) * d];
            if r < self.cfg.batch_pos {
                TrainSet::draw(&positives, &mut self.rng, row);
            } else {
                TrainSet::draw(&negatives, &mut self.rng, row);
            }
        }
        let progress = self.step as f32 / self.cfg.steps.max(1) as f32;
        let neg_w = 1.0 + (self.cfg.max_negative_weight - 1.0) * progress;

        let cache = self.net.forward(&x, n);
        let mut dlogit = vec![0f32; n];
        let mut loss = 0.0;
        let mut weight_sum = 0.0;
        let mut hard = 0;
        for (r, (&logit, d)) in cache.logits.iter().zip(dlogit.iter_mut()).enumerate() {
            let p = sigmoid(logit);
            let positive = r < self.cfg.batch_pos;
            let keep = if positive { p < 0.999 } else { p >= 0.001 };
            if !keep {
                continue;
            }
            hard += 1;
            let (y, w) = if positive { (1.0, 1.0) } else { (0.0, neg_w) };
            *d = w * (p - y);
            let pc = p.clamp(1e-7, 1.0 - 1e-7);
            loss -= w * (y * pc.ln() + (1.0 - y) * (1.0 - pc).ln());
            weight_sum += w;
        }
        if weight_sum > 0.0 {
            for g in &mut dlogit {
                *g /= weight_sum;
            }
            loss /= weight_sum;
            let mut grad = vec![0f32; self.net.params.len()];
            self.net.backward(&cache, &dlogit, n, &mut grad);
            let lr = lr_at(&self.cfg, self.step);
            self.adam.step(&mut self.net.params, &grad, lr);
        }
        self.step += 1;
        Ok(StepStats { loss, hard })
    }

    /// Run to the end (or until `cancel`), calling `on_step` after each step.
    pub fn run(
        &mut self,
        set: &TrainSet,
        cancel: &AtomicBool,
        mut on_step: impl FnMut(&Trainer, StepStats),
    ) -> Result<()> {
        while !self.done() {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            let stats = self.step(set)?;
            on_step(self, stats);
        }
        Ok(())
    }

    /// Checkpoint: config-independent state (step, rng-free) for resuming.
    pub fn checkpoint(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend((self.step as u64).to_le_bytes());
        out.extend(self.adam.t.to_le_bytes());
        let net = self.net.to_bytes();
        out.extend((net.len() as u64).to_le_bytes());
        out.extend(net);
        for v in self.adam.m.iter().chain(&self.adam.v) {
            out.extend(v.to_le_bytes());
        }
        out
    }

    /// Resume from [`checkpoint`](Self::checkpoint). The RNG restarts from a seed
    /// derived from the step, so a resumed run is deterministic too.
    pub fn resume(cfg: TrainConfig, bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() >= 20, "truncated checkpoint");
        let step = u64::from_le_bytes(bytes[0..8].try_into().unwrap()) as usize;
        let t = i32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let net_len = u64::from_le_bytes(bytes[12..20].try_into().unwrap()) as usize;
        ensure!(bytes.len() >= 20 + net_len, "truncated checkpoint");
        let net = Mlp::from_bytes(&bytes[20..20 + net_len])?;
        ensure!(
            net.dims == cfg.dims,
            "checkpoint is for a different network shape"
        );
        let rest: Vec<f32> = bytes[20 + net_len..]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        let n = net.params.len();
        ensure!(rest.len() == 2 * n, "checkpoint optimizer size mismatch");
        let adam = Adam {
            m: rest[..n].to_vec(),
            v: rest[n..].to_vec(),
            t,
        };
        let rng = StdRng::seed_from_u64(cfg.seed ^ (step as u64).wrapping_mul(0x9E37_79B9));
        Ok(Self {
            cfg,
            net,
            adam,
            step,
            rng,
        })
    }
}

/// Score every row of a source, `batch` at a time.
pub fn score_all(net: &Mlp, src: &dyn WindowSource) -> Vec<f32> {
    const BATCH: usize = 256;
    let d = net.dims.input;
    let mut out = Vec::with_capacity(src.rows());
    let mut x = vec![0f32; BATCH * d];
    let mut start = 0;
    while start < src.rows() {
        let n = BATCH.min(src.rows() - start);
        for r in 0..n {
            src.read(start + r, &mut x[r * d..(r + 1) * d]);
        }
        out.extend(net.predict(&x[..n * d], n));
        start += n;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rows(Vec<Vec<f32>>);
    impl WindowSource for Rows {
        fn rows(&self) -> usize {
            self.0.len()
        }
        fn read(&self, i: usize, out: &mut [f32]) {
            out.copy_from_slice(&self.0[i]);
        }
    }

    const TINY: Dims = Dims {
        input: 6,
        hidden: 4,
        blocks: 1,
    };

    #[test]
    fn param_count_matches_openwakeword_default() {
        // (1536·32 + 32 + 2·32) + (32·32 + 32 + 2·32) + (32 + 1).
        assert_eq!(Dims::DEFAULT.param_count(), 49_248 + 1_120 + 33);
    }

    #[test]
    fn gradients_match_finite_differences() {
        let mut rng = StdRng::seed_from_u64(7);
        let net = Mlp::new(TINY, &mut rng);
        let n = 3;
        let x: Vec<f32> = (0..n * TINY.input)
            .map(|_| rng.gen_range(-2.0..2.0))
            .collect();
        let y = [1.0f32, 0.0, 1.0];
        // Loss = mean BCE; dL/dlogit = (p − y)/n.
        let loss = |m: &Mlp| -> f64 {
            m.predict(&x, n)
                .iter()
                .zip(y)
                .map(|(&p, y)| {
                    let p = f64::from(p);
                    -(f64::from(y) * p.ln() + (1.0 - f64::from(y)) * (1.0 - p).ln())
                })
                .sum::<f64>()
                / n as f64
        };
        let cache = net.forward(&x, n);
        let dlogit: Vec<f32> = cache
            .logits
            .iter()
            .zip(y)
            .map(|(&z, y)| (sigmoid(z) - y) / n as f32)
            .collect();
        let mut grad = vec![0f32; net.params.len()];
        net.backward(&cache, &dlogit, n, &mut grad);

        // f32 forward passes put central differences' noise floor near 5e-5, so a
        // gradient passes when it is within that absolutely or 1% relatively.
        let h = 1e-3f32;
        let mut worst = 0f64;
        for (i, &analytic) in grad.iter().enumerate() {
            let mut plus = net.clone();
            plus.params[i] += h;
            let mut minus = net.clone();
            minus.params[i] -= h;
            let numeric = (loss(&plus) - loss(&minus)) / (2.0 * f64::from(h));
            let analytic = f64::from(analytic);
            let diff = (numeric - analytic).abs();
            let err = (diff - 1e-4).max(0.0) / (numeric.abs() + analytic.abs() + 1e-12);
            worst = worst.max(err);
        }
        assert!(worst < 1e-2, "worst relative gradient error {worst}");
    }

    #[test]
    fn learns_to_separate_two_clouds() {
        let mut rng = StdRng::seed_from_u64(3);
        let mut cloud = |center: f32| -> Rows {
            Rows(
                (0..400)
                    .map(|_| {
                        (0..TINY.input)
                            .map(|_| center + rng.gen_range(-1.0..1.0))
                            .collect()
                    })
                    .collect(),
            )
        };
        let pos = cloud(1.0);
        let neg = cloud(-1.0);
        let set = TrainSet {
            positives: vec![(&pos, 1.0)],
            negatives: vec![(&neg, 1.0)],
        };
        let mut t = Trainer::new(TrainConfig {
            dims: TINY,
            steps: 400,
            batch_pos: 16,
            batch_neg: 16,
            max_negative_weight: 5.0,
            ..TrainConfig::default()
        });
        t.run(&set, &AtomicBool::new(false), |_, _| {}).unwrap();
        let p = score_all(&t.net, &pos);
        let q = score_all(&t.net, &neg);
        let recall = p.iter().filter(|&&s| s > 0.5).count() as f32 / p.len() as f32;
        let fa = q.iter().filter(|&&s| s > 0.5).count() as f32 / q.len() as f32;
        assert!(recall > 0.97 && fa < 0.03, "recall {recall} fa {fa}");
    }

    #[test]
    fn a_resumed_trainer_continues_where_it_stopped() {
        let cfg = TrainConfig {
            dims: TINY,
            steps: 10,
            batch_pos: 4,
            batch_neg: 4,
            ..TrainConfig::default()
        };
        let pos = Rows(vec![vec![1.0; 6]; 8]);
        let neg = Rows(vec![vec![-1.0; 6]; 8]);
        let set = TrainSet {
            positives: vec![(&pos, 1.0)],
            negatives: vec![(&neg, 1.0)],
        };
        let mut t = Trainer::new(cfg.clone());
        for _ in 0..4 {
            t.step(&set).unwrap();
        }
        let resumed = Trainer::resume(cfg.clone(), &t.checkpoint()).unwrap();
        assert_eq!(resumed.step, 4);
        assert_eq!(resumed.net, t.net);
        assert_eq!(resumed.adam.m, t.adam.m);
        assert!(Trainer::resume(
            TrainConfig {
                dims: Dims { hidden: 8, ..TINY },
                ..cfg
            },
            &t.checkpoint()
        )
        .is_err());
    }

    #[test]
    fn cancel_stops_training() {
        let pos = Rows(vec![vec![1.0; 6]; 4]);
        let neg = Rows(vec![vec![-1.0; 6]; 4]);
        let set = TrainSet {
            positives: vec![(&pos, 1.0)],
            negatives: vec![(&neg, 1.0)],
        };
        let mut t = Trainer::new(TrainConfig {
            dims: TINY,
            steps: 100,
            batch_pos: 2,
            batch_neg: 2,
            ..TrainConfig::default()
        });
        let cancel = AtomicBool::new(false);
        let err = t
            .run(&set, &cancel, |t, _| {
                if t.step == 5 {
                    cancel.store(true, Ordering::Relaxed);
                }
            })
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        assert_eq!(t.step, 5);
    }

    #[test]
    fn weights_round_trip() {
        let net = Mlp::new(TINY, &mut StdRng::seed_from_u64(1));
        assert_eq!(Mlp::from_bytes(&net.to_bytes()).unwrap(), net);
    }
}
