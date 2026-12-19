// SPDX-License-Identifier: GPL-3.0-only
//! #30 背外侧前额叶工作记忆 PBWM 门控与情绪加权衰减遗忘网（`NeuralWorkingMemoryGateNet`，纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **PBWM（O'Reilly & Frank, 2006, Prefrontal Cortex–Basal Ganglia Working Memory）**：
//!   人脑既不是“全塞上下文过目不忘”，也不是“滑出窗口瞬间失忆”，而是由前额叶-基底节门控决定
//!   哪些记忆痕进入工作记忆、哪些已自然泛黄模糊（“好像是前两天提过？”）、哪些琐碎细节应当自然遗忘；
//! - **杏仁核情绪记忆巩固（McGaugh, 2004）**：
//!   高情感显著度的大事（如让你委屈/开心/生病/关键约定）具备极强抗衰减能力，即使隔很多天依然清晰；
//!   普通琐事随时间自然滑入“模糊回想”或淡出，并支持低门槛跨话题“对了突然想起…”联想激发。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};

pub const WM_GATE_IN_DIM: usize = 10;
pub const WM_GATE_HIDDEN: usize = 24;
pub const WM_GATE_OUT_DIM: usize = 4; // [input_gate, retention_clarity, spontaneous_assoc, decay_resistance]

pub const WM_GATE_PARAM_COUNT: usize =
    (WM_GATE_HIDDEN * WM_GATE_IN_DIM + WM_GATE_HIDDEN) // 264
    + (WM_GATE_OUT_DIM * WM_GATE_HIDDEN + WM_GATE_OUT_DIM); // 100 -> total 364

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

/// 记忆清晰度层级（取代死板二值过滤）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryClarityTier {
    /// 清晰铭记（情绪大事或近期高频回忆）
    Vivid,
    /// 人类自然模糊记忆（“隐约记得好像……”）
    Fuzzy,
    /// 自然淡忘（不再强塞进工作记忆）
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
    pub x: [f64; WM_GATE_IN_DIM],
    pub target: [f64; WM_GATE_OUT_DIM],
}

/// 构造 10 维工作记忆门控输入向量。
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

/// `#30 NeuralWorkingMemoryGateNet`（364 参数纯 Rust 前额叶工作记忆门控网）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralWorkingMemoryGateNet {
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
        self.w1.len() + self.b1.len() + self.w2.len() + self.b2.len()
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x574d_4733_3000_0001;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        Self {
            w1: init_mat(WM_GATE_HIDDEN, WM_GATE_IN_DIM, &mut s),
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
        for epoch in 0..900 {
            let lr = if epoch < 450 { 0.55 } else { 0.28 };
            let _ = net.train_epoch(&data, lr, 1.5e-4);
        }
        net.model_version = 1;
        net
    }

    pub fn forward_probs(&self, x: &[f64; WM_GATE_IN_DIM]) -> [f64; WM_GATE_OUT_DIM] {
        let mut h = [0.0_f64; WM_GATE_HIDDEN];
        for r in 0..WM_GATE_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * WM_GATE_IN_DIM;
            for c in 0..WM_GATE_IN_DIM {
                acc += self.w1[row + c] * x[c];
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
        out
    }

    pub fn evaluate_trace(&mut self, x: &[f64; WM_GATE_IN_DIM]) -> WorkingMemoryGateDecision {
        let p = self.forward_probs(x);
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
    }

    pub fn record_online_feedback(
        &mut self,
        x: [f64; WM_GATE_IN_DIM],
        target: [f64; WM_GATE_OUT_DIM],
    ) {
        let sample = WmGateTrainSample { x, target };
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    pub fn loss_and_grads(
        &self,
        sample: &WmGateTrainSample,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut pre = [0.0_f64; WM_GATE_HIDDEN];
        let mut h = [0.0_f64; WM_GATE_HIDDEN];
        for r in 0..WM_GATE_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * WM_GATE_IN_DIM;
            for c in 0..WM_GATE_IN_DIM {
                acc += self.w1[row + c] * sample.x[c];
            }
            pre[r] = acc;
            h[r] = silu(acc);
        }
        let mut loss = 0.0;
        let mut dz = [0.0_f64; WM_GATE_OUT_DIM];
        for o in 0..WM_GATE_OUT_DIM {
            let mut z = self.b2[o];
            let row = o * WM_GATE_HIDDEN;
            for r in 0..WM_GATE_HIDDEN {
                z += self.w2[row + r] * h[r];
            }
            let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
            let y = sample.target[o].clamp(0.0, 1.0);
            loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) / (WM_GATE_OUT_DIM as f64);
            dz[o] = (p - y) / (WM_GATE_OUT_DIM as f64);
        }
        let mut gw2 = vec![0.0; WM_GATE_OUT_DIM * WM_GATE_HIDDEN];
        let mut gb2 = vec![0.0; WM_GATE_OUT_DIM];
        let mut dh = [0.0_f64; WM_GATE_HIDDEN];
        for o in 0..WM_GATE_OUT_DIM {
            gb2[o] = dz[o];
            let row = o * WM_GATE_HIDDEN;
            for r in 0..WM_GATE_HIDDEN {
                gw2[row + r] = dz[o] * h[r];
                dh[r] += dz[o] * self.w2[row + r];
            }
        }
        let mut gw1 = vec![0.0; WM_GATE_HIDDEN * WM_GATE_IN_DIM];
        let mut gb1 = vec![0.0; WM_GATE_HIDDEN];
        for r in 0..WM_GATE_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            gb1[r] = dpre;
            let row = r * WM_GATE_IN_DIM;
            for c in 0..WM_GATE_IN_DIM {
                gw1[row + c] = dpre * sample.x[c];
            }
        }
        (loss, gw1, gb1, gw2, gb2)
    }

    pub fn eval_loss(&self, samples: &[WmGateTrainSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples.iter().map(|s| self.loss_and_grads(s).0).sum::<f64>() / (samples.len() as f64)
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
        let (mut aw1, mut ab1, mut aw2, mut ab2) = (
            vec![0.0; self.w1.len()],
            vec![0.0; self.b1.len()],
            vec![0.0; self.w2.len()],
            vec![0.0; self.b2.len()],
        );
        for s in samples {
            let (l, g1, gb1, g2, gb2) = self.loss_and_grads(s);
            total += l;
            for (a, b) in aw1.iter_mut().zip(&g1) { *a += *b; }
            for (a, b) in ab1.iter_mut().zip(&gb1) { *a += *b; }
            for (a, b) in aw2.iter_mut().zip(&g2) { *a += *b; }
            for (a, b) in ab2.iter_mut().zip(&gb2) { *a += *b; }
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                *wi = *wi * (1.0 - lr * wd) - lr * (gi * inv_n).clamp(-3.0, 3.0);
            }
        };
        apply(&mut self.w1, &aw1, weight_decay);
        apply(&mut self.b1, &ab1, 0.0);
        apply(&mut self.w2, &aw2, weight_decay);
        apply(&mut self.b2, &ab2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }
}

pub fn bootstrap_wm_gate_dataset() -> Vec<WmGateTrainSample> {
    let mk = |sim: f64,
              strn: f64,
              emo: f64,
              rec: u32,
              age_h: f64,
              stab: f64,
              room: bool,
              novel: f64,
              en: f64,
              ar: f64,
              target: [f64; WM_GATE_OUT_DIM]|
     -> WmGateTrainSample {
        WmGateTrainSample {
            x: build_wm_gate_features(sim, strn, emo, rec, age_h, stab, room, novel, en, ar),
            target,
        }
    };

    vec![
        // 1. 刚发生不久的高相关私聊记忆 → 清晰铭记
        mk(0.86, 0.85, 0.60, 2, 1.5, 0.78, true, 0.2, 0.75, 0.55, [0.95, 0.92, 0.18, 0.84]),
        // 2. 隔了 10 天但高情感显著大事（杏仁核强化巩固）→ 依然高清晰 + 强抗遗忘
        mk(0.72, 0.80, 0.92, 3, 240.0, 0.85, true, 0.45, 0.65, 0.60, [0.92, 0.86, 0.62, 0.95]),
        // 3. 隔了 5 天的普通日常琐事，语义中度相关 → 进入工作记忆但自然偏“模糊记得”
        mk(0.62, 0.55, 0.22, 1, 120.0, 0.48, true, 0.55, 0.65, 0.45, [0.64, 0.52, 0.48, 0.42]),
        // 4. 隔了 14 天的无情绪低相关小事 → 自然淡忘过滤（不装精准数据库）
        mk(0.24, 0.28, 0.08, 0, 336.0, 0.22, true, 0.70, 0.50, 0.35, [0.12, 0.14, 0.08, 0.15]),
        // 5. 跨话题“对了突然想起…”：高新奇度 + 中高语义桥接 + 较强稳定记忆 → 激发自发联想
        mk(0.68, 0.78, 0.75, 2, 72.0, 0.75, true, 0.88, 0.78, 0.62, [0.85, 0.74, 0.88, 0.82]),
        // 6. 公共自我背景记忆（稳定度极高）→ 稳健清晰
        mk(0.75, 0.82, 0.45, 5, 168.0, 0.92, false, 0.20, 0.70, 0.45, [0.88, 0.88, 0.20, 0.90]),
        // 7. 深夜疲惫状态下的中等远期琐事 → 清晰度进一步柔化模糊
        mk(0.55, 0.48, 0.25, 0, 96.0, 0.42, true, 0.40, 0.18, 0.25, [0.54, 0.46, 0.25, 0.36]),
        // 8. 语义几乎不相关的近期噪音 → 门控拦截
        mk(0.15, 0.50, 0.15, 0, 4.0, 0.40, true, 0.85, 0.70, 0.50, [0.14, 0.42, 0.10, 0.28]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm_gate_analytical_gradients_match_finite_differences() {
        let net = NeuralWorkingMemoryGateNet::init_seeded(1230);
        assert_eq!(net.param_count(), WM_GATE_PARAM_COUNT);
        let sample = &bootstrap_wm_gate_dataset()[1];
        let (_, gw1, gb1, gw2, gb2) = net.loss_and_grads(sample);
        let eps = 1e-5;

        for idx in [0usize, 33, gw1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gw1[idx] - num).abs() < 1e-5, "w1[{idx}]");
        }
        for idx in [0usize, 10, gb1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.b1[idx] += eps;
            m.b1[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gb1[idx] - num).abs() < 1e-5, "b1[{idx}]");
        }
        for idx in [0usize, 25, gw2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gw2[idx] - num).abs() < 1e-5, "w2[{idx}]");
        }
        for idx in [0usize, 2, gb2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.b2[idx] += eps;
            m.b2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gb2[idx] - num).abs() < 1e-5, "b2[{idx}]");
        }
    }

    #[test]
    fn wm_gate_preserves_emotional_memories_and_fades_old_trivia() {
        let mut net = NeuralWorkingMemoryGateNet::bootstrapped(2026_1230);
        let data = bootstrap_wm_gate_dataset();

        let emotional_old = net.evaluate_trace(&data[1].x);
        let fuzzy_mid = net.evaluate_trace(&data[2].x);
        let faded_trivia = net.evaluate_trace(&data[3].x);
        let assoc = net.evaluate_trace(&data[4].x);

        assert_eq!(emotional_old.clarity_tier, MemoryClarityTier::Vivid);
        assert!(emotional_old.decay_resistance > 0.80);
        assert_eq!(fuzzy_mid.clarity_tier, MemoryClarityTier::Fuzzy);
        assert_eq!(faded_trivia.clarity_tier, MemoryClarityTier::Faded);
        assert!(assoc.spontaneous_assoc > 0.70);
    }
}
