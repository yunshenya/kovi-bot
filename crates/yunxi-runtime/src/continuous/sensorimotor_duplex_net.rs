// SPDX-License-Identifier: GPL-3.0-only
//! #31 全双工滑窗时序自注意力感觉运动反射网（`NeuralFullDuplexSensorimotorNet`，3,222 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Full-Duplex Turn-Taking（Skantze, 2021）+ Attention Is All You Need（§3.1–§3.5）**：
//!   在高频多模态/语音流中，人脑绝不会因为一声 80ms 咳嗽或关门声误打断自己；
//!   本模块维护最近最多 6 帧高频感觉滑窗，叠加毫秒级 `continuous_time_encoding(dt_s)` 送入 4 头因果
//!   `TransformerEncoderBlock`（2,176 参数），精确区分“单帧瞬时尖峰噪声” vs “对方持续开口重迭打断”，
//!   并同步将硬件电量/机身温度映射为 `#22` 生理疲惫本体感受驱动。

#![allow(clippy::needless_range_loop)]

use super::attention_core::{
    ATTN_D_MODEL, TRANSFORMER_BLOCK_PARAM_COUNT, TransformerBlockGrads, TransformerEncoderBlock,
    continuous_time_encoding,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const SENSORIMOTOR_SCHEMA_VERSION: u32 = 2;
pub const SM_IN_DIM: usize = 12;
pub const SM_FUSE_IN: usize = ATTN_D_MODEL + SM_IN_DIM; // 28
pub const SM_HIDDEN: usize = 24;
pub const SM_OUT_DIM: usize = 6; // [barge_in_yield, backchannel_nod, orienting_reflex, interoceptive_fatigue, gaze_lock, motor_expressivity]

pub const SENSORIMOTOR_PARAM_COUNT: usize = (ATTN_D_MODEL * SM_IN_DIM + ATTN_D_MODEL) // w_tok, b_tok = 208
    + TRANSFORMER_BLOCK_PARAM_COUNT // window_transformer = 2,176
    + (SM_HIDDEN * SM_FUSE_IN + SM_HIDDEN) // w1, b1 = 696
    + (SM_OUT_DIM * SM_HIDDEN + SM_OUT_DIM); // w2, b2 = 150 -> total 3,230

const MAX_WINDOW_FRAMES: usize = 6;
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
    vec![0.0; ATTN_D_MODEL * SM_IN_DIM]
}

fn default_b_tok() -> Vec<f64> {
    vec![0.0; ATTN_D_MODEL]
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SensorimotorTelemetry {
    pub user_vad_energy: f64,
    pub speech_overlap_ms: u64,
    pub self_speaking: bool,
    pub acoustic_novelty: f64,
    pub visual_motion: f64,
    pub gaze_contact: f64,
    pub battery_level: f64,
    pub thermal_load: f64,
    pub social_urgency: f64,
    pub circadian_energy: f64,
    pub is_group: bool,
    pub mood_arousal: f64,
}

impl Default for SensorimotorTelemetry {
    fn default() -> Self {
        Self {
            user_vad_energy: 0.0,
            speech_overlap_ms: 0,
            self_speaking: false,
            acoustic_novelty: 0.0,
            visual_motion: 0.0,
            gaze_contact: 0.5,
            battery_level: 1.0,
            thermal_load: 0.25,
            social_urgency: 0.2,
            circadian_energy: 0.7,
            is_group: false,
            mood_arousal: 0.45,
        }
    }
}

pub fn build_sensorimotor_features(t: &SensorimotorTelemetry) -> [f64; SM_IN_DIM] {
    [
        t.user_vad_energy.clamp(0.0, 1.0),
        ((t.speech_overlap_ms as f64) / 600.0).clamp(0.0, 1.5),
        if t.self_speaking { 1.0 } else { 0.0 },
        t.acoustic_novelty.clamp(0.0, 1.0),
        t.visual_motion.clamp(0.0, 1.0),
        t.gaze_contact.clamp(0.0, 1.0),
        t.battery_level.clamp(0.0, 1.0),
        t.thermal_load.clamp(0.0, 1.0),
        t.social_urgency.clamp(0.0, 1.0),
        t.circadian_energy.clamp(0.0, 1.0),
        if t.is_group { 1.0 } else { 0.0 },
        t.mood_arousal.clamp(0.0, 1.0),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SensorimotorReflexOutput {
    pub barge_in_yield_prob: f64,
    pub backchannel_nod_prob: f64,
    pub orienting_reflex_prob: f64,
    pub interoceptive_fatigue_drive: f64,
    pub gaze_lock_strength: f64,
    pub motor_expressivity: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SensorimotorTrainSample {
    #[serde(default)]
    pub window_frames: Vec<[f64; SM_IN_DIM]>,
    #[serde(default)]
    pub dt_secs: Vec<f64>,
    pub x: [f64; SM_IN_DIM],
    pub target: [f64; SM_OUT_DIM],
}

struct SmGrads {
    w_tok: Vec<f64>,
    b_tok: Vec<f64>,
    tb: TransformerBlockGrads,
    w1: Vec<f64>,
    b1: Vec<f64>,
    w2: Vec<f64>,
    b2: Vec<f64>,
}

impl SmGrads {
    fn zeros() -> Self {
        Self {
            w_tok: vec![0.0; ATTN_D_MODEL * SM_IN_DIM],
            b_tok: vec![0.0; ATTN_D_MODEL],
            tb: TransformerBlockGrads::zeros(),
            w1: vec![0.0; SM_HIDDEN * SM_FUSE_IN],
            b1: vec![0.0; SM_HIDDEN],
            w2: vec![0.0; SM_OUT_DIM * SM_HIDDEN],
            b2: vec![0.0; SM_OUT_DIM],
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

/// `#31 NeuralFullDuplexSensorimotorNet`（3,230 参数纯 Rust 微时序滑窗因果 Transformer 反射网）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralFullDuplexSensorimotorNet {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default = "default_w_tok")]
    pub w_tok: Vec<f64>,
    #[serde(default = "default_b_tok")]
    pub b_tok: Vec<f64>,
    #[serde(default)]
    pub window_transformer: TransformerEncoderBlock,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub model_version: u64,
    pub total_reflex_steps: u64,
    pub total_barge_in_yields: u64,
    pub total_orienting_reflexes: u64,
    pub total_online_updates: u64,
    #[serde(default)]
    pub recent_frames: VecDeque<(i64, [f64; SM_IN_DIM])>,
    #[serde(default)]
    pub last_reflex: Option<SensorimotorReflexOutput>,
    #[serde(default)]
    pub online_samples: Vec<SensorimotorTrainSample>,
}

impl Default for NeuralFullDuplexSensorimotorNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1231)
    }
}

impl NeuralFullDuplexSensorimotorNet {
    pub fn param_count(&self) -> usize {
        self.w_tok.len()
            + self.b_tok.len()
            + self.window_transformer.param_count()
            + self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
    }

    pub fn ensure_transformer_upgraded(&mut self) {
        if self.schema_version < SENSORIMOTOR_SCHEMA_VERSION {
            let steps = self.total_reflex_steps;
            let yields = self.total_barge_in_yields;
            let orients = self.total_orienting_reflexes;
            *self = Self::bootstrapped(2026_1231);
            self.total_reflex_steps = steps;
            self.total_barge_in_yields = yields;
            self.total_orienting_reflexes = orients;
        }
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x534d_4433_3100_0002;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        Self {
            schema_version: SENSORIMOTOR_SCHEMA_VERSION,
            w_tok: init_mat(ATTN_D_MODEL, SM_IN_DIM, &mut s),
            b_tok: vec![0.0; ATTN_D_MODEL],
            window_transformer: TransformerEncoderBlock::init_seeded(seed.wrapping_add(53)),
            w1: init_mat(SM_HIDDEN, SM_FUSE_IN, &mut s),
            b1: vec![0.0; SM_HIDDEN],
            w2: init_mat(SM_OUT_DIM, SM_HIDDEN, &mut s),
            b2: vec![-0.8, -0.5, -0.8, -1.0, 0.0, 0.0],
            model_version: 0,
            total_reflex_steps: 0,
            total_barge_in_yields: 0,
            total_orienting_reflexes: 0,
            total_online_updates: 0,
            recent_frames: VecDeque::new(),
            last_reflex: None,
            online_samples: Vec::new(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_sensorimotor_dataset();
        for epoch in 0..700 {
            let lr = if epoch < 350 { 0.48 } else { 0.22 };
            let _ = net.train_epoch(&data, lr, 2e-4);
        }
        net.model_version = 1;
        net.schema_version = SENSORIMOTOR_SCHEMA_VERSION;
        net
    }

    fn encode_window_tokens(
        &self,
        seq: &[[f64; SM_IN_DIM]],
        dt_secs: &[f64],
    ) -> (Vec<[f64; ATTN_D_MODEL]>, Vec<[f64; ATTN_D_MODEL]>) {
        let mut pre = Vec::with_capacity(seq.len());
        let mut toks = Vec::with_capacity(seq.len());
        for (i, x) in seq.iter().enumerate() {
            let dt = dt_secs
                .get(i)
                .copied()
                .unwrap_or(((seq.len().saturating_sub(1 + i)) as f64) * 0.15);
            let te = continuous_time_encoding(dt);
            let mut p = [0.0_f64; ATTN_D_MODEL];
            let mut t = [0.0_f64; ATTN_D_MODEL];
            for r in 0..ATTN_D_MODEL {
                let mut acc = self.b_tok[r];
                let row = r * SM_IN_DIM;
                for c in 0..SM_IN_DIM {
                    acc += self.w_tok[row + c] * x[c];
                }
                p[r] = acc;
                t[r] = silu(acc) + 0.25 * te[r];
            }
            pre.push(p);
            toks.push(t);
        }
        (pre, toks)
    }

    pub fn forward_window_probs(
        &self,
        seq: &[[f64; SM_IN_DIM]],
        dt_secs: &[f64],
        cur_x: &[f64; SM_IN_DIM],
    ) -> [f64; SM_OUT_DIM] {
        let (_, toks) = self.encode_window_tokens(seq, dt_secs);
        let pooled = self
            .window_transformer
            .encode_pooled(&toks, false, true, true);
        let mut fuse = [0.0_f64; SM_FUSE_IN];
        fuse[..ATTN_D_MODEL].copy_from_slice(&pooled);
        fuse[ATTN_D_MODEL..].copy_from_slice(cur_x);

        let mut h = [0.0_f64; SM_HIDDEN];
        for r in 0..SM_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * SM_FUSE_IN;
            for c in 0..SM_FUSE_IN {
                acc += self.w1[row + c] * fuse[c];
            }
            h[r] = silu(acc);
        }
        let mut out = [0.0_f64; SM_OUT_DIM];
        for o in 0..SM_OUT_DIM {
            let mut acc = self.b2[o];
            let row = o * SM_HIDDEN;
            for r in 0..SM_HIDDEN {
                acc += self.w2[row + r] * h[r];
            }
            out[o] = sigmoid(acc);
        }
        out
    }

    /// 结合最近高频滑窗（保留 3 秒内最多 6 帧，超期自动清窗防止陈旧帧干扰）执行因果自注意力反射。
    pub fn step_reflex_at(
        &mut self,
        now_ms: i64,
        telemetry: &SensorimotorTelemetry,
    ) -> SensorimotorReflexOutput {
        let x = build_sensorimotor_features(telemetry);
        while let Some(&(ts, _)) = self.recent_frames.front() {
            if now_ms.saturating_sub(ts) > 3_000 || self.recent_frames.len() >= MAX_WINDOW_FRAMES {
                self.recent_frames.pop_front();
            } else {
                break;
            }
        }
        self.recent_frames.push_back((now_ms, x));
        let seq: Vec<[f64; SM_IN_DIM]> = self.recent_frames.iter().map(|(_, f)| *f).collect();
        let dts: Vec<f64> = self
            .recent_frames
            .iter()
            .map(|(ts, _)| (now_ms.saturating_sub(*ts) as f64 / 1000.0).max(0.0))
            .collect();
        let p = self.forward_window_probs(&seq, &dts, &x);
        let out = SensorimotorReflexOutput {
            barge_in_yield_prob: p[0],
            backchannel_nod_prob: p[1],
            orienting_reflex_prob: p[2],
            interoceptive_fatigue_drive: p[3],
            gaze_lock_strength: p[4],
            motor_expressivity: p[5],
        };
        self.total_reflex_steps = self.total_reflex_steps.saturating_add(1);
        if out.barge_in_yield_prob >= 0.58 {
            self.total_barge_in_yields = self.total_barge_in_yields.saturating_add(1);
        }
        if out.orienting_reflex_prob >= 0.62 {
            self.total_orienting_reflexes = self.total_orienting_reflexes.saturating_add(1);
        }
        self.last_reflex = Some(out);
        out
    }

    pub fn step_reflex(&mut self, telemetry: &SensorimotorTelemetry) -> SensorimotorReflexOutput {
        let next_ts = self
            .recent_frames
            .back()
            .map(|(t, _)| *t + 10_000)
            .unwrap_or(10_000);
        self.step_reflex_at(next_ts, telemetry)
    }

    pub fn record_online_feedback(
        &mut self,
        telemetry: &SensorimotorTelemetry,
        target: [f64; SM_OUT_DIM],
    ) {
        let x = build_sensorimotor_features(telemetry);
        let window_frames: Vec<[f64; SM_IN_DIM]> =
            self.recent_frames.iter().map(|(_, f)| *f).collect();
        let sample = SensorimotorTrainSample {
            window_frames,
            dt_secs: Vec::new(),
            x,
            target,
        };
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    fn loss_and_grads_internal(&self, sample: &SensorimotorTrainSample) -> (f64, SmGrads) {
        let mut g = SmGrads::zeros();
        let mut seq = sample.window_frames.clone();
        seq.push(sample.x);
        let mut dts = sample.dt_secs.clone();
        while dts.len() < seq.len() {
            let rem = seq.len() - 1 - dts.len();
            dts.push((rem as f64) * 0.15);
        }
        let (pre_tok, toks) = self.encode_window_tokens(&seq, &dts);
        let cache = self
            .window_transformer
            .forward_with_cache(&toks, false, true, true);

        let mut fuse = [0.0_f64; SM_FUSE_IN];
        fuse[..ATTN_D_MODEL].copy_from_slice(&cache.pooled);
        fuse[ATTN_D_MODEL..].copy_from_slice(&sample.x);

        let mut pre = [0.0_f64; SM_HIDDEN];
        let mut h = [0.0_f64; SM_HIDDEN];
        for r in 0..SM_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * SM_FUSE_IN;
            for c in 0..SM_FUSE_IN {
                acc += self.w1[row + c] * fuse[c];
            }
            pre[r] = acc;
            h[r] = silu(acc);
        }
        let mut loss = 0.0;
        let mut dz = [0.0_f64; SM_OUT_DIM];
        for o in 0..SM_OUT_DIM {
            let mut z = self.b2[o];
            let row = o * SM_HIDDEN;
            for r in 0..SM_HIDDEN {
                z += self.w2[row + r] * h[r];
            }
            let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
            let y = sample.target[o].clamp(0.0, 1.0);
            loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) / (SM_OUT_DIM as f64);
            dz[o] = (p - y) / (SM_OUT_DIM as f64);
        }

        let mut dh = [0.0_f64; SM_HIDDEN];
        for o in 0..SM_OUT_DIM {
            g.b2[o] = dz[o];
            let row = o * SM_HIDDEN;
            for r in 0..SM_HIDDEN {
                g.w2[row + r] = dz[o] * h[r];
                dh[r] += dz[o] * self.w2[row + r];
            }
        }
        let mut d_pooled = [0.0_f64; ATTN_D_MODEL];
        for r in 0..SM_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            g.b1[r] = dpre;
            let row = r * SM_FUSE_IN;
            for c in 0..SM_FUSE_IN {
                g.w1[row + c] = dpre * fuse[c];
            }
            for d in 0..ATTN_D_MODEL {
                d_pooled[d] += dpre * self.w1[row + d];
            }
        }
        let dx_toks = self
            .window_transformer
            .backward_from_pooled_grad_with_input(&cache, &d_pooled, &mut g.tb);
        for (i, xi) in seq.iter().enumerate() {
            for r in 0..ATTN_D_MODEL {
                let dpre = dx_toks[i][r] * silu_deriv(pre_tok[i][r]);
                g.b_tok[r] += dpre;
                let row = r * SM_IN_DIM;
                for c in 0..SM_IN_DIM {
                    g.w_tok[row + c] += dpre * xi[c];
                }
            }
        }
        (loss, g)
    }

    pub fn eval_loss(&self, samples: &[SensorimotorTrainSample]) -> f64 {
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
        samples: &[SensorimotorTrainSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        let mut acc = SmGrads::zeros();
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
        self.window_transformer
            .apply_grads(&acc.tb, lr, weight_decay);
        apply(&mut self.w1, &acc.w1, weight_decay);
        apply(&mut self.b1, &acc.b1, 0.0);
        apply(&mut self.w2, &acc.w2, weight_decay);
        apply(&mut self.b2, &acc.b2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }
}

pub fn bootstrap_sensorimotor_dataset() -> Vec<SensorimotorTrainSample> {
    let f = build_sensorimotor_features;
    let quiet_speaking = f(&SensorimotorTelemetry {
        user_vad_energy: 0.05,
        self_speaking: true,
        gaze_contact: 0.80,
        ..Default::default()
    });
    let brief_cough_spike = f(&SensorimotorTelemetry {
        user_vad_energy: 0.72,
        speech_overlap_ms: 90,
        self_speaking: true,
        acoustic_novelty: 0.55,
        gaze_contact: 0.78,
        ..Default::default()
    });
    let sustained_barge_mid = f(&SensorimotorTelemetry {
        user_vad_energy: 0.82,
        speech_overlap_ms: 240,
        self_speaking: true,
        gaze_contact: 0.85,
        social_urgency: 0.65,
        ..Default::default()
    });
    let sustained_barge_now = f(&SensorimotorTelemetry {
        user_vad_energy: 0.88,
        speech_overlap_ms: 400,
        self_speaking: true,
        gaze_contact: 0.85,
        social_urgency: 0.70,
        circadian_energy: 0.75,
        mood_arousal: 0.55,
        ..Default::default()
    });

    vec![
        // 1. 连续多帧重迭打断 → 高置信立即收声让话权
        SensorimotorTrainSample {
            window_frames: vec![quiet_speaking, sustained_barge_mid],
            dt_secs: vec![0.35, 0.15, 0.0],
            x: sustained_barge_now,
            target: [0.95, 0.25, 0.35, 0.08, 0.90, 0.45],
        },
        // 2. 单帧直接传入高重迭打断（API 单次调用兼容）
        SensorimotorTrainSample {
            window_frames: vec![],
            dt_secs: vec![0.0],
            x: sustained_barge_now,
            target: [0.92, 0.25, 0.35, 0.08, 0.90, 0.45],
        },
        // 3. 瞬时 90ms 咳嗽/关门声后迅速回落 → 绝不误打断！
        SensorimotorTrainSample {
            window_frames: vec![quiet_speaking, brief_cough_spike],
            dt_secs: vec![0.30, 0.12, 0.0],
            x: quiet_speaking,
            target: [0.06, 0.12, 0.28, 0.08, 0.82, 0.68],
        },
        // 4. 专注倾听对方长段倾诉 → 轻点头附和 + 高视线专注
        SensorimotorTrainSample {
            window_frames: vec![],
            dt_secs: vec![0.0],
            x: f(&SensorimotorTelemetry {
                user_vad_energy: 0.72,
                self_speaking: false,
                gaze_contact: 0.90,
                circadian_energy: 0.78,
                mood_arousal: 0.52,
                ..Default::default()
            }),
            target: [0.08, 0.88, 0.20, 0.08, 0.94, 0.62],
        },
        // 5. 突发巨响/画面剧烈异动 → 本能转头定向反射
        SensorimotorTrainSample {
            window_frames: vec![],
            dt_secs: vec![0.0],
            x: f(&SensorimotorTelemetry {
                user_vad_energy: 0.10,
                acoustic_novelty: 0.92,
                visual_motion: 0.85,
                gaze_contact: 0.20,
                social_urgency: 0.65,
                circadian_energy: 0.72,
                mood_arousal: 0.75,
                ..Default::default()
            }),
            target: [0.28, 0.10, 0.95, 0.10, 0.55, 0.80],
        },
        // 6. 硬件低电量(12%) + 机身发热(86%) → 强烈本体疲惫驱动
        SensorimotorTrainSample {
            window_frames: vec![],
            dt_secs: vec![0.0],
            x: f(&SensorimotorTelemetry {
                battery_level: 0.12,
                thermal_load: 0.86,
                circadian_energy: 0.35,
                gaze_contact: 0.55,
                mood_arousal: 0.30,
                ..Default::default()
            }),
            target: [0.18, 0.22, 0.18, 0.94, 0.48, 0.20],
        },
        // 7. 多人嘈杂背景音 → 克制不误触发
        SensorimotorTrainSample {
            window_frames: vec![],
            dt_secs: vec![0.0],
            x: f(&SensorimotorTelemetry {
                user_vad_energy: 0.45,
                speech_overlap_ms: 120,
                self_speaking: false,
                acoustic_novelty: 0.40,
                visual_motion: 0.50,
                gaze_contact: 0.15,
                is_group: true,
                circadian_energy: 0.70,
                ..Default::default()
            }),
            target: [0.20, 0.14, 0.42, 0.12, 0.22, 0.25],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensorimotor_analytical_gradients_match_finite_differences() {
        let net = NeuralFullDuplexSensorimotorNet::init_seeded(1231);
        assert_eq!(net.param_count(), SENSORIMOTOR_PARAM_COUNT);
        let sample = &bootstrap_sensorimotor_dataset()[0];
        let (_, g) = net.loss_and_grads_internal(sample);
        let eps = 1e-5;

        for idx in [0usize, 41, g.w_tok.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_tok[idx] += eps;
            m.w_tok[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w_tok[idx] - num).abs() < 1e-5, "w_tok[{idx}]");
        }
        for idx in [0usize, 73, g.tb.w_q.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.window_transformer.w_q[idx] += eps;
            m.window_transformer.w_q[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.tb.w_q[idx] - num).abs() < 1e-5, "tb.w_q[{idx}]");
        }
        for idx in [0usize, 55, g.w1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w1[idx] - num).abs() < 1e-5, "w1[{idx}]");
        }
    }

    #[test]
    fn sensorimotor_distinguishes_brief_cough_from_sustained_barge_in() {
        let mut net = NeuralFullDuplexSensorimotorNet::bootstrapped(2026_1231);

        // 1. 瞬时咳嗽尖峰后迅速静默 → 不误触发打断
        let _ = net.step_reflex_at(
            1_000,
            &SensorimotorTelemetry {
                user_vad_energy: 0.05,
                self_speaking: true,
                gaze_contact: 0.80,
                ..Default::default()
            },
        );
        let _ = net.step_reflex_at(
            1_150,
            &SensorimotorTelemetry {
                user_vad_energy: 0.72,
                speech_overlap_ms: 90,
                self_speaking: true,
                acoustic_novelty: 0.55,
                gaze_contact: 0.78,
                ..Default::default()
            },
        );
        let after_cough = net.step_reflex_at(
            1_300,
            &SensorimotorTelemetry {
                user_vad_energy: 0.05,
                self_speaking: true,
                gaze_contact: 0.80,
                ..Default::default()
            },
        );
        assert!(
            after_cough.barge_in_yield_prob < 0.25,
            "cough={after_cough:?}"
        );

        // 2. 持续多帧重迭打断 → 高置信收声让话权
        let _ = net.step_reflex_at(
            6_000,
            &SensorimotorTelemetry {
                user_vad_energy: 0.82,
                speech_overlap_ms: 240,
                self_speaking: true,
                gaze_contact: 0.85,
                social_urgency: 0.65,
                ..Default::default()
            },
        );
        let barge = net.step_reflex_at(
            6_150,
            &SensorimotorTelemetry {
                user_vad_energy: 0.88,
                speech_overlap_ms: 400,
                self_speaking: true,
                gaze_contact: 0.85,
                social_urgency: 0.70,
                ..Default::default()
            },
        );
        assert!(barge.barge_in_yield_prob > 0.75, "barge={barge:?}");

        // 3. 硬件低电过热 → 本体疲惫驱动
        let low_batt = net.step_reflex_at(
            12_000,
            &SensorimotorTelemetry {
                battery_level: 0.10,
                thermal_load: 0.88,
                circadian_energy: 0.30,
                ..Default::default()
            },
        );
        assert!(low_batt.interoceptive_fatigue_drive > 0.75 && low_batt.motor_expressivity < 0.40);
    }
}
