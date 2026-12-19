// SPDX-License-Identifier: GPL-3.0-only
//! #29 默认模式网络自传体离线生活流状态转移网（`NeuralAutobiographicalLifeNet`，纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Self-Memory System（Conway & Pleydell-Pearce, 2000）**：
//!   人的真实感在于“你的生活并不因别人下线而暂停”。本模块在低频后台 tick 中驱动连续的 8 维内在生活潜向量
//!   $\mathbf{z}_t \in [-1, 1]^8$ 与 6 种自然日常活动态平滑转移，结合 `#22` 昼夜生理精力、星期节律与真实成都天气，
//!   形成前后连贯、不吃书的自传体日常时间线并锚定进海马体（`self:life:*`）；
//! - **残差连续状态转移（Residual Latent Transition）**：
//!   $\mathbf{z}_{t+1} = \tanh(0.65\,\mathbf{z}_t + 0.35\,\Delta\mathbf{z}_\theta)$ 保证相近时段不会瞬移穿帮，
//!   全参数支持精确解析反向传播（交叉熵 + 潜向量平滑回归）与睡眠巩固门禁更新。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const LIFE_LATENT_DIM: usize = 8;
pub const LIFE_ACT_CLASSES: usize = 6;
pub const LIFE_IN_DIM: usize = LIFE_LATENT_DIM + 8; // 16 = [prev_latent(8), sin_h, cos_h, is_weekend, energy, sleep_pressure, rain_prob, temp_norm, dt_hours_norm]
pub const LIFE_HIDDEN: usize = 24;
pub const LIFE_OUT_DIM: usize = LIFE_LATENT_DIM + LIFE_ACT_CLASSES; // 14

pub const AUTOBIO_LIFE_PARAM_COUNT: usize =
    (LIFE_HIDDEN * LIFE_IN_DIM + LIFE_HIDDEN) // 408
    + (LIFE_OUT_DIM * LIFE_HIDDEN + LIFE_OUT_DIM); // 350 -> total 758

const MAX_TIMELINE_EPISODES: usize = 16;
const MAX_ONLINE_SAMPLES: usize = 64;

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

/// 6 类基础自传体日常活动态（仅作为神经分布输出槽位，由连续状态演化自然流转）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifeActivityKind {
    RestingOrSleep = 0,
    ClassOrStudy = 1,
    CampusStroll = 2,
    ListeningMusicChill = 3,
    GamingOrHobby = 4,
    MealOrTeaBreak = 5,
}

impl LifeActivityKind {
    pub fn from_idx(idx: usize) -> Self {
        match idx {
            0 => Self::RestingOrSleep,
            1 => Self::ClassOrStudy,
            2 => Self::CampusStroll,
            3 => Self::ListeningMusicChill,
            4 => Self::GamingOrHobby,
            _ => Self::MealOrTeaBreak,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::RestingOrSleep => "歇着/睡觉",
            Self::ClassOrStudy => "上课/看书自习",
            Self::CampusStroll => "在学校附近溜达透气",
            Self::ListeningMusicChill => "窝着听歌发呆",
            Self::GamingOrHobby => "玩会儿 Minecraft 或刷点喜欢的",
            Self::MealOrTeaBreak => "吃饭/喝口热的歇会儿",
        }
    }

    pub fn natural_episode_summary(self, weather_summary: &str, hour_local: u32) -> String {
        let w = weather_summary.trim();
        let w_clause = if w.is_empty() {
            String::new()
        } else {
            format!("（外面{w}）")
        };
        match self {
            Self::RestingOrSleep => {
                if !(7..=22).contains(&hour_local) {
                    format!("夜里困了躺下歇着，偶尔翻个身刷下手机{w_clause}")
                } else {
                    format!("有点犯懒，在宿舍/房间里眯了一小会儿{w_clause}")
                }
            }
            Self::ClassOrStudy => format!("在教室或桌前安静听课/看会儿资料{w_clause}"),
            Self::CampusStroll => format!("出门在新都这边顺路走走透透气{w_clause}"),
            Self::ListeningMusicChill => format!("戴着耳机安静听会儿歌、放空一下{w_clause}"),
            Self::GamingOrHobby => format!("趁空闲打开 Minecraft 慢悠悠逛了会儿、折腾点小东西{w_clause}"),
            Self::MealOrTeaBreak => format!("去觅了点吃的或者倒了杯热饮慢慢歇着{w_clause}"),
        }
    }
}

/// 单条自传体生活片段（按真实时间线顺序记录，前后连贯不吃书）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutobiographicalEpisode {
    pub at_ms: i64,
    pub local_hour: u32,
    pub activity: LifeActivityKind,
    pub summary: String,
    pub confidence: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LifeTransitionResult {
    pub activity: LifeActivityKind,
    pub activity_probs: [f64; LIFE_ACT_CLASSES],
    pub activity_changed: bool,
    pub continuity_hours: f64,
    pub new_episode: Option<AutobiographicalEpisode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LifeTrainSample {
    pub x: [f64; LIFE_IN_DIM],
    pub target_latent: [f64; LIFE_LATENT_DIM],
    pub target_activity: usize,
}

/// 构造 16 维生活状态转移输入向量。
#[allow(clippy::too_many_arguments)]
pub fn build_life_features(
    prev_latent: &[f64; LIFE_LATENT_DIM],
    local_hour_f: f64,
    is_weekend: bool,
    energy: f64,
    sleep_pressure: f64,
    rain_flag: f64,
    temp_c: f64,
    dt_hours: f64,
) -> [f64; LIFE_IN_DIM] {
    let rad = 2.0 * std::f64::consts::PI * (local_hour_f.rem_euclid(24.0) / 24.0);
    let mut x = [0.0_f64; LIFE_IN_DIM];
    x[..LIFE_LATENT_DIM].copy_from_slice(prev_latent);
    x[8] = rad.sin();
    x[9] = rad.cos();
    x[10] = if is_weekend { 1.0 } else { 0.0 };
    x[11] = energy.clamp(0.0, 1.0);
    x[12] = sleep_pressure.clamp(0.0, 1.0);
    x[13] = rain_flag.clamp(0.0, 1.0);
    x[14] = ((temp_c - 15.0) / 20.0).clamp(-1.5, 1.5);
    x[15] = (dt_hours.max(0.0) / 6.0).clamp(0.0, 2.0);
    x
}

/// `#29 NeuralAutobiographicalLifeNet`（758 参数纯 Rust 离线连续生活流状态机）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralAutobiographicalLifeNet {
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub model_version: u64,
    pub total_transitions: u64,
    pub total_online_updates: u64,
    #[serde(default)]
    pub activity_latent: [f64; LIFE_LATENT_DIM],
    pub current_activity: LifeActivityKind,
    pub continuity_hours: f64,
    pub last_tick_ms: i64,
    #[serde(default)]
    pub recent_timeline: VecDeque<AutobiographicalEpisode>,
    #[serde(default)]
    pub online_samples: Vec<LifeTrainSample>,
}

impl Default for NeuralAutobiographicalLifeNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1229)
    }
}

impl NeuralAutobiographicalLifeNet {
    pub fn param_count(&self) -> usize {
        self.w1.len() + self.b1.len() + self.w2.len() + self.b2.len()
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x4c49_4645_3239_0001;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        Self {
            w1: init_mat(LIFE_HIDDEN, LIFE_IN_DIM, &mut s),
            b1: vec![0.0; LIFE_HIDDEN],
            w2: init_mat(LIFE_OUT_DIM, LIFE_HIDDEN, &mut s),
            b2: vec![0.0; LIFE_OUT_DIM],
            model_version: 0,
            total_transitions: 0,
            total_online_updates: 0,
            activity_latent: [0.0; LIFE_LATENT_DIM],
            current_activity: LifeActivityKind::ListeningMusicChill,
            continuity_hours: 0.0,
            last_tick_ms: 0,
            recent_timeline: VecDeque::new(),
            online_samples: Vec::new(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_life_dataset();
        for epoch in 0..180 {
            let lr = if epoch < 90 { 0.09 } else { 0.04 };
            let _ = net.train_epoch(&data, lr, 2e-4);
        }
        net.model_version = 1;
        net
    }

    fn forward_raw(&self, x: &[f64; LIFE_IN_DIM]) -> ([f64; LIFE_LATENT_DIM], [f64; LIFE_ACT_CLASSES]) {
        let mut h = [0.0_f64; LIFE_HIDDEN];
        for r in 0..LIFE_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * LIFE_IN_DIM;
            for c in 0..LIFE_IN_DIM {
                acc += self.w1[row + c] * x[c];
            }
            h[r] = silu(acc);
        }
        let mut next_z = [0.0_f64; LIFE_LATENT_DIM];
        for i in 0..LIFE_LATENT_DIM {
            let mut dz = self.b2[i];
            let row = i * LIFE_HIDDEN;
            for r in 0..LIFE_HIDDEN {
                dz += self.w2[row + r] * h[r];
            }
            next_z[i] = (0.65 * x[i] + 0.35 * dz).tanh();
        }
        let mut logits = [0.0_f64; LIFE_ACT_CLASSES];
        let mut max_l = f64::NEG_INFINITY;
        for k in 0..LIFE_ACT_CLASSES {
            let o = LIFE_LATENT_DIM + k;
            let mut acc = self.b2[o];
            let row = o * LIFE_HIDDEN;
            for r in 0..LIFE_HIDDEN {
                acc += self.w2[row + r] * h[r];
            }
            logits[k] = acc;
            if acc > max_l {
                max_l = acc;
            }
        }
        let mut probs = [0.0_f64; LIFE_ACT_CLASSES];
        let mut sum_e = 0.0;
        for k in 0..LIFE_ACT_CLASSES {
            probs[k] = (logits[k] - max_l).exp();
            sum_e += probs[k];
        }
        for p in &mut probs {
            *p /= sum_e.max(1e-12);
        }
        (next_z, probs)
    }

    /// 按真实时间推进一次连续离线生活流；当状态自然演进或跨过较长间隔时产出连贯自传片段。
    #[allow(clippy::too_many_arguments)]
    pub fn step_life_stream(
        &mut self,
        now_ms: i64,
        local_hour_f: f64,
        is_weekend: bool,
        energy: f64,
        sleep_pressure: f64,
        rain_flag: f64,
        temp_c: f64,
        weather_summary: &str,
    ) -> LifeTransitionResult {
        let dt_hours = if self.last_tick_ms > 0 && now_ms > self.last_tick_ms {
            ((now_ms - self.last_tick_ms) as f64 / 3_600_000.0).clamp(0.05, 12.0)
        } else {
            1.0
        };
        let x = build_life_features(
            &self.activity_latent,
            local_hour_f,
            is_weekend,
            energy,
            sleep_pressure,
            rain_flag,
            temp_c,
            dt_hours,
        );
        let (next_z, probs) = self.forward_raw(&x);
        let (best_idx, &best_prob) = probs
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap_or((3, &0.5));
        let next_act = LifeActivityKind::from_idx(best_idx);
        let changed = self.last_tick_ms == 0 || next_act != self.current_activity;
        self.activity_latent = next_z;
        if changed {
            self.current_activity = next_act;
            self.continuity_hours = 0.0;
        } else {
            self.continuity_hours = (self.continuity_hours + dt_hours).min(12.0);
        }
        let elapsed_since_last_ep_ms = self
            .recent_timeline
            .back()
            .map(|e| now_ms.saturating_sub(e.at_ms))
            .unwrap_or(i64::MAX);
        let new_episode = if changed || elapsed_since_last_ep_ms >= 3 * 3_600_000 {
            let hour_u = local_hour_f.rem_euclid(24.0).floor() as u32;
            let ep = AutobiographicalEpisode {
                at_ms: now_ms,
                local_hour: hour_u,
                activity: next_act,
                summary: next_act.natural_episode_summary(weather_summary, hour_u),
                confidence: best_prob,
            };
            if self.recent_timeline.len() >= MAX_TIMELINE_EPISODES {
                self.recent_timeline.pop_front();
            }
            self.recent_timeline.push_back(ep.clone());
            Some(ep)
        } else {
            None
        };
        self.last_tick_ms = now_ms;
        self.total_transitions = self.total_transitions.saturating_add(1);
        LifeTransitionResult {
            activity: next_act,
            activity_probs: probs,
            activity_changed: changed,
            continuity_hours: self.continuity_hours,
            new_episode,
        }
    }

    /// 导出最近 2~3 条自传体时间线摘要，确保跨天聊起自己日常绝不吃书。
    pub fn recent_timeline_summary(&self, max_items: usize) -> Vec<String> {
        self.recent_timeline
            .iter()
            .rev()
            .take(max_items)
            .rev()
            .map(|ep| format!("{:02}:00左右 · {}", ep.local_hour, ep.summary))
            .collect()
    }

    pub fn record_online_sample(&mut self, sample: LifeTrainSample) {
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    pub fn loss_and_grads(
        &self,
        sample: &LifeTrainSample,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut pre_h = [0.0_f64; LIFE_HIDDEN];
        let mut h = [0.0_f64; LIFE_HIDDEN];
        for r in 0..LIFE_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * LIFE_IN_DIM;
            for c in 0..LIFE_IN_DIM {
                acc += self.w1[row + c] * sample.x[c];
            }
            pre_h[r] = acc;
            h[r] = silu(acc);
        }

        // 1. 残差潜向量 MSE 损失
        let mut loss = 0.0;
        let mut d_out = [0.0_f64; LIFE_OUT_DIM];
        for i in 0..LIFE_LATENT_DIM {
            let mut dz = self.b2[i];
            let row = i * LIFE_HIDDEN;
            for r in 0..LIFE_HIDDEN {
                dz += self.w2[row + r] * h[r];
            }
            let pre_t = 0.65 * sample.x[i] + 0.35 * dz;
            let z_hat = pre_t.tanh();
            let diff = z_hat - sample.target_latent[i];
            loss += 0.25 * diff * diff / (LIFE_LATENT_DIM as f64);
            let d_zhat = 0.5 * diff / (LIFE_LATENT_DIM as f64);
            d_out[i] = d_zhat * (1.0 - z_hat * z_hat) * 0.35;
        }

        // 2. 6 类日常活动 Softmax 交叉熵损失
        let mut logits = [0.0_f64; LIFE_ACT_CLASSES];
        let mut max_l = f64::NEG_INFINITY;
        for k in 0..LIFE_ACT_CLASSES {
            let o = LIFE_LATENT_DIM + k;
            let mut acc = self.b2[o];
            let row = o * LIFE_HIDDEN;
            for r in 0..LIFE_HIDDEN {
                acc += self.w2[row + r] * h[r];
            }
            logits[k] = acc;
            if acc > max_l {
                max_l = acc;
            }
        }
        let mut probs = [0.0_f64; LIFE_ACT_CLASSES];
        let mut sum_e = 0.0;
        for k in 0..LIFE_ACT_CLASSES {
            probs[k] = (logits[k] - max_l).exp();
            sum_e += probs[k];
        }
        let tgt = sample.target_activity.min(LIFE_ACT_CLASSES - 1);
        for k in 0..LIFE_ACT_CLASSES {
            probs[k] /= sum_e.max(1e-12);
            let y = if k == tgt { 1.0 } else { 0.0 };
            d_out[LIFE_LATENT_DIM + k] = probs[k] - y;
        }
        loss += -probs[tgt].max(1e-9).ln();

        // 3. 反向传播
        let mut gw2 = vec![0.0; LIFE_OUT_DIM * LIFE_HIDDEN];
        let mut gb2 = vec![0.0; LIFE_OUT_DIM];
        let mut dh = [0.0_f64; LIFE_HIDDEN];
        for o in 0..LIFE_OUT_DIM {
            gb2[o] = d_out[o];
            let row = o * LIFE_HIDDEN;
            for r in 0..LIFE_HIDDEN {
                gw2[row + r] = d_out[o] * h[r];
                dh[r] += d_out[o] * self.w2[row + r];
            }
        }
        let mut gw1 = vec![0.0; LIFE_HIDDEN * LIFE_IN_DIM];
        let mut gb1 = vec![0.0; LIFE_HIDDEN];
        for r in 0..LIFE_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre_h[r]);
            gb1[r] = dpre;
            let row = r * LIFE_IN_DIM;
            for c in 0..LIFE_IN_DIM {
                gw1[row + c] = dpre * sample.x[c];
            }
        }
        (loss, gw1, gb1, gw2, gb2)
    }

    pub fn eval_loss(&self, samples: &[LifeTrainSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples.iter().map(|s| self.loss_and_grads(s).0).sum::<f64>() / (samples.len() as f64)
    }

    pub fn train_epoch(&mut self, samples: &[LifeTrainSample], lr: f64, weight_decay: f64) -> f64 {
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

pub fn bootstrap_life_dataset() -> Vec<LifeTrainSample> {
    let mk = |prev: [f64; 8],
              hour: f64,
              wknd: bool,
              energy: f64,
              sleep_p: f64,
              rain: f64,
              temp: f64,
              dt: f64,
              tgt_z: [f64; 8],
              act: LifeActivityKind|
     -> LifeTrainSample {
        LifeTrainSample {
            x: build_life_features(&prev, hour, wknd, energy, sleep_p, rain, temp, dt),
            target_latent: tgt_z,
            target_activity: act as usize,
        }
    };
    let z_sleep = [-0.8, -0.5, 0.1, -0.4, 0.0, 0.0, -0.6, 0.2];
    let z_study = [0.6, 0.7, -0.2, 0.3, -0.2, 0.1, 0.5, -0.1];
    let z_stroll = [0.5, -0.2, 0.8, 0.4, 0.2, -0.3, 0.3, 0.5];
    let z_music = [-0.2, -0.3, -0.2, 0.8, 0.3, 0.2, -0.1, 0.4];
    let z_game = [0.3, -0.4, -0.1, 0.5, 0.85, 0.1, 0.4, 0.3];
    let z_meal = [0.2, 0.0, 0.3, 0.2, 0.0, 0.85, 0.1, 0.2];

    vec![
        // 深夜睡眠压力高 → 歇着/睡觉
        mk(z_music, 2.0, false, 0.18, 0.88, 0.0, 5.0, 1.5, z_sleep, LifeActivityKind::RestingOrSleep),
        mk(z_sleep, 4.5, true, 0.15, 0.92, 0.2, 4.0, 2.0, z_sleep, LifeActivityKind::RestingOrSleep),
        // 工作日上午精力充沛 → 上课/自习
        mk(z_meal, 9.5, false, 0.82, 0.18, 0.0, 14.0, 1.5, z_study, LifeActivityKind::ClassOrStudy),
        mk(z_study, 14.5, false, 0.72, 0.30, 0.1, 18.0, 1.5, z_study, LifeActivityKind::ClassOrStudy),
        // 饭点（中午 12:00 / 傍晚 18:00）→ 吃饭/喝热饮
        mk(z_study, 12.2, false, 0.65, 0.32, 0.0, 16.0, 1.0, z_meal, LifeActivityKind::MealOrTeaBreak),
        mk(z_stroll, 18.3, true, 0.60, 0.42, 0.0, 15.0, 1.2, z_meal, LifeActivityKind::MealOrTeaBreak),
        // 晴天温和下午周末 → 校园溜达透气
        mk(z_meal, 15.5, true, 0.78, 0.25, 0.0, 20.0, 1.5, z_stroll, LifeActivityKind::CampusStroll),
        mk(z_study, 16.8, false, 0.68, 0.35, 0.0, 19.0, 1.2, z_stroll, LifeActivityKind::CampusStroll),
        // 雨天或夜色安静微倦 → 窝着听歌发呆
        mk(z_study, 16.0, true, 0.48, 0.48, 0.85, 10.0, 1.5, z_music, LifeActivityKind::ListeningMusicChill),
        mk(z_game, 22.8, false, 0.38, 0.66, 0.1, 8.0, 1.2, z_music, LifeActivityKind::ListeningMusicChill),
        // 傍晚/周末晚间精力不错 → 玩会儿 Minecraft / 折腾小爱好
        mk(z_meal, 20.5, true, 0.74, 0.36, 0.2, 12.0, 1.5, z_game, LifeActivityKind::GamingOrHobby),
        mk(z_meal, 21.0, false, 0.66, 0.44, 0.0, 11.0, 1.5, z_game, LifeActivityKind::GamingOrHobby),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autobio_life_analytical_gradients_match_finite_differences() {
        let net = NeuralAutobiographicalLifeNet::init_seeded(1229);
        assert_eq!(net.param_count(), AUTOBIO_LIFE_PARAM_COUNT);
        let sample = &bootstrap_life_dataset()[2];
        let (_, gw1, gb1, gw2, gb2) = net.loss_and_grads(sample);
        let eps = 1e-5;

        for idx in [0usize, 45, gw1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gw1[idx] - num).abs() < 1e-5, "w1[{idx}]");
        }
        for idx in [0usize, 11, gb1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.b1[idx] += eps;
            m.b1[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gb1[idx] - num).abs() < 1e-5, "b1[{idx}]");
        }
        for idx in [0usize, 70, gw2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gw2[idx] - num).abs() < 1e-5, "w2[{idx}]");
        }
        for idx in [0usize, 7, gb2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.b2[idx] += eps;
            m.b2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gb2[idx] - num).abs() < 1e-5, "b2[{idx}]");
        }
    }

    #[test]
    fn autobio_life_evolves_consistently_across_day_and_night() {
        let mut net = NeuralAutobiographicalLifeNet::bootstrapped(2026_1229);
        let t0 = 1_700_000_000_000i64;
        // 凌晨 2 点困倦 → 歇着/睡觉
        let night = net.step_life_stream(t0, 2.0, false, 0.16, 0.90, 0.0, 4.0, "晴 4℃");
        assert_eq!(night.activity, LifeActivityKind::RestingOrSleep);
        assert!(night.new_episode.is_some());

        // 工作日上午 9:30 精力充沛 → 上课/自习
        let morning = net.step_life_stream(
            t0 + 7 * 3_600_000,
            9.5,
            false,
            0.84,
            0.16,
            0.0,
            15.0,
            "晴 15℃",
        );
        assert_eq!(morning.activity, LifeActivityKind::ClassOrStudy);
        assert_eq!(net.recent_timeline.len(), 2);
    }
}
