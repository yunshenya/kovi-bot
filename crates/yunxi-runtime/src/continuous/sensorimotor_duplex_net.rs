// SPDX-License-Identifier: GPL-3.0-only
//! #31 全双工感觉运动反射与硬件本体感受闭环网（`NeuralFullDuplexSensorimotorNet`，纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Full-Duplex Conversational Turn-Taking（Skantze, 2021）**：
//!   在实时语音通话与未来硬件具身场景中，人脑不会等一整段音频播完才反应，而是通过毫秒级脑干-皮层反射
//!   同步处理“对方开口打断瞬间收声让话权（Barge-In Yield）”“边听边轻点头附和（Backchannel）”“异响/画面晃动转头注视（Orienting Reflex）”；
//! - **Damasio Interoception（本体感受与生理稳态）**：
//!   把真实硬件设备的电量、机身温度与算力负载直接映射成连续的内部疲惫/不适驱动信号，无缝喂入 `#22` 昼夜生理稳态 ODE，
//!   同时在当前软件服务端直接服务于实时麦克风/摄像头帧与中途打断反射。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};

pub const SM_IN_DIM: usize = 12;
pub const SM_HIDDEN: usize = 24;
pub const SM_OUT_DIM: usize = 6; // [barge_in_yield, backchannel_nod, orienting_reflex, interoceptive_fatigue, gaze_lock, motor_expressivity]

pub const SENSORIMOTOR_PARAM_COUNT: usize =
    (SM_HIDDEN * SM_IN_DIM + SM_HIDDEN) // 312
    + (SM_OUT_DIM * SM_HIDDEN + SM_OUT_DIM); // 150 -> total 462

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

/// 实时多模态传感器与硬件本体遥测输入（软件端与未来硬件端统一契约）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SensorimotorTelemetry {
    /// 对方语音活动强度 VAD `0..1`
    pub user_vad_energy: f64,
    /// 对方与自己重迭说话的时长（ms）
    pub speech_overlap_ms: u64,
    /// 自己此刻是否正在发声/连发输出
    pub self_speaking: bool,
    /// 环境突发异响新奇度 `0..1`
    pub acoustic_novelty: f64,
    /// 视觉画面瞬时运动量 `0..1`
    pub visual_motion: f64,
    /// 检测到对方注视/面向自己概率 `0..1`
    pub gaze_contact: f64,
    /// 硬件电量 `0..1`（软件无电池时默认 `1.0`）
    pub battery_level: f64,
    /// 硬件机身温度/热压力 `0..1`（正常约 `0.25`，过热 `>= 0.8`）
    pub thermal_load: f64,
    /// 社交紧迫感 `0..1`
    pub social_urgency: f64,
    /// 当前 `#22` 生理精力 `0..1`
    pub circadian_energy: f64,
    /// 是否多人嘈杂环境
    pub is_group: bool,
    /// 当前情绪唤醒度 `0..1`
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

/// `#31` 毫秒级全双工感觉运动反射输出。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SensorimotorReflexOutput {
    /// 立刻收声让出话权概率 `0..1`（`>= 0.58` 触发即时打断/停播）
    pub barge_in_yield_prob: f64,
    /// 边听边轻点头/“嗯哼”附和概率 `0..1`
    pub backchannel_nod_prob: f64,
    /// 突发声响/画面异动本能转头注视概率 `0..1`
    pub orienting_reflex_prob: f64,
    /// 硬件低电/过热映射成的本体疲惫驱动 `0..1`（直接耦合至 `#22` 生理稳态）
    pub interoceptive_fatigue_drive: f64,
    /// 视线锁定/专注倾听强度 `0..1`
    pub gaze_lock_strength: f64,
    /// 肢体微动作/挥手/微表情自然幅度 `0..1`
    pub motor_expressivity: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SensorimotorTrainSample {
    pub x: [f64; SM_IN_DIM],
    pub target: [f64; SM_OUT_DIM],
}

/// `#31 NeuralFullDuplexSensorimotorNet`（462 参数纯 Rust 感觉运动反射网）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralFullDuplexSensorimotorNet {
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
        self.w1.len() + self.b1.len() + self.w2.len() + self.b2.len()
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x534d_4433_3100_0001;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        Self {
            w1: init_mat(SM_HIDDEN, SM_IN_DIM, &mut s),
            b1: vec![0.0; SM_HIDDEN],
            w2: init_mat(SM_OUT_DIM, SM_HIDDEN, &mut s),
            b2: vec![-0.8, -0.5, -0.8, -1.0, 0.0, 0.0],
            model_version: 0,
            total_reflex_steps: 0,
            total_barge_in_yields: 0,
            total_orienting_reflexes: 0,
            total_online_updates: 0,
            last_reflex: None,
            online_samples: Vec::new(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_sensorimotor_dataset();
        for epoch in 0..700 {
            let lr = if epoch < 350 { 0.55 } else { 0.28 };
            let _ = net.train_epoch(&data, lr, 2e-4);
        }
        net.model_version = 1;
        net
    }

    pub fn forward_probs(&self, x: &[f64; SM_IN_DIM]) -> [f64; SM_OUT_DIM] {
        let mut h = [0.0_f64; SM_HIDDEN];
        for r in 0..SM_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * SM_IN_DIM;
            for c in 0..SM_IN_DIM {
                acc += self.w1[row + c] * x[c];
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

    pub fn step_reflex(&mut self, telemetry: &SensorimotorTelemetry) -> SensorimotorReflexOutput {
        let x = build_sensorimotor_features(telemetry);
        let p = self.forward_probs(&x);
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

    pub fn record_online_feedback(
        &mut self,
        telemetry: &SensorimotorTelemetry,
        target: [f64; SM_OUT_DIM],
    ) {
        let sample = SensorimotorTrainSample {
            x: build_sensorimotor_features(telemetry),
            target,
        };
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    pub fn loss_and_grads(
        &self,
        sample: &SensorimotorTrainSample,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut pre = [0.0_f64; SM_HIDDEN];
        let mut h = [0.0_f64; SM_HIDDEN];
        for r in 0..SM_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * SM_IN_DIM;
            for c in 0..SM_IN_DIM {
                acc += self.w1[row + c] * sample.x[c];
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
        let mut gw2 = vec![0.0; SM_OUT_DIM * SM_HIDDEN];
        let mut gb2 = vec![0.0; SM_OUT_DIM];
        let mut dh = [0.0_f64; SM_HIDDEN];
        for o in 0..SM_OUT_DIM {
            gb2[o] = dz[o];
            let row = o * SM_HIDDEN;
            for r in 0..SM_HIDDEN {
                gw2[row + r] = dz[o] * h[r];
                dh[r] += dz[o] * self.w2[row + r];
            }
        }
        let mut gw1 = vec![0.0; SM_HIDDEN * SM_IN_DIM];
        let mut gb1 = vec![0.0; SM_HIDDEN];
        for r in 0..SM_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            gb1[r] = dpre;
            let row = r * SM_IN_DIM;
            for c in 0..SM_IN_DIM {
                gw1[row + c] = dpre * sample.x[c];
            }
        }
        (loss, gw1, gb1, gw2, gb2)
    }

    pub fn eval_loss(&self, samples: &[SensorimotorTrainSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples.iter().map(|s| self.loss_and_grads(s).0).sum::<f64>() / (samples.len() as f64)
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

pub fn bootstrap_sensorimotor_dataset() -> Vec<SensorimotorTrainSample> {
    let mk = |t: SensorimotorTelemetry, target: [f64; SM_OUT_DIM]| SensorimotorTrainSample {
        x: build_sensorimotor_features(&t),
        target,
    };
    vec![
        // 1. 自己正说话时，对方大声连续打断 350ms → 立刻收声让话权 + 注视倾听
        mk(
            SensorimotorTelemetry {
                user_vad_energy: 0.85,
                speech_overlap_ms: 380,
                self_speaking: true,
                gaze_contact: 0.85,
                social_urgency: 0.70,
                circadian_energy: 0.75,
                mood_arousal: 0.55,
                ..Default::default()
            },
            [0.94, 0.25, 0.35, 0.08, 0.90, 0.45],
        ),
        // 2. 自己正说话时，仅极短微弱噪声(80ms) → 不误触发打断
        mk(
            SensorimotorTelemetry {
                user_vad_energy: 0.22,
                speech_overlap_ms: 80,
                self_speaking: true,
                gaze_contact: 0.75,
                circadian_energy: 0.75,
                mood_arousal: 0.50,
                ..Default::default()
            },
            [0.10, 0.15, 0.12, 0.08, 0.82, 0.68],
        ),
        // 3. 专注倾听对方长段倾诉（未说话，对方持续 VAD + 目光接触）→ 轻点头附和 + 高视线专注
        mk(
            SensorimotorTelemetry {
                user_vad_energy: 0.72,
                speech_overlap_ms: 0,
                self_speaking: false,
                gaze_contact: 0.90,
                circadian_energy: 0.78,
                mood_arousal: 0.52,
                ..Default::default()
            },
            [0.08, 0.88, 0.20, 0.08, 0.94, 0.62],
        ),
        // 4. 突发巨响/画面剧烈异动 → 本能转头定向反射
        mk(
            SensorimotorTelemetry {
                user_vad_energy: 0.10,
                acoustic_novelty: 0.92,
                visual_motion: 0.85,
                gaze_contact: 0.20,
                social_urgency: 0.65,
                circadian_energy: 0.72,
                mood_arousal: 0.75,
                ..Default::default()
            },
            [0.30, 0.10, 0.95, 0.10, 0.55, 0.80],
        ),
        // 5. 硬件低电量(12%) + 机身发热(86%) → 强烈本体疲惫驱动，动作幅度收敛
        mk(
            SensorimotorTelemetry {
                battery_level: 0.12,
                thermal_load: 0.86,
                circadian_energy: 0.35,
                gaze_contact: 0.55,
                mood_arousal: 0.30,
                ..Default::default()
            },
            [0.20, 0.22, 0.18, 0.94, 0.48, 0.20],
        ),
        // 6. 嘈杂街头/多人背景音（is_group=true，对方没看自己）→ 不轻易打断/不盲目附和
        mk(
            SensorimotorTelemetry {
                user_vad_energy: 0.45,
                speech_overlap_ms: 120,
                self_speaking: false,
                acoustic_novelty: 0.40,
                visual_motion: 0.50,
                gaze_contact: 0.15,
                is_group: true,
                circadian_energy: 0.70,
                ..Default::default()
            },
            [0.22, 0.14, 0.42, 0.12, 0.22, 0.25],
        ),
        // 7. 精力充沛、温暖面对面交流 → 肢体表达生动自然、本体无疲惫
        mk(
            SensorimotorTelemetry {
                user_vad_energy: 0.55,
                self_speaking: false,
                visual_motion: 0.30,
                gaze_contact: 0.88,
                battery_level: 0.92,
                thermal_load: 0.22,
                circadian_energy: 0.88,
                mood_arousal: 0.72,
                ..Default::default()
            },
            [0.08, 0.80, 0.25, 0.06, 0.90, 0.86],
        ),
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
        let (_, gw1, gb1, gw2, gb2) = net.loss_and_grads(sample);
        let eps = 1e-5;

        for idx in [0usize, 41, gw1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gw1[idx] - num).abs() < 1e-5, "w1[{idx}]");
        }
        for idx in [0usize, 12, gb1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.b1[idx] += eps;
            m.b1[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gb1[idx] - num).abs() < 1e-5, "b1[{idx}]");
        }
        for idx in [0usize, 37, gw2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gw2[idx] - num).abs() < 1e-5, "w2[{idx}]");
        }
        for idx in [0usize, 3, gb2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.b2[idx] += eps;
            m.b2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gb2[idx] - num).abs() < 1e-5, "b2[{idx}]");
        }
    }

    #[test]
    fn sensorimotor_reflexes_yield_on_barge_in_orient_on_noise_and_feel_low_battery() {
        let mut net = NeuralFullDuplexSensorimotorNet::bootstrapped(2026_1231);

        let barge = net.step_reflex(&SensorimotorTelemetry {
            user_vad_energy: 0.88,
            speech_overlap_ms: 400,
            self_speaking: true,
            gaze_contact: 0.85,
            social_urgency: 0.70,
            ..Default::default()
        });
        assert!(barge.barge_in_yield_prob > 0.75, "barge={barge:?}");

        let orient = net.step_reflex(&SensorimotorTelemetry {
            acoustic_novelty: 0.95,
            visual_motion: 0.85,
            gaze_contact: 0.20,
            social_urgency: 0.65,
            ..Default::default()
        });
        assert!(orient.orienting_reflex_prob > 0.75, "orient={orient:?}");

        let low_batt = net.step_reflex(&SensorimotorTelemetry {
            battery_level: 0.10,
            thermal_load: 0.88,
            circadian_energy: 0.30,
            ..Default::default()
        });
        assert!(low_batt.interoceptive_fatigue_drive > 0.75 && low_batt.motor_expressivity < 0.40);
    }
}
