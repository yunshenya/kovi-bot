// SPDX-License-Identifier: GPL-3.0-only
//! #30 背外侧前额叶工作记忆集合自注意力 PBWM 门控网（`NeuralWorkingMemoryGateNet`，3,092 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **PBWM（O'Reilly & Frank, 2006）+ 杏仁核情绪巩固（McGaugh, 2004）**：
//!   动态判定每条召回记忆应保持清晰（`Vivid`）、自然泛黄模糊（`Fuzzy`）或淡忘过滤（`Faded`）；
//! - **Attention Is All You Need（§3.2）双向集合多头自注意力（Set Self-Attention）**：
//!   将 Hopfield 召回的全部候选记忆作为一个无序集合同时送入 4 头 `TransformerEncoderBlock`（2,176 参数），
//!   让候选记忆彼此可见——实现人脑的**侧抑制（Lateral Inhibition）**：高情感显著大事在集合注意力中自然压制
//!   同期重复/琐碎记忆，同时结合跨话题新奇度激发“对了突然想起…”联想。

#![allow(clippy::needless_range_loop)]

use super::attention_core::{
    ATTN_D_MODEL, TRANSFORMER_BLOCK_PARAM_COUNT, TransformerBlockGrads, TransformerEncoderBlock,
};
use serde::{Deserialize, Serialize};

pub const WM_GATE_SCHEMA_VERSION: u32 = 2;
pub const WM_GATE_IN_DIM: usize = 10;
pub const WM_GATE_FUSE_IN: usize = ATTN_D_MODEL + WM_GATE_IN_DIM; // 26
pub const WM_GATE_HIDDEN: usize = 24;
pub const WM_GATE_OUT_DIM: usize = 4; // [input_gate, retention_clarity, spontaneous_assoc, decay_resistance]

pub const WM_GATE_PARAM_COUNT: usize = (ATTN_D_MODEL * WM_GATE_IN_DIM + ATTN_D_MODEL) // w_tok, b_tok = 176
    + TRANSFORMER_BLOCK_PARAM_COUNT // set_transformer = 2,176
    + (WM_GATE_HIDDEN * WM_GATE_FUSE_IN + WM_GATE_HIDDEN) // w1, b1 = 648
    + (WM_GATE_OUT_DIM * WM_GATE_HIDDEN + WM_GATE_OUT_DIM); // w2, b2 = 100 -> total 3,100

const MAX_ONLINE_SAMPLES: usize = 96;

#[inline]
fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x.clamp(-24.0, 24.0)).exp())
}

#[inline]
fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

#[inline]
fn silu_deriv(x: f64) -> f64 {
    let s = sigmoid(x);
    s * (1.0 + x * (1.0 - s))
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

fn default_w_tok() -> Vec<f64> {
    vec![0.0; ATTN_D_MODEL * WM_GATE_IN_DIM]
}

fn default_b_tok() -> Vec<f64> {
    vec![0.0; ATTN_D_MODEL]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryClarityTier {
    Vivid,
    Fuzzy,
    Faded,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkingMemoryGateDecision {
    pub input_gate: f64,
    pub retention_clarity: f64,
    pub spontaneous_assoc: f64,
    pub decay_resistance: f64,
    pub clarity_tier: MemoryClarityTier,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WmGateTrainSample {
    /// 候选记忆集合（逐条互相通过 Set Self-Attention 竞争侧抑制）
    pub items: Vec<[f64; WM_GATE_IN_DIM]>,
    pub targets: Vec<[f64; WM_GATE_OUT_DIM]>,
}

#[allow(clippy::too_many_arguments)]
pub fn build_wm_gate_features(
    semantic_sim: f64,
    trace_strength: f64,
    emotional_salience_abs: f64,
    recall_count: u32,
    age_hours: f64,
    stability: f64,
    room_specific: bool,
    topic_shift_novelty: f64,
    energy: f64,
    arousal: f64,
) -> [f64; WM_GATE_IN_DIM] {
    [
        semantic_sim.clamp(0.0, 1.0),
        trace_strength.clamp(0.0, 1.0),
        emotional_salience_abs.clamp(0.0, 1.0),
        ((1.0 + recall_count as f64).ln() / 3.0).clamp(0.0, 1.5),
        ((1.0 + age_hours.max(0.0)).ln() / 6.0).clamp(0.0, 1.8),
        stability.clamp(0.0, 1.0),
        if room_specific { 1.0 } else { 0.0 },
        topic_shift_novelty.clamp(0.0, 1.0),
        energy.clamp(0.0, 1.0),
        arousal.clamp(0.0, 1.0),
    ]
}

struct WmGrads {
    w_tok: Vec<f64>,
    b_tok: Vec<f64>,
    tb: TransformerBlockGrads,
    w1: Vec<f64>,
    b1: Vec<f64>,
    w2: Vec<f64>,
    b2: Vec<f64>,
}

impl WmGrads {
    fn zeros() -> Self {
        Self {
            w_tok: vec![0.0; ATTN_D_MODEL * WM_GATE_IN_DIM],
            b_tok: vec![0.0; ATTN_D_MODEL],
            tb: TransformerBlockGrads::zeros(),
            w1: vec![0.0; WM_GATE_HIDDEN * WM_GATE_FUSE_IN],
            b1: vec![0.0; WM_GATE_HIDDEN],
            w2: vec![0.0; WM_GATE_OUT_DIM * WM_GATE_HIDDEN],
            b2: vec![0.0; WM_GATE_OUT_DIM],
        }
    }

    fn add_assign(&mut self, o: &Self) {
        let acc = |a: &mut [f64], b: &[f64]| {
            for (x, &y) in a.iter_mut().zip(b) {
                *x += y;
            }
        };
        acc(&mut self.w_tok, &o.w_tok);
        acc(&mut self.b_tok, &o.b_tok);
        self.tb.add_assign(&o.tb);
        acc(&mut self.w1, &o.w1);
        acc(&mut self.b1, &o.b1);
        acc(&mut self.w2, &o.w2);
        acc(&mut self.b2, &o.b2);
    }
}

/// `#30 NeuralWorkingMemoryGateNet`（3,100 参数纯 Rust 集合自注意力 PBWM 工作记忆门控网）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralWorkingMemoryGateNet {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default = "default_w_tok")]
    pub w_tok: Vec<f64>,
    #[serde(default = "default_b_tok")]
    pub b_tok: Vec<f64>,
    #[serde(default)]
    pub set_transformer: TransformerEncoderBlock,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub model_version: u64,
    pub total_evaluations: u64,
    pub total_fuzzy_recalls: u64,
    pub total_faded_filtered: u64,
    pub total_spontaneous_assocs: u64,
    pub total_online_updates: u64,
    #[serde(default)]
    pub online_samples: Vec<WmGateTrainSample>,
}

impl Default for NeuralWorkingMemoryGateNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1230)
    }
}

impl NeuralWorkingMemoryGateNet {
    pub fn param_count(&self) -> usize {
        self.w_tok.len()
            + self.b_tok.len()
            + self.set_transformer.param_count()
            + self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
    }

    pub fn ensure_transformer_upgraded(&mut self) {
        if self.schema_version < WM_GATE_SCHEMA_VERSION {
            let ev = self.total_evaluations;
            let fz = self.total_fuzzy_recalls;
            let fd = self.total_faded_filtered;
            let sa = self.total_spontaneous_assocs;
            *self = Self::bootstrapped(2026_1230);
            self.total_evaluations = ev;
            self.total_fuzzy_recalls = fz;
            self.total_faded_filtered = fd;
            self.total_spontaneous_assocs = sa;
        }
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x574d_4733_3000_0002;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        Self {
            schema_version: WM_GATE_SCHEMA_VERSION,
            w_tok: init_mat(ATTN_D_MODEL, WM_GATE_IN_DIM, &mut s),
            b_tok: vec![0.0; ATTN_D_MODEL],
            set_transformer: TransformerEncoderBlock::init_seeded(seed.wrapping_add(43)),
            w1: init_mat(WM_GATE_HIDDEN, WM_GATE_FUSE_IN, &mut s),
            b1: vec![0.0; WM_GATE_HIDDEN],
            w2: init_mat(WM_GATE_OUT_DIM, WM_GATE_HIDDEN, &mut s),
            b2: vec![0.0, 0.2, -0.8, 0.0],
            model_version: 0,
            total_evaluations: 0,
            total_fuzzy_recalls: 0,
            total_faded_filtered: 0,
            total_spontaneous_assocs: 0,
            total_online_updates: 0,
            online_samples: Vec::new(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_wm_gate_dataset();
        for epoch in 0..700 {
            let lr = if epoch < 350 { 0.45 } else { 0.20 };
            let _ = net.train_epoch(&data, lr, 1.5e-4);
        }
        net.model_version = 1;
        net.schema_version = WM_GATE_SCHEMA_VERSION;
        net
    }

    fn encode_set_tokens(
        &self,
        items: &[[f64; WM_GATE_IN_DIM]],
    ) -> (Vec<[f64; ATTN_D_MODEL]>, Vec<[f64; ATTN_D_MODEL]>) {
        let mut pre = Vec::with_capacity(items.len());
        let mut toks = Vec::with_capacity(items.len());
        for x in items {
            let mut p = [0.0_f64; ATTN_D_MODEL];
            let mut t = [0.0_f64; ATTN_D_MODEL];
            for r in 0..ATTN_D_MODEL {
                let mut acc = self.b_tok[r];
                let row = r * WM_GATE_IN_DIM;
                for c in 0..WM_GATE_IN_DIM {
                    acc += self.w_tok[row + c] * x[c];
                }
                p[r] = acc;
                t[r] = silu(acc);
            }
            pre.push(p);
            toks.push(t);
        }
        (pre, toks)
    }

    pub fn forward_batch_probs(
        &self,
        items: &[[f64; WM_GATE_IN_DIM]],
    ) -> Vec<[f64; WM_GATE_OUT_DIM]> {
        if items.is_empty() {
            return Vec::new();
        }
        let (_, toks) = self.encode_set_tokens(items);
        // 双向无位置偏置集合自注意力（permutation-equivariant Set Attention）
        let cache = self
            .set_transformer
            .forward_with_cache(&toks, false, false, false);
        let mut results = Vec::with_capacity(items.len());
        for (i, x) in items.iter().enumerate() {
            let mut fuse = [0.0_f64; WM_GATE_FUSE_IN];
            fuse[..ATTN_D_MODEL].copy_from_slice(&cache.h2[i]);
            fuse[ATTN_D_MODEL..].copy_from_slice(x);
            let mut h = [0.0_f64; WM_GATE_HIDDEN];
            for r in 0..WM_GATE_HIDDEN {
                let mut acc = self.b1[r];
                let row = r * WM_GATE_FUSE_IN;
                for c in 0..WM_GATE_FUSE_IN {
                    acc += self.w1[row + c] * fuse[c];
                }
                h[r] = silu(acc);
            }
            let mut out = [0.0_f64; WM_GATE_OUT_DIM];
            for o in 0..WM_GATE_OUT_DIM {
                let mut acc = self.b2[o];
                let row = o * WM_GATE_HIDDEN;
                for r in 0..WM_GATE_HIDDEN {
                    acc += self.w2[row + r] * h[r];
                }
                out[o] = sigmoid(acc);
            }
            results.push(out);
        }
        results
    }

    /// 集合级批量门控：全部候选记忆在 Multi-Head Set Self-Attention 内互相竞争与侧抑制。
    pub fn evaluate_batch(
        &mut self,
        items: &[[f64; WM_GATE_IN_DIM]],
    ) -> Vec<WorkingMemoryGateDecision> {
        let probs = self.forward_batch_probs(items);
        probs
            .into_iter()
            .map(|p| {
                let tier = if p[0] < 0.34 || p[1] < 0.32 {
                    self.total_faded_filtered = self.total_faded_filtered.saturating_add(1);
                    MemoryClarityTier::Faded
                } else if p[1] < 0.68 {
                    self.total_fuzzy_recalls = self.total_fuzzy_recalls.saturating_add(1);
                    MemoryClarityTier::Fuzzy
                } else {
                    MemoryClarityTier::Vivid
                };
                if p[2] >= 0.62 {
                    self.total_spontaneous_assocs = self.total_spontaneous_assocs.saturating_add(1);
                }
                self.total_evaluations = self.total_evaluations.saturating_add(1);
                WorkingMemoryGateDecision {
                    input_gate: p[0],
                    retention_clarity: p[1],
                    spontaneous_assoc: p[2],
                    decay_resistance: p[3],
                    clarity_tier: tier,
                }
            })
            .collect()
    }

    pub fn evaluate_trace(&mut self, x: &[f64; WM_GATE_IN_DIM]) -> WorkingMemoryGateDecision {
        self.evaluate_batch(std::slice::from_ref(x))
            .into_iter()
            .next()
            .unwrap_or(WorkingMemoryGateDecision {
                input_gate: 0.5,
                retention_clarity: 0.5,
                spontaneous_assoc: 0.2,
                decay_resistance: 0.5,
                clarity_tier: MemoryClarityTier::Fuzzy,
            })
    }

    pub fn record_online_feedback(
        &mut self,
        items: Vec<[f64; WM_GATE_IN_DIM]>,
        targets: Vec<[f64; WM_GATE_OUT_DIM]>,
    ) {
        if items.is_empty() || items.len() != targets.len() {
            return;
        }
        let sample = WmGateTrainSample { items, targets };
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    fn loss_and_grads_internal(&self, sample: &WmGateTrainSample) -> (f64, WmGrads) {
        let mut g = WmGrads::zeros();
        let n_items = sample.items.len().min(sample.targets.len());
        if n_items == 0 {
            return (0.0, g);
        }
        let items = &sample.items[..n_items];
        let (pre_tok, toks) = self.encode_set_tokens(items);
        let cache = self
            .set_transformer
            .forward_with_cache(&toks, false, false, false);

        let inv_m = 1.0 / ((n_items * WM_GATE_OUT_DIM) as f64);
        let mut loss = 0.0;
        let mut dh2 = vec![[0.0_f64; ATTN_D_MODEL]; n_items];

        for i in 0..n_items {
            let mut fuse = [0.0_f64; WM_GATE_FUSE_IN];
            fuse[..ATTN_D_MODEL].copy_from_slice(&cache.h2[i]);
            fuse[ATTN_D_MODEL..].copy_from_slice(&items[i]);
            let mut pre = [0.0_f64; WM_GATE_HIDDEN];
            let mut h = [0.0_f64; WM_GATE_HIDDEN];
            for r in 0..WM_GATE_HIDDEN {
                let mut acc = self.b1[r];
                let row = r * WM_GATE_FUSE_IN;
                for c in 0..WM_GATE_FUSE_IN {
                    acc += self.w1[row + c] * fuse[c];
                }
                pre[r] = acc;
                h[r] = silu(acc);
            }
            let mut dz = [0.0_f64; WM_GATE_OUT_DIM];
            for o in 0..WM_GATE_OUT_DIM {
                let mut z = self.b2[o];
                let row = o * WM_GATE_HIDDEN;
                for r in 0..WM_GATE_HIDDEN {
                    z += self.w2[row + r] * h[r];
                }
                let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
                let y = sample.targets[i][o].clamp(0.0, 1.0);
                loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) * inv_m;
                dz[o] = (p - y) * inv_m;
            }
            let mut dh = [0.0_f64; WM_GATE_HIDDEN];
            for o in 0..WM_GATE_OUT_DIM {
                g.b2[o] += dz[o];
                let row = o * WM_GATE_HIDDEN;
                for r in 0..WM_GATE_HIDDEN {
                    g.w2[row + r] += dz[o] * h[r];
                    dh[r] += dz[o] * self.w2[row + r];
                }
            }
            for r in 0..WM_GATE_HIDDEN {
                let dpre = dh[r] * silu_deriv(pre[r]);
                g.b1[r] += dpre;
                let row = r * WM_GATE_FUSE_IN;
                for c in 0..WM_GATE_FUSE_IN {
                    g.w1[row + c] += dpre * fuse[c];
                }
                for d in 0..ATTN_D_MODEL {
                    dh2[i][d] += dpre * self.w1[row + d];
                }
            }
        }

        let dx_toks = self
            .set_transformer
            .backward_from_sequence_grad(&cache, &dh2, &mut g.tb);
        for (i, x) in items.iter().enumerate() {
            for r in 0..ATTN_D_MODEL {
                let dpre = dx_toks[i][r] * silu_deriv(pre_tok[i][r]);
                g.b_tok[r] += dpre;
                let row = r * WM_GATE_IN_DIM;
                for c in 0..WM_GATE_IN_DIM {
                    g.w_tok[row + c] += dpre * x[c];
                }
            }
        }
        (loss, g)
    }

    pub fn eval_loss(&self, samples: &[WmGateTrainSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples
            .iter()
            .map(|s| self.loss_and_grads_internal(s).0)
            .sum::<f64>()
            / (samples.len() as f64)
    }

    pub fn train_epoch(
        &mut self,
        samples: &[WmGateTrainSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        let mut acc = WmGrads::zeros();
        for s in samples {
            let (l, g) = self.loss_and_grads_internal(s);
            total += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                *wi = *wi * (1.0 - lr * wd) - lr * (gi * inv_n).clamp(-3.0, 3.0);
            }
        };
        apply(&mut self.w_tok, &acc.w_tok, weight_decay);
        apply(&mut self.b_tok, &acc.b_tok, 0.0);
        acc.tb.scale(inv_n);
        self.set_transformer.apply_grads(&acc.tb, lr, weight_decay);
        apply(&mut self.w1, &acc.w1, weight_decay);
        apply(&mut self.b1, &acc.b1, 0.0);
        apply(&mut self.w2, &acc.w2, weight_decay);
        apply(&mut self.b2, &acc.b2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }
}

pub fn bootstrap_wm_gate_dataset() -> Vec<WmGateTrainSample> {
    let f_recent = build_wm_gate_features(0.86, 0.85, 0.60, 2, 1.5, 0.78, true, 0.2, 0.75, 0.55);
    let f_emo_old =
        build_wm_gate_features(0.72, 0.80, 0.92, 3, 240.0, 0.85, true, 0.45, 0.65, 0.60);
    let f_fuzzy = build_wm_gate_features(0.62, 0.55, 0.22, 1, 120.0, 0.48, true, 0.55, 0.65, 0.45);
    let f_faded = build_wm_gate_features(0.24, 0.28, 0.08, 0, 336.0, 0.22, true, 0.70, 0.50, 0.35);
    let f_assoc = build_wm_gate_features(0.68, 0.78, 0.75, 2, 72.0, 0.75, true, 0.88, 0.78, 0.62);
    let f_self = build_wm_gate_features(0.75, 0.82, 0.45, 5, 168.0, 0.92, false, 0.20, 0.70, 0.45);
    let f_night_mid =
        build_wm_gate_features(0.55, 0.48, 0.25, 0, 96.0, 0.42, true, 0.40, 0.18, 0.25);
    let f_noise = build_wm_gate_features(0.15, 0.50, 0.15, 0, 4.0, 0.40, true, 0.85, 0.70, 0.50);

    vec![
        // 集合样本 1：高情感大事 + 模糊琐事 + 淡忘噪音同框竞争（侧抑制）
        WmGateTrainSample {
            items: vec![f_emo_old, f_fuzzy, f_faded],
            targets: vec![
                [0.92, 0.86, 0.62, 0.95],
                [0.64, 0.52, 0.48, 0.42],
                [0.12, 0.14, 0.08, 0.15],
            ],
        },
        // 集合样本 2：近期对话 + 跨话题自发联想 + 近期无关噪音
        WmGateTrainSample {
            items: vec![f_recent, f_assoc, f_noise],
            targets: vec![
                [0.95, 0.92, 0.18, 0.84],
                [0.85, 0.74, 0.88, 0.82],
                [0.14, 0.42, 0.10, 0.28],
            ],
        },
        // 集合样本 3：自我背景稳定记忆 + 深夜模糊琐事
        WmGateTrainSample {
            items: vec![f_self, f_night_mid],
            targets: vec![[0.88, 0.88, 0.20, 0.90], [0.54, 0.46, 0.25, 0.36]],
        },
        // 单条退化场景（确保单条评估同样精准）
        WmGateTrainSample {
            items: vec![f_emo_old],
            targets: vec![[0.92, 0.86, 0.62, 0.95]],
        },
        WmGateTrainSample {
            items: vec![f_fuzzy],
            targets: vec![[0.64, 0.52, 0.48, 0.42]],
        },
        WmGateTrainSample {
            items: vec![f_faded],
            targets: vec![[0.12, 0.14, 0.08, 0.15]],
        },
        WmGateTrainSample {
            items: vec![f_assoc],
            targets: vec![[0.85, 0.74, 0.88, 0.82]],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm_gate_analytical_gradients_match_finite_differences() {
        let net = NeuralWorkingMemoryGateNet::init_seeded(1230);
        assert_eq!(net.param_count(), WM_GATE_PARAM_COUNT);
        let sample = &bootstrap_wm_gate_dataset()[0];
        let (_, g) = net.loss_and_grads_internal(sample);
        let eps = 1e-5;

        for idx in [0usize, 33, g.w_tok.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_tok[idx] += eps;
            m.w_tok[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w_tok[idx] - num).abs() < 1e-5, "w_tok[{idx}]");
        }
        for idx in [0usize, 59, g.tb.w_q.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.set_transformer.w_q[idx] += eps;
            m.set_transformer.w_q[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.tb.w_q[idx] - num).abs() < 1e-5, "tb.w_q[{idx}]");
        }
        for idx in [0usize, 41, g.w1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w1[idx] - num).abs() < 1e-5, "w1[{idx}]");
        }
    }

    #[test]
    fn wm_gate_preserves_emotional_memories_and_fades_old_trivia() {
        let mut net = NeuralWorkingMemoryGateNet::bootstrapped(2026_1230);
        let data = bootstrap_wm_gate_dataset();

        let batch = net.evaluate_batch(&data[0].items);
        assert_eq!(batch[0].clarity_tier, MemoryClarityTier::Vivid);
        assert!(batch[0].decay_resistance > 0.80);
        assert_eq!(batch[1].clarity_tier, MemoryClarityTier::Fuzzy);
        assert_eq!(batch[2].clarity_tier, MemoryClarityTier::Faded);

        let batch2 = net.evaluate_batch(&data[1].items);
        assert!(batch2[1].spontaneous_assoc > 0.70, "assoc={:?}", batch2[1]);
    }
}
