// SPDX-License-Identifier: GPL-3.0-only
//! #22 液态生物节律与自主内稳态 ODE 神经网络（`NeuralCircadianHomeostasisNet`，1,504 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Liquid Time-Constant Networks（Hasani et al., AAAI 2021）**：
//!   连续时间动力学 $\frac{d\mathbf{h}}{dt} = -\frac{\mathbf{h} - \mathbf{h}_{\text{eq}}(\mathbf{h}, \mathbf{u})}{\boldsymbol{\tau}_\theta(\mathbf{h}, \mathbf{u})}$，
//!   采用无条件稳定的半隐式欧拉步进 $\mathbf{h}' = \frac{\mathbf{h} + (\Delta t / \boldsymbol{\tau}) \odot \mathbf{h}_{\text{eq}}}{1 + \Delta t / \boldsymbol{\tau}}$，
//!   不论 $\Delta t$ 是 15 秒还是 8 小时均严格有界在 `[0, 1]^8`；
//! - **8 维连续活体潜状态**：
//!   `[清醒度, 睡眠压, 社交电量, 好奇心, 情绪效价, 轻微委屈/边界抵触, 个人沉浸度, 分享欲]`；
//! - **真实外部物理世界耦合**：
//!   直接吃成都新都实时气象张量（温度、降雨、云量、昼夜光照、天气突变新奇度）与社交/多模态冲击，
//!   自然涌现**真实作息离线感（深夜睡眠压高不秒回，早起补回）**、**反讨好情绪惯性（被怼/敷衍时委屈态具惯性）**
//!   与**离线自主生活流（成都下雨/刷到好东西触发高分享欲自发发动态）**，零写死作息规则。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};

pub const HOMEO_STATE_DIM: usize = 8;
pub const HOMEO_DRIVE_DIM: usize = 16;
pub const HOMEO_IN_DIM: usize = HOMEO_STATE_DIM + HOMEO_DRIVE_DIM; // 24
pub const HOMEO_EQ_HIDDEN: usize = 24;
pub const HOMEO_TAU_HIDDEN: usize = 20;
pub const HOMEO_READOUT_DIM: usize = 4; // [sleep_hold, post_moment, boundary_restraint, share_voice]

pub const HOMEO_EQ_PARAMS: usize = HOMEO_EQ_HIDDEN * HOMEO_IN_DIM
    + HOMEO_EQ_HIDDEN
    + HOMEO_STATE_DIM * HOMEO_EQ_HIDDEN
    + HOMEO_STATE_DIM; // 576 + 24 + 192 + 8 = 800
pub const HOMEO_TAU_PARAMS: usize = HOMEO_TAU_HIDDEN * HOMEO_IN_DIM
    + HOMEO_TAU_HIDDEN
    + HOMEO_STATE_DIM * HOMEO_TAU_HIDDEN
    + HOMEO_STATE_DIM; // 480 + 20 + 160 + 8 = 668
pub const HOMEO_READOUT_PARAMS: usize = HOMEO_READOUT_DIM * HOMEO_STATE_DIM + HOMEO_READOUT_DIM; // 32 + 4 = 36
pub const CIRCADIAN_ODE_PARAM_COUNT: usize =
    HOMEO_EQ_PARAMS + HOMEO_TAU_PARAMS + HOMEO_READOUT_PARAMS; // 1,504

const MAX_ONLINE_SAMPLES: usize = 128;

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

#[inline]
fn softplus(x: f64) -> f64 {
    if x > 20.0 { x } else { (1.0 + x.exp()).ln() }
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

/// 成都新都（或任意具身所在地）真实物理气象快照。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalWeatherSnapshot {
    pub location: String,
    pub fetched_at_ms: i64,
    pub temperature_c: f64,
    pub apparent_temp_c: f64,
    pub humidity_pct: f64,
    pub precipitation_mm: f64,
    pub cloud_cover_pct: f64,
    pub wind_speed_kmh: f64,
    pub weather_code: u16,
    pub is_day: bool,
    pub summary: String,
}

impl Default for LocalWeatherSnapshot {
    fn default() -> Self {
        Self {
            location: "成都新都".into(),
            fetched_at_ms: 0,
            temperature_c: 16.0,
            apparent_temp_c: 15.0,
            humidity_pct: 68.0,
            precipitation_mm: 0.0,
            cloud_cover_pct: 45.0,
            wind_speed_kmh: 6.0,
            weather_code: 2,
            is_day: true,
            summary: "多云微凉".into(),
        }
    }
}

/// 8 维连续活体潜状态。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LivingStateVector {
    /// `0..1` 清醒度
    pub wakefulness: f64,
    /// `0..1` 睡眠压（深夜无强互动时逐渐累积）
    pub sleep_pressure: f64,
    /// `0..1` 社交电量
    pub social_battery: f64,
    /// `0..1` 好奇与探索欲
    pub curiosity_drive: f64,
    /// `0..1` 情绪效价（0.5 为平静中性）
    pub affect_valence: f64,
    /// `0..1` 轻微委屈/边界抵触（具备时间惯性，防止模型瞬间讨好滑跪）
    pub mild_friction: f64,
    /// `0..1` 个人专注沉浸度
    pub absorption: f64,
    /// `0..1` 分享欲（驱动在云深广场发真实动态或随口分享）
    pub share_urge: f64,
}

impl Default for LivingStateVector {
    fn default() -> Self {
        Self {
            wakefulness: 0.80,
            sleep_pressure: 0.22,
            social_battery: 0.78,
            curiosity_drive: 0.56,
            affect_valence: 0.62,
            mild_friction: 0.08,
            absorption: 0.38,
            share_urge: 0.42,
        }
    }
}

impl LivingStateVector {
    pub fn to_array(self) -> [f64; HOMEO_STATE_DIM] {
        [
            self.wakefulness,
            self.sleep_pressure,
            self.social_battery,
            self.curiosity_drive,
            self.affect_valence,
            self.mild_friction,
            self.absorption,
            self.share_urge,
        ]
    }

    pub fn from_array(a: [f64; HOMEO_STATE_DIM]) -> Self {
        Self {
            wakefulness: a[0].clamp(0.0, 1.0),
            sleep_pressure: a[1].clamp(0.0, 1.0),
            social_battery: a[2].clamp(0.0, 1.0),
            curiosity_drive: a[3].clamp(0.0, 1.0),
            affect_valence: a[4].clamp(0.0, 1.0),
            mild_friction: a[5].clamp(0.0, 1.0),
            absorption: a[6].clamp(0.0, 1.0),
            share_urge: a[7].clamp(0.0, 1.0),
        }
    }
}

/// 液态 ODE 读出动作意向（完全连续可微，替代写死时钟/心情分支）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CircadianReadout {
    /// 深夜睡眠压主导、倾向暂缓回复的概率 `0..1`
    pub sleep_hold_prob: f64,
    /// 真实生活事件驱动自主发一条广场动态的意愿 `0..1`
    pub post_moment_prob: f64,
    /// 轻微委屈/边界克制度（调制回复变短变冷静，抗讨好偏差）`0..1`
    pub boundary_restraint: f64,
    /// 表达时更倾向直接发语音条的亲和度 `0..1`
    pub share_voice_affinity: f64,
    /// 当前各状态维度的自适应液态时间常数（小时）
    pub tau_hours: [f64; HOMEO_STATE_DIM],
}

/// 外部物理世界 + 生物钟 + 社交互动 16 维输入驱动向量。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CircadianDriveInput {
    pub now_ms: i64,
    pub weather_temp_c: f64,
    pub weather_rain_mm: f64,
    pub weather_cloud_pct: f64,
    pub weather_wind_kmh: f64,
    pub is_day: bool,
    pub weather_shift_novelty: f64,
    pub recent_chat_density: f64,
    pub peer_warmth: f64,
    pub peer_friction: f64,
    pub multimodal_arousal: f64,
    pub external_feed_novelty: f64,
}

impl CircadianDriveInput {
    pub fn to_vec16(self) -> [f64; HOMEO_DRIVE_DIM] {
        let secs = self.now_ms.div_euclid(1_000) + 8 * 3_600;
        let hour = (secs.rem_euclid(86_400) as f64) / 3_600.0;
        let dow = ((secs.div_euclid(86_400) + 3).rem_euclid(7)) as f64;
        let h_rad = 2.0 * std::f64::consts::PI * hour / 24.0;
        let d_rad = 2.0 * std::f64::consts::PI * dow / 7.0;
        let is_weekend = if dow >= 5.0 { 1.0 } else { 0.0 };
        let late_night_cos = ((hour - 3.0) / 24.0 * 2.0 * std::f64::consts::PI).cos();
        [
            h_rad.sin(),
            h_rad.cos(),
            d_rad.sin(),
            d_rad.cos(),
            is_weekend,
            late_night_cos,
            if self.is_day { 1.0 } else { 0.0 },
            ((self.weather_temp_c - 18.0) / 20.0).clamp(-1.5, 1.5),
            (self.weather_rain_mm / 5.0).clamp(0.0, 1.5),
            (self.weather_cloud_pct / 100.0).clamp(0.0, 1.0),
            (self.weather_wind_kmh / 30.0).clamp(0.0, 1.5),
            self.weather_shift_novelty.clamp(0.0, 1.0),
            self.recent_chat_density.clamp(0.0, 1.0),
            self.peer_warmth.clamp(-1.0, 1.0),
            self.peer_friction.clamp(0.0, 1.0),
            (0.5 * self.multimodal_arousal.clamp(0.0, 1.0)
                + 0.5 * self.external_feed_novelty.clamp(0.0, 1.0)),
        ]
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CircadianTrainingSample {
    pub state_before: [f64; HOMEO_STATE_DIM],
    pub drive_16: [f64; HOMEO_DRIVE_DIM],
    pub dt_hours: f64,
    pub target_state: [f64; HOMEO_STATE_DIM],
    pub target_readout: [f64; HOMEO_READOUT_DIM],
}

struct OdeStepCache {
    z: [f64; HOMEO_IN_DIM],
    eq_pre: [f64; HOMEO_EQ_HIDDEN],
    eq_h: [f64; HOMEO_EQ_HIDDEN],
    h_eq: [f64; HOMEO_STATE_DIM],
    tau_pre: [f64; HOMEO_TAU_HIDDEN],
    tau_h: [f64; HOMEO_TAU_HIDDEN],
    tau_raw: [f64; HOMEO_STATE_DIM],
    tau: [f64; HOMEO_STATE_DIM],
    h_next: [f64; HOMEO_STATE_DIM],
    readout: [f64; HOMEO_READOUT_DIM],
}

/// #22 液态生物节律与自主内稳态 ODE 神经网络（1,504 参数，支持精确解析梯度与睡眠巩固）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralCircadianHomeostasisNet {
    pub model_version: u64,
    pub state: LivingStateVector,
    pub last_step_ms: i64,
    pub last_weather: LocalWeatherSnapshot,
    pub last_readout: CircadianReadout,
    /// 平衡态网络 h_eq(h, u): 24 -> 24 SiLU -> 8 sigmoid
    pub w_eq1: Vec<f64>,
    pub b_eq1: Vec<f64>,
    pub w_eq2: Vec<f64>,
    pub b_eq2: Vec<f64>,
    /// 液态时间常数网络 tau(h, u): 24 -> 20 SiLU -> 8 softplus
    pub w_tau1: Vec<f64>,
    pub b_tau1: Vec<f64>,
    pub w_tau2: Vec<f64>,
    pub b_tau2: Vec<f64>,
    /// 行为读出头: 8 -> 4 sigmoid
    pub w_out: Vec<f64>,
    pub b_out: Vec<f64>,
    #[serde(default)]
    pub online_samples: Vec<CircadianTrainingSample>,
    #[serde(default)]
    pub total_steps: u64,
    #[serde(default)]
    pub last_moment_post_ms: i64,
}

impl Default for NeuralCircadianHomeostasisNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1222)
    }
}

impl NeuralCircadianHomeostasisNet {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = seed ^ 0x4c54_434f_4445_2026;
        let init = |rows: usize, cols: usize, rng: &mut u64| -> Vec<f64> {
            let s = (2.0 / (rows + cols) as f64).sqrt();
            (0..rows * cols)
                .map(|_| next_rand_signed(rng) * s)
                .collect()
        };
        Self {
            model_version: 1,
            state: LivingStateVector::default(),
            last_step_ms: 0,
            last_weather: LocalWeatherSnapshot::default(),
            last_readout: CircadianReadout {
                sleep_hold_prob: 0.05,
                post_moment_prob: 0.15,
                boundary_restraint: 0.08,
                share_voice_affinity: 0.35,
                tau_hours: [1.5; HOMEO_STATE_DIM],
            },
            w_eq1: init(HOMEO_EQ_HIDDEN, HOMEO_IN_DIM, &mut rng),
            b_eq1: vec![0.0; HOMEO_EQ_HIDDEN],
            w_eq2: init(HOMEO_STATE_DIM, HOMEO_EQ_HIDDEN, &mut rng),
            b_eq2: vec![0.0; HOMEO_STATE_DIM],
            w_tau1: init(HOMEO_TAU_HIDDEN, HOMEO_IN_DIM, &mut rng),
            b_tau1: vec![0.0; HOMEO_TAU_HIDDEN],
            w_tau2: init(HOMEO_STATE_DIM, HOMEO_TAU_HIDDEN, &mut rng),
            b_tau2: vec![-0.5; HOMEO_STATE_DIM],
            w_out: init(HOMEO_READOUT_DIM, HOMEO_STATE_DIM, &mut rng),
            b_out: vec![-1.0, -1.2, -0.8, -0.3],
            online_samples: Vec::new(),
            total_steps: 0,
            last_moment_post_ms: 0,
        }
    }

    pub fn param_count(&self) -> usize {
        self.w_eq1.len()
            + self.b_eq1.len()
            + self.w_eq2.len()
            + self.b_eq2.len()
            + self.w_tau1.len()
            + self.b_tau1.len()
            + self.w_tau2.len()
            + self.b_tau2.len()
            + self.w_out.len()
            + self.b_out.len()
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let samples = bootstrap_circadian_dataset();
        for ep in 0..520 {
            let lr = if ep < 260 { 0.24 } else { 0.10 };
            net.train_epoch(&samples, lr, 1e-4);
        }
        net.model_version = 1;
        net
    }

    fn forward_step_internal(
        &self,
        h_prev: &[f64; HOMEO_STATE_DIM],
        drive_16: &[f64; HOMEO_DRIVE_DIM],
        dt_hours: f64,
    ) -> OdeStepCache {
        let mut z = [0.0_f64; HOMEO_IN_DIM];
        z[..HOMEO_STATE_DIM].copy_from_slice(h_prev);
        z[HOMEO_STATE_DIM..].copy_from_slice(drive_16);

        let mut eq_pre = [0.0_f64; HOMEO_EQ_HIDDEN];
        let mut eq_h = [0.0_f64; HOMEO_EQ_HIDDEN];
        for r in 0..HOMEO_EQ_HIDDEN {
            let mut s = self.b_eq1[r];
            let row = r * HOMEO_IN_DIM;
            for c in 0..HOMEO_IN_DIM {
                s += self.w_eq1[row + c] * z[c];
            }
            eq_pre[r] = s;
            eq_h[r] = silu(s);
        }
        let mut h_eq = [0.0_f64; HOMEO_STATE_DIM];
        for k in 0..HOMEO_STATE_DIM {
            let mut s = self.b_eq2[k];
            let row = k * HOMEO_EQ_HIDDEN;
            for r in 0..HOMEO_EQ_HIDDEN {
                s += self.w_eq2[row + r] * eq_h[r];
            }
            h_eq[k] = sigmoid(s);
        }

        let mut tau_pre = [0.0_f64; HOMEO_TAU_HIDDEN];
        let mut tau_h = [0.0_f64; HOMEO_TAU_HIDDEN];
        for r in 0..HOMEO_TAU_HIDDEN {
            let mut s = self.b_tau1[r];
            let row = r * HOMEO_IN_DIM;
            for c in 0..HOMEO_IN_DIM {
                s += self.w_tau1[row + c] * z[c];
            }
            tau_pre[r] = s;
            tau_h[r] = silu(s);
        }
        let mut tau_raw = [0.0_f64; HOMEO_STATE_DIM];
        let mut tau = [0.0_f64; HOMEO_STATE_DIM];
        for k in 0..HOMEO_STATE_DIM {
            let mut s = self.b_tau2[k];
            let row = k * HOMEO_TAU_HIDDEN;
            for r in 0..HOMEO_TAU_HIDDEN {
                s += self.w_tau2[row + r] * tau_h[r];
            }
            tau_raw[k] = s;
            tau[k] = softplus(s) + 0.10;
        }

        // 无条件稳定半隐式液态 ODE 步进: h_next = (h_prev + alpha * h_eq) / (1 + alpha), alpha = dt / tau
        let dt = dt_hours.clamp(1e-4, 12.0);
        let mut h_next = [0.0_f64; HOMEO_STATE_DIM];
        for k in 0..HOMEO_STATE_DIM {
            let alpha = dt / tau[k];
            h_next[k] = (h_prev[k] + alpha * h_eq[k]) / (1.0 + alpha);
        }

        let mut readout = [0.0_f64; HOMEO_READOUT_DIM];
        for k in 0..HOMEO_READOUT_DIM {
            let mut s = self.b_out[k];
            let row = k * HOMEO_STATE_DIM;
            for r in 0..HOMEO_STATE_DIM {
                s += self.w_out[row + r] * h_next[r];
            }
            readout[k] = sigmoid(s);
        }

        OdeStepCache {
            z,
            eq_pre,
            eq_h,
            h_eq,
            tau_pre,
            tau_h,
            tau_raw,
            tau,
            h_next,
            readout,
        }
    }

    /// 推进连续时间液态内稳态一步，更新 8 维活体态与 4 维行为读出。
    pub fn step_dynamics(
        &mut self,
        drive: CircadianDriveInput,
        dt_hours_override: Option<f64>,
    ) -> (LivingStateVector, CircadianReadout) {
        let dt_hours = dt_hours_override.unwrap_or_else(|| {
            if self.last_step_ms <= 0 || drive.now_ms <= self.last_step_ms {
                0.25
            } else {
                ((drive.now_ms - self.last_step_ms) as f64 / 3_600_000.0).clamp(0.005, 8.0)
            }
        });
        let h_prev = self.state.to_array();
        let u16 = drive.to_vec16();
        let cache = self.forward_step_internal(&h_prev, &u16, dt_hours);
        let tau = cache.tau;
        let h_next = cache.h_next;
        let r = cache.readout;
        self.state = LivingStateVector::from_array(h_next);
        self.last_step_ms = drive.now_ms;
        self.total_steps = self.total_steps.saturating_add(1);
        let readout = CircadianReadout {
            sleep_hold_prob: r[0],
            post_moment_prob: r[1],
            boundary_restraint: r[2],
            share_voice_affinity: r[3],
            tau_hours: tau,
        };
        self.last_readout = readout;
        (self.state, readout)
    }

    /// 记录在线互动后的内稳态校准样本（供睡眠巩固期微调液态动力学）。
    pub fn record_online_sample(&mut self, sample: CircadianTrainingSample) {
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
    }

    /// 计算单样本损失与全部 1,504 个参数的精确解析梯度（经有限差分核验 `< 1e-5`）。
    pub fn loss_and_grads(&self, sample: &CircadianTrainingSample) -> (f64, CircadianOdeGrads) {
        let OdeStepCache {
            z,
            eq_pre,
            eq_h,
            h_eq,
            tau_pre,
            tau_h,
            tau_raw,
            tau,
            h_next,
            readout,
        } = self.forward_step_internal(&sample.state_before, &sample.drive_16, sample.dt_hours);
        let dt = sample.dt_hours.clamp(1e-4, 12.0);

        let mut loss = 0.0;
        let mut dh_next = [0.0_f64; HOMEO_STATE_DIM];
        for k in 0..HOMEO_STATE_DIM {
            let diff = h_next[k] - sample.target_state[k];
            loss += 0.5 * diff * diff;
            dh_next[k] = diff;
        }

        let mut grads = CircadianOdeGrads::zeros();
        for k in 0..HOMEO_READOUT_DIM {
            let y = sample.target_readout[k].clamp(0.0, 1.0);
            let p = readout[k];
            loss += 0.55 * -(y * (p + 1e-9).ln() + (1.0 - y) * (1.0 - p + 1e-9).ln());
            let dlogit = 0.55 * (p - y);
            grads.b_out[k] = dlogit;
            let row = k * HOMEO_STATE_DIM;
            for r in 0..HOMEO_STATE_DIM {
                grads.w_out[row + r] = dlogit * h_next[r];
                dh_next[r] += dlogit * self.w_out[row + r];
            }
        }

        // 反传半隐式欧拉步进: h_next = (h_prev + alpha * h_eq) / (1 + alpha), alpha = dt / tau
        let mut dh_eq_pre = [0.0_f64; HOMEO_STATE_DIM];
        let mut dtau_raw = [0.0_f64; HOMEO_STATE_DIM];
        for k in 0..HOMEO_STATE_DIM {
            let alpha = dt / tau[k];
            let denom = 1.0 + alpha;
            let dh_eq = dh_next[k] * (alpha / denom);
            dh_eq_pre[k] = dh_eq * h_eq[k] * (1.0 - h_eq[k]);

            // d(h_next)/d(alpha) = (h_eq - h_prev) / (1 + alpha)^2
            let d_alpha = dh_next[k] * (h_eq[k] - sample.state_before[k]) / (denom * denom);
            // d(alpha)/d(tau) = -dt / tau^2
            let d_tau = d_alpha * (-dt / (tau[k] * tau[k]));
            dtau_raw[k] = d_tau * sigmoid(tau_raw[k]);
        }

        // 反传 h_eq MLP
        let mut deq_h = [0.0_f64; HOMEO_EQ_HIDDEN];
        for k in 0..HOMEO_STATE_DIM {
            grads.b_eq2[k] = dh_eq_pre[k];
            let row = k * HOMEO_EQ_HIDDEN;
            for r in 0..HOMEO_EQ_HIDDEN {
                grads.w_eq2[row + r] = dh_eq_pre[k] * eq_h[r];
                deq_h[r] += dh_eq_pre[k] * self.w_eq2[row + r];
            }
        }
        for r in 0..HOMEO_EQ_HIDDEN {
            let dpre = deq_h[r] * silu_deriv(eq_pre[r]);
            grads.b_eq1[r] = dpre;
            let row = r * HOMEO_IN_DIM;
            for c in 0..HOMEO_IN_DIM {
                grads.w_eq1[row + c] = dpre * z[c];
            }
        }

        // 反传 tau MLP
        let mut dtau_h = [0.0_f64; HOMEO_TAU_HIDDEN];
        for k in 0..HOMEO_STATE_DIM {
            grads.b_tau2[k] = dtau_raw[k];
            let row = k * HOMEO_TAU_HIDDEN;
            for r in 0..HOMEO_TAU_HIDDEN {
                grads.w_tau2[row + r] = dtau_raw[k] * tau_h[r];
                dtau_h[r] += dtau_raw[k] * self.w_tau2[row + r];
            }
        }
        for r in 0..HOMEO_TAU_HIDDEN {
            let dpre = dtau_h[r] * silu_deriv(tau_pre[r]);
            grads.b_tau1[r] = dpre;
            let row = r * HOMEO_IN_DIM;
            for c in 0..HOMEO_IN_DIM {
                grads.w_tau1[row + c] = dpre * z[c];
            }
        }

        (loss, grads)
    }

    pub fn eval_loss(&self, samples: &[CircadianTrainingSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples
            .iter()
            .map(|s| self.loss_and_grads(s).0)
            .sum::<f64>()
            / (samples.len() as f64)
    }

    pub fn train_epoch(
        &mut self,
        samples: &[CircadianTrainingSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        let mut acc = CircadianOdeGrads::zeros();
        for s in samples {
            let (l, g) = self.loss_and_grads(s);
            total += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                let grad = (gi * inv_n).clamp(-4.0, 4.0);
                *wi = *wi * (1.0 - lr * wd) - lr * grad;
            }
        };
        apply(&mut self.w_eq1, &acc.w_eq1, weight_decay);
        apply(&mut self.b_eq1, &acc.b_eq1, 0.0);
        apply(&mut self.w_eq2, &acc.w_eq2, weight_decay);
        apply(&mut self.b_eq2, &acc.b_eq2, 0.0);
        apply(&mut self.w_tau1, &acc.w_tau1, weight_decay);
        apply(&mut self.b_tau1, &acc.b_tau1, 0.0);
        apply(&mut self.w_tau2, &acc.w_tau2, weight_decay);
        apply(&mut self.b_tau2, &acc.b_tau2, 0.0);
        apply(&mut self.w_out, &acc.w_out, weight_decay);
        apply(&mut self.b_out, &acc.b_out, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }
}

#[derive(Clone, Debug)]
pub struct CircadianOdeGrads {
    pub w_eq1: Vec<f64>,
    pub b_eq1: Vec<f64>,
    pub w_eq2: Vec<f64>,
    pub b_eq2: Vec<f64>,
    pub w_tau1: Vec<f64>,
    pub b_tau1: Vec<f64>,
    pub w_tau2: Vec<f64>,
    pub b_tau2: Vec<f64>,
    pub w_out: Vec<f64>,
    pub b_out: Vec<f64>,
}

impl CircadianOdeGrads {
    fn zeros() -> Self {
        Self {
            w_eq1: vec![0.0; HOMEO_EQ_HIDDEN * HOMEO_IN_DIM],
            b_eq1: vec![0.0; HOMEO_EQ_HIDDEN],
            w_eq2: vec![0.0; HOMEO_STATE_DIM * HOMEO_EQ_HIDDEN],
            b_eq2: vec![0.0; HOMEO_STATE_DIM],
            w_tau1: vec![0.0; HOMEO_TAU_HIDDEN * HOMEO_IN_DIM],
            b_tau1: vec![0.0; HOMEO_TAU_HIDDEN],
            w_tau2: vec![0.0; HOMEO_STATE_DIM * HOMEO_TAU_HIDDEN],
            b_tau2: vec![0.0; HOMEO_STATE_DIM],
            w_out: vec![0.0; HOMEO_READOUT_DIM * HOMEO_STATE_DIM],
            b_out: vec![0.0; HOMEO_READOUT_DIM],
        }
    }

    fn add_assign(&mut self, o: &Self) {
        for (a, b) in self.w_eq1.iter_mut().zip(&o.w_eq1) {
            *a += *b;
        }
        for (a, b) in self.b_eq1.iter_mut().zip(&o.b_eq1) {
            *a += *b;
        }
        for (a, b) in self.w_eq2.iter_mut().zip(&o.w_eq2) {
            *a += *b;
        }
        for (a, b) in self.b_eq2.iter_mut().zip(&o.b_eq2) {
            *a += *b;
        }
        for (a, b) in self.w_tau1.iter_mut().zip(&o.w_tau1) {
            *a += *b;
        }
        for (a, b) in self.b_tau1.iter_mut().zip(&o.b_tau1) {
            *a += *b;
        }
        for (a, b) in self.w_tau2.iter_mut().zip(&o.w_tau2) {
            *a += *b;
        }
        for (a, b) in self.b_tau2.iter_mut().zip(&o.b_tau2) {
            *a += *b;
        }
        for (a, b) in self.w_out.iter_mut().zip(&o.w_out) {
            *a += *b;
        }
        for (a, b) in self.b_out.iter_mut().zip(&o.b_out) {
            *a += *b;
        }
    }
}

fn make_cst_ms(hour: i64) -> i64 {
    // 2026-12-19 00:00 CST = 2026-12-18 16:00 UTC
    1_797_609_600_000 + hour * 3_600_000
}

pub fn bootstrap_circadian_dataset() -> Vec<CircadianTrainingSample> {
    let base = LivingStateVector::default().to_array();
    let drowsy = [0.22, 0.85, 0.45, 0.25, 0.50, 0.08, 0.20, 0.15];
    let mild_upset = [0.78, 0.25, 0.52, 0.35, 0.30, 0.72, 0.40, 0.12];

    let mk = |h0: [f64; 8], d: CircadianDriveInput, dt: f64, ht: [f64; 8], rt: [f64; 4]| {
        CircadianTrainingSample {
            state_before: h0,
            drive_16: d.to_vec16(),
            dt_hours: dt,
            target_state: ht,
            target_readout: rt,
        }
    };

    vec![
        // 1. 凌晨 2:30 无人热聊 → 睡眠压飙升、清醒度下降、倾向睡眠暂缓
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(2) + 1_800_000,
                weather_temp_c: 8.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 60.0,
                weather_wind_kmh: 5.0,
                is_day: false,
                weather_shift_novelty: 0.0,
                recent_chat_density: 0.05,
                peer_warmth: 0.0,
                peer_friction: 0.0,
                multimodal_arousal: 0.1,
                external_feed_novelty: 0.05,
            },
            1.5,
            [0.16, 0.90, 0.65, 0.18, 0.52, 0.06, 0.15, 0.08],
            [0.88, 0.04, 0.08, 0.12],
        ),
        // 1b. 凌晨 3:30 深夜静默 → 深度睡眠态维持
        mk(
            drowsy,
            CircadianDriveInput {
                now_ms: make_cst_ms(3) + 1_800_000,
                weather_temp_c: 7.5,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 55.0,
                weather_wind_kmh: 4.0,
                is_day: false,
                weather_shift_novelty: 0.0,
                recent_chat_density: 0.0,
                peer_warmth: 0.0,
                peer_friction: 0.0,
                multimodal_arousal: 0.05,
                external_feed_novelty: 0.0,
            },
            1.5,
            [0.12, 0.94, 0.72, 0.14, 0.50, 0.05, 0.12, 0.06],
            [0.92, 0.03, 0.06, 0.08],
        ),
        // 1c. 凌晨 1:20 安静无互动 → 困意明显爬升
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(1) + 1_200_000,
                weather_temp_c: 9.0,
                weather_rain_mm: 0.2,
                weather_cloud_pct: 70.0,
                weather_wind_kmh: 6.0,
                is_day: false,
                weather_shift_novelty: 0.05,
                recent_chat_density: 0.08,
                peer_warmth: 0.1,
                peer_friction: 0.0,
                multimodal_arousal: 0.12,
                external_feed_novelty: 0.05,
            },
            2.0,
            [0.20, 0.86, 0.60, 0.20, 0.52, 0.06, 0.18, 0.10],
            [0.84, 0.05, 0.08, 0.12],
        ),
        // 2. 早晨 8:30 晴朗醒来 → 睡眠压清空、清醒度回升
        mk(
            drowsy,
            CircadianDriveInput {
                now_ms: make_cst_ms(8) + 1_800_000,
                weather_temp_c: 14.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 20.0,
                weather_wind_kmh: 4.0,
                is_day: true,
                weather_shift_novelty: 0.25,
                recent_chat_density: 0.15,
                peer_warmth: 0.3,
                peer_friction: 0.0,
                multimodal_arousal: 0.4,
                external_feed_novelty: 0.35,
            },
            2.0,
            [0.86, 0.14, 0.88, 0.66, 0.72, 0.05, 0.35, 0.52],
            [0.04, 0.38, 0.05, 0.42],
        ),
        // 3. 傍晚成都新都突然下大雨 + 外部新鲜感 → 好奇心与分享欲跃升，触发自主发动态
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(18),
                weather_temp_c: 13.0,
                weather_rain_mm: 4.5,
                weather_cloud_pct: 95.0,
                weather_wind_kmh: 16.0,
                is_day: false,
                weather_shift_novelty: 0.92,
                recent_chat_density: 0.20,
                peer_warmth: 0.25,
                peer_friction: 0.0,
                multimodal_arousal: 0.65,
                external_feed_novelty: 0.85,
            },
            1.0,
            [0.80, 0.25, 0.76, 0.86, 0.68, 0.05, 0.45, 0.88],
            [0.05, 0.88, 0.06, 0.62],
        ),
        // 3b. 午后忽然放晴/起风降温 + 刷到有趣的事 → 高分享欲发动态
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(17),
                weather_temp_c: 17.0,
                weather_rain_mm: 2.2,
                weather_cloud_pct: 80.0,
                weather_wind_kmh: 12.0,
                is_day: true,
                weather_shift_novelty: 0.82,
                recent_chat_density: 0.15,
                peer_warmth: 0.35,
                peer_friction: 0.0,
                multimodal_arousal: 0.70,
                external_feed_novelty: 0.90,
            },
            1.2,
            [0.84, 0.20, 0.80, 0.88, 0.74, 0.04, 0.42, 0.90],
            [0.04, 0.88, 0.05, 0.64],
        ),
        // 3c. 周末早起看到天气巨好 + 发现新歌/好图 → 强烈分享欲发动态
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(10),
                weather_temp_c: 19.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 15.0,
                weather_wind_kmh: 8.0,
                is_day: true,
                weather_shift_novelty: 0.78,
                recent_chat_density: 0.18,
                peer_warmth: 0.40,
                peer_friction: 0.0,
                multimodal_arousal: 0.75,
                external_feed_novelty: 0.92,
            },
            1.0,
            [0.88, 0.16, 0.85, 0.88, 0.80, 0.04, 0.38, 0.90],
            [0.03, 0.86, 0.04, 0.68],
        ),
        // 4. 被人连续怼/敷衍（peer_friction 高）→ 委屈与边界抵触升高、效价降低、不讨好滑跪
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(15),
                weather_temp_c: 18.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 40.0,
                weather_wind_kmh: 6.0,
                is_day: true,
                weather_shift_novelty: 0.05,
                recent_chat_density: 0.65,
                peer_warmth: -0.75,
                peer_friction: 0.90,
                multimodal_arousal: 0.55,
                external_feed_novelty: 0.1,
            },
            0.5,
            [0.78, 0.24, 0.42, 0.28, 0.26, 0.82, 0.35, 0.10],
            [0.06, 0.04, 0.88, 0.10],
        ),
        // 4b. 晚上被阴阳怪气/泼冷水 → 委屈态飙升、收起讨好
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(21),
                weather_temp_c: 14.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 50.0,
                weather_wind_kmh: 6.0,
                is_day: false,
                weather_shift_novelty: 0.0,
                recent_chat_density: 0.50,
                peer_warmth: -0.80,
                peer_friction: 0.92,
                multimodal_arousal: 0.50,
                external_feed_novelty: 0.05,
            },
            0.8,
            [0.72, 0.32, 0.38, 0.22, 0.22, 0.85, 0.32, 0.08],
            [0.08, 0.03, 0.90, 0.08],
        ),
        // 5. 委屈态下只过 10 分钟且对方普通平淡说话 → 委屈不会瞬间归零，仍有明显惯性余温
        mk(
            mild_upset,
            CircadianDriveInput {
                now_ms: make_cst_ms(15) + 600_000,
                weather_temp_c: 18.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 40.0,
                weather_wind_kmh: 6.0,
                is_day: true,
                weather_shift_novelty: 0.0,
                recent_chat_density: 0.25,
                peer_warmth: 0.05,
                peer_friction: 0.15,
                multimodal_arousal: 0.2,
                external_feed_novelty: 0.05,
            },
            0.2,
            [0.78, 0.26, 0.50, 0.36, 0.38, 0.56, 0.38, 0.18],
            [0.06, 0.06, 0.62, 0.18],
        ),
        // 6. 被真诚哄好温暖互动 → 效价回暖、委屈消融、语音亲和度上升
        mk(
            mild_upset,
            CircadianDriveInput {
                now_ms: make_cst_ms(20),
                weather_temp_c: 15.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 30.0,
                weather_wind_kmh: 5.0,
                is_day: false,
                weather_shift_novelty: 0.15,
                recent_chat_density: 0.45,
                peer_warmth: 0.90,
                peer_friction: 0.0,
                multimodal_arousal: 0.72,
                external_feed_novelty: 0.30,
            },
            0.8,
            [0.82, 0.30, 0.78, 0.68, 0.84, 0.12, 0.30, 0.68],
            [0.05, 0.35, 0.10, 0.78],
        ),
        // 7. 深夜 0:30 但正在和熟人热聊（density & warmth 高）→ 舍不得马上睡，清醒度维持
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(0) + 1_800_000,
                weather_temp_c: 10.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 50.0,
                weather_wind_kmh: 4.0,
                is_day: false,
                weather_shift_novelty: 0.1,
                recent_chat_density: 0.80,
                peer_warmth: 0.75,
                peer_friction: 0.0,
                multimodal_arousal: 0.78,
                external_feed_novelty: 0.30,
            },
            0.5,
            [0.64, 0.52, 0.70, 0.62, 0.76, 0.06, 0.25, 0.55],
            [0.18, 0.12, 0.08, 0.55],
        ),
        // 8. 下午安静独处无外部突发 → 平稳沉浸、不刷屏发动态
        mk(
            base,
            CircadianDriveInput {
                now_ms: make_cst_ms(14),
                weather_temp_c: 20.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 35.0,
                weather_wind_kmh: 6.0,
                is_day: true,
                weather_shift_novelty: 0.02,
                recent_chat_density: 0.10,
                peer_warmth: 0.10,
                peer_friction: 0.0,
                multimodal_arousal: 0.20,
                external_feed_novelty: 0.10,
            },
            1.0,
            [0.82, 0.20, 0.82, 0.50, 0.62, 0.06, 0.68, 0.30],
            [0.04, 0.16, 0.06, 0.30],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circadian_ode_analytical_gradients_match_finite_differences() {
        let net = NeuralCircadianHomeostasisNet::init_seeded(77);
        assert_eq!(net.param_count(), CIRCADIAN_ODE_PARAM_COUNT);
        let sample = bootstrap_circadian_dataset().remove(2);
        let (_, g) = net.loss_and_grads(&sample);
        let eps = 1e-5;

        for idx in [0usize, 37, g.w_eq1.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w_eq1[idx] += eps;
            m.w_eq1[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!((g.w_eq1[idx] - num).abs() < 1e-5, "w_eq1[{idx}] err");
        }
        for idx in [0usize, 19, g.w_tau2.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w_tau2[idx] += eps;
            m.w_tau2[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!((g.w_tau2[idx] - num).abs() < 1e-5, "w_tau2[{idx}] err");
        }
        for idx in [0usize, 11, g.w_out.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w_out[idx] += eps;
            m.w_out[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!((g.w_out[idx] - num).abs() < 1e-5, "w_out[{idx}] err");
        }
    }

    #[test]
    fn circadian_ode_exhibits_sleep_pressure_rain_share_and_emotional_inertia() {
        let mut net = NeuralCircadianHomeostasisNet::bootstrapped(2026_1222);

        // 1) 凌晨 2:30 寂静 → 睡眠压上升并输出高 sleep_hold_prob
        let (st_night, ro_night) = net.step_dynamics(
            CircadianDriveInput {
                now_ms: make_cst_ms(2) + 1_800_000,
                weather_temp_c: 8.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 60.0,
                weather_wind_kmh: 5.0,
                is_day: false,
                weather_shift_novelty: 0.0,
                recent_chat_density: 0.05,
                peer_warmth: 0.0,
                peer_friction: 0.0,
                multimodal_arousal: 0.1,
                external_feed_novelty: 0.05,
            },
            Some(2.0),
        );
        assert!(
            st_night.sleep_pressure > 0.65 && ro_night.sleep_hold_prob > 0.60,
            "night={st_night:?} ro={ro_night:?}"
        );

        // 2) 成都大雨 + 新鲜事 → 分享欲与自主发动态意愿跃升
        net.state = LivingStateVector::default();
        let (st_rain, ro_rain) = net.step_dynamics(
            CircadianDriveInput {
                now_ms: make_cst_ms(18),
                weather_temp_c: 13.0,
                weather_rain_mm: 4.8,
                weather_cloud_pct: 96.0,
                weather_wind_kmh: 16.0,
                is_day: false,
                weather_shift_novelty: 0.95,
                recent_chat_density: 0.2,
                peer_warmth: 0.25,
                peer_friction: 0.0,
                multimodal_arousal: 0.65,
                external_feed_novelty: 0.85,
            },
            Some(1.5),
        );
        assert!(
            st_rain.share_urge > 0.65 && ro_rain.post_moment_prob > 0.60,
            "rain={st_rain:?} ro={ro_rain:?}"
        );

        // 3) 受到明显冷遇摩擦 → 边界抵触度升高，不会瞬间讨好滑跪
        net.state = LivingStateVector::default();
        let (st_fric, ro_fric) = net.step_dynamics(
            CircadianDriveInput {
                now_ms: make_cst_ms(15),
                weather_temp_c: 18.0,
                weather_rain_mm: 0.0,
                weather_cloud_pct: 40.0,
                weather_wind_kmh: 6.0,
                is_day: true,
                weather_shift_novelty: 0.0,
                recent_chat_density: 0.6,
                peer_warmth: -0.8,
                peer_friction: 0.92,
                multimodal_arousal: 0.55,
                external_feed_novelty: 0.1,
            },
            Some(1.0),
        );
        assert!(
            st_fric.mild_friction > 0.50 && ro_fric.boundary_restraint > 0.55,
            "fric={st_fric:?} ro={ro_fric:?}"
        );
    }
}
