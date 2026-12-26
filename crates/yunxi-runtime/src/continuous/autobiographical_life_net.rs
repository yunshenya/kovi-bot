// SPDX-License-Identifier: GPL-3.0-only
//! #29 默认模式网络自传体离线生活流因果 Transformer（`NeuralAutobiographicalLifeNet`，3,406 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Self-Memory System（Conway & Pleydell-Pearce, 2000）+ Attention Is All You Need（§3.1–§3.5）**：
//!   不再仅依赖 1 步 Markov MLP，而是将最近最多 8 段历史生活片段 + 当前外部环境编码成序列 Token，
//!   注入 `continuous_time_encoding(Δt)` 并送入 4 头因果 `TransformerEncoderBlock`（2,176 参数），
//!   让下午的状态真正“看见”上午连上几节课、中午有没有淋雨，从而自然演进跨天连贯不吃书的自传体时间线。

#![allow(clippy::needless_range_loop)]

use super::attention_core::{
    ATTN_D_MODEL, TRANSFORMER_BLOCK_PARAM_COUNT, TransformerBlockGrads, TransformerEncoderBlock,
    continuous_time_encoding,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const AUTOBIO_SCHEMA_VERSION: u32 = 2;
pub const LIFE_LATENT_DIM: usize = 8;
pub const LIFE_ACT_CLASSES: usize = 6;
pub const LIFE_IN_DIM: usize = LIFE_LATENT_DIM + 8; // 16
pub const LIFE_FUSE_IN: usize = ATTN_D_MODEL + LIFE_IN_DIM; // 32
pub const LIFE_HIDDEN: usize = 24;
pub const LIFE_OUT_DIM: usize = LIFE_LATENT_DIM + LIFE_ACT_CLASSES; // 14

pub const AUTOBIO_LIFE_PARAM_COUNT: usize = (ATTN_D_MODEL * LIFE_IN_DIM + ATTN_D_MODEL) // w_tok, b_tok = 272
    + TRANSFORMER_BLOCK_PARAM_COUNT // timeline_transformer = 2,176
    + (LIFE_HIDDEN * LIFE_FUSE_IN + LIFE_HIDDEN) // w1, b1 = 792
    + (LIFE_OUT_DIM * LIFE_HIDDEN + LIFE_OUT_DIM); // w2, b2 = 350 -> total 3,590

const MAX_TIMELINE_EPISODES: usize = 16;
const MAX_ATTN_EPISODES: usize = 7;
const MAX_ONLINE_SAMPLES: usize = 64;
/// 真实人类日常活动最小步进间隔（25 分钟）：防止后台 15 秒传感器轮询导致生活流高频震荡。
const MIN_LIFE_STEP_INTERVAL_MS: i64 = 25 * 60_000;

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
            Self::GamingOrHobby => {
                format!("趁空闲打开 Minecraft 慢悠悠逛了会儿、折腾点小东西{w_clause}")
            }
            Self::MealOrTeaBreak => format!("去觅了点吃的或者倒了杯热饮慢慢歇着{w_clause}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutobiographicalEpisode {
    pub at_ms: i64,
    pub local_hour: u32,
    pub activity: LifeActivityKind,
    pub summary: String,
    pub confidence: f64,
    #[serde(default)]
    pub features_16: [f64; LIFE_IN_DIM],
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
    /// 因果时间线序列（最后一个元素为当前时刻特征，前面为历史片段特征）
    #[serde(default)]
    pub history_seq: Vec<[f64; LIFE_IN_DIM]>,
    #[serde(default)]
    pub dt_secs: Vec<f64>,
    pub x: [f64; LIFE_IN_DIM],
    pub target_latent: [f64; LIFE_LATENT_DIM],
    pub target_activity: usize,
}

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

fn default_w_tok() -> Vec<f64> {
    vec![0.0; ATTN_D_MODEL * LIFE_IN_DIM]
}

fn default_b_tok() -> Vec<f64> {
    vec![0.0; ATTN_D_MODEL]
}

struct LifeGrads {
    w_tok: Vec<f64>,
    b_tok: Vec<f64>,
    tb: TransformerBlockGrads,
    w1: Vec<f64>,
    b1: Vec<f64>,
    w2: Vec<f64>,
    b2: Vec<f64>,
}

impl LifeGrads {
    fn zeros() -> Self {
        Self {
            w_tok: vec![0.0; ATTN_D_MODEL * LIFE_IN_DIM],
            b_tok: vec![0.0; ATTN_D_MODEL],
            tb: TransformerBlockGrads::zeros(),
            w1: vec![0.0; LIFE_HIDDEN * LIFE_FUSE_IN],
            b1: vec![0.0; LIFE_HIDDEN],
            w2: vec![0.0; LIFE_OUT_DIM * LIFE_HIDDEN],
            b2: vec![0.0; LIFE_OUT_DIM],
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

/// `#29 NeuralAutobiographicalLifeNet`（3,590 参数纯 Rust 因果自注意力生活流状态机）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralAutobiographicalLifeNet {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default = "default_w_tok")]
    pub w_tok: Vec<f64>,
    #[serde(default = "default_b_tok")]
    pub b_tok: Vec<f64>,
    #[serde(default)]
    pub timeline_transformer: TransformerEncoderBlock,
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
        self.w_tok.len()
            + self.b_tok.len()
            + self.timeline_transformer.param_count()
            + self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
    }

    pub fn ensure_transformer_upgraded(&mut self) {
        if self.schema_version < AUTOBIO_SCHEMA_VERSION {
            let saved_tl = std::mem::take(&mut self.recent_timeline);
            let saved_act = self.current_activity;
            let saved_lat = self.activity_latent;
            let saved_tick = self.last_tick_ms;
            let saved_tr = self.total_transitions;
            *self = Self::bootstrapped(2026_1229);
            self.recent_timeline = saved_tl;
            self.current_activity = saved_act;
            self.activity_latent = saved_lat;
            self.last_tick_ms = saved_tick;
            self.total_transitions = saved_tr;
        }
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x4c49_4645_3239_0002;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        Self {
            schema_version: AUTOBIO_SCHEMA_VERSION,
            w_tok: init_mat(ATTN_D_MODEL, LIFE_IN_DIM, &mut s),
            b_tok: vec![0.0; ATTN_D_MODEL],
            timeline_transformer: TransformerEncoderBlock::init_seeded(seed.wrapping_add(29)),
            w1: init_mat(LIFE_HIDDEN, LIFE_FUSE_IN, &mut s),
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
        for epoch in 0..260 {
            let lr = if epoch < 130 { 0.14 } else { 0.06 };
            let _ = net.train_epoch(&data, lr, 2e-4);
        }
        net.model_version = 1;
        net.schema_version = AUTOBIO_SCHEMA_VERSION;
        net
    }

    fn encode_timeline_tokens(
        &self,
        seq: &[[f64; LIFE_IN_DIM]],
        dt_secs: &[f64],
    ) -> (Vec<[f64; ATTN_D_MODEL]>, Vec<[f64; ATTN_D_MODEL]>) {
        let mut pre = Vec::with_capacity(seq.len());
        let mut toks = Vec::with_capacity(seq.len());
        for (i, x) in seq.iter().enumerate() {
            let dt = dt_secs
                .get(i)
                .copied()
                .unwrap_or(((seq.len().saturating_sub(1 + i)) as f64) * 3600.0);
            let te = continuous_time_encoding(dt);
            let mut p = [0.0_f64; ATTN_D_MODEL];
            let mut t = [0.0_f64; ATTN_D_MODEL];
            for r in 0..ATTN_D_MODEL {
                let mut acc = self.b_tok[r];
                let row = r * LIFE_IN_DIM;
                for c in 0..LIFE_IN_DIM {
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

    fn forward_seq(
        &self,
        seq: &[[f64; LIFE_IN_DIM]],
        dt_secs: &[f64],
        cur_x: &[f64; LIFE_IN_DIM],
    ) -> ([f64; LIFE_LATENT_DIM], [f64; LIFE_ACT_CLASSES]) {
        let (_, toks) = self.encode_timeline_tokens(seq, dt_secs);
        let pooled = self
            .timeline_transformer
            .encode_pooled(&toks, false, true, true);
        let mut fuse = [0.0_f64; LIFE_FUSE_IN];
        fuse[..ATTN_D_MODEL].copy_from_slice(&pooled);
        fuse[ATTN_D_MODEL..].copy_from_slice(cur_x);

        let mut h = [0.0_f64; LIFE_HIDDEN];
        for r in 0..LIFE_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * LIFE_FUSE_IN;
            for c in 0..LIFE_FUSE_IN {
                acc += self.w1[row + c] * fuse[c];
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
            next_z[i] = (0.65 * cur_x[i] + 0.35 * dz).tanh();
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
        // 最小步进节流（25 分钟）：人类不会在 15 秒内频繁切换“逛街/吃饭”，高频轮询直接保持当前状态
        if self.last_tick_ms > 0
            && now_ms >= self.last_tick_ms
            && now_ms.saturating_sub(self.last_tick_ms) < MIN_LIFE_STEP_INTERVAL_MS
        {
            let mut probs = [0.0; LIFE_ACT_CLASSES];
            probs[self.current_activity as usize] = 1.0;
            return LifeTransitionResult {
                activity: self.current_activity,
                activity_probs: probs,
                activity_changed: false,
                continuity_hours: self.continuity_hours,
                new_episode: None,
            };
        }
        let dt_hours = if self.last_tick_ms > 0 && now_ms > self.last_tick_ms {
            ((now_ms - self.last_tick_ms) as f64 / 3_600_000.0).clamp(0.25, 12.0)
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
        let mut seq: Vec<[f64; LIFE_IN_DIM]> = self
            .recent_timeline
            .iter()
            .rev()
            .take(MAX_ATTN_EPISODES)
            .rev()
            .map(|e| e.features_16)
            .collect();
        let mut dts: Vec<f64> = self
            .recent_timeline
            .iter()
            .rev()
            .take(MAX_ATTN_EPISODES)
            .rev()
            .map(|e| (now_ms.saturating_sub(e.at_ms) as f64 / 1000.0).max(0.0))
            .collect();
        seq.push(x);
        dts.push(0.0);

        let (next_z, probs) = self.forward_seq(&seq, &dts, &x);
        let (best_idx, &best_prob) = probs
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap_or((3, &0.5));
        let candidate_act = LifeActivityKind::from_idx(best_idx);
        let cur_prob = probs[self.current_activity as usize];
        let effective_continuity = self.continuity_hours + dt_hours;
        // 切换滞后门控（Hysteresis）：当前活动未持续满 45 分钟时，新活动需显著胜出才允许切换，杜绝边界抖动
        let allow_switch = self.last_tick_ms == 0
            || candidate_act == self.current_activity
            || effective_continuity >= 0.75
            || best_prob >= (cur_prob + 0.20).min(0.80);
        let next_act = if allow_switch {
            candidate_act
        } else {
            self.current_activity
        };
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
                features_16: x,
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

    fn loss_and_grads_internal(&self, sample: &LifeTrainSample) -> (f64, LifeGrads) {
        let mut g = LifeGrads::zeros();
        let mut seq = sample.history_seq.clone();
        seq.push(sample.x);
        let mut dts = sample.dt_secs.clone();
        while dts.len() < seq.len() {
            let rem = seq.len() - 1 - dts.len();
            dts.push((rem as f64) * 3600.0);
        }

        let (pre_tok, toks) = self.encode_timeline_tokens(&seq, &dts);
        let cache = self
            .timeline_transformer
            .forward_with_cache(&toks, false, true, true);

        let mut fuse = [0.0_f64; LIFE_FUSE_IN];
        fuse[..ATTN_D_MODEL].copy_from_slice(&cache.pooled);
        fuse[ATTN_D_MODEL..].copy_from_slice(&sample.x);

        let mut pre_h = [0.0_f64; LIFE_HIDDEN];
        let mut h = [0.0_f64; LIFE_HIDDEN];
        for r in 0..LIFE_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * LIFE_FUSE_IN;
            for c in 0..LIFE_FUSE_IN {
                acc += self.w1[row + c] * fuse[c];
            }
            pre_h[r] = acc;
            h[r] = silu(acc);
        }

        let mut loss = 0.0;
        let mut d_out = [0.0_f64; LIFE_OUT_DIM];
        for i in 0..LIFE_LATENT_DIM {
            let mut dz = self.b2[i];
            let row = i * LIFE_HIDDEN;
            for r in 0..LIFE_HIDDEN {
                dz += self.w2[row + r] * h[r];
            }
            let z_hat = (0.65 * sample.x[i] + 0.35 * dz).tanh();
            let diff = z_hat - sample.target_latent[i];
            loss += 0.25 * diff * diff / (LIFE_LATENT_DIM as f64);
            d_out[i] = (0.5 * diff / (LIFE_LATENT_DIM as f64)) * (1.0 - z_hat * z_hat) * 0.35;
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
        let tgt = sample.target_activity.min(LIFE_ACT_CLASSES - 1);
        for k in 0..LIFE_ACT_CLASSES {
            probs[k] /= sum_e.max(1e-12);
            let y = if k == tgt { 1.0 } else { 0.0 };
            d_out[LIFE_LATENT_DIM + k] = probs[k] - y;
        }
        loss += -probs[tgt].max(1e-9).ln();

        // Backprop MLP → TransformerEncoderBlock → w_tok / b_tok
        let mut dh = [0.0_f64; LIFE_HIDDEN];
        for o in 0..LIFE_OUT_DIM {
            g.b2[o] = d_out[o];
            let row = o * LIFE_HIDDEN;
            for r in 0..LIFE_HIDDEN {
                g.w2[row + r] = d_out[o] * h[r];
                dh[r] += d_out[o] * self.w2[row + r];
            }
        }
        let mut d_pooled = [0.0_f64; ATTN_D_MODEL];
        for r in 0..LIFE_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre_h[r]);
            g.b1[r] = dpre;
            let row = r * LIFE_FUSE_IN;
            for c in 0..LIFE_FUSE_IN {
                g.w1[row + c] = dpre * fuse[c];
            }
            for d in 0..ATTN_D_MODEL {
                d_pooled[d] += dpre * self.w1[row + d];
            }
        }
        let dx_toks = self
            .timeline_transformer
            .backward_from_pooled_grad_with_input(&cache, &d_pooled, &mut g.tb);
        for (i, xi) in seq.iter().enumerate() {
            for r in 0..ATTN_D_MODEL {
                let dpre = dx_toks[i][r] * silu_deriv(pre_tok[i][r]);
                g.b_tok[r] += dpre;
                let row = r * LIFE_IN_DIM;
                for c in 0..LIFE_IN_DIM {
                    g.w_tok[row + c] += dpre * xi[c];
                }
            }
        }
        (loss, g)
    }

    pub fn eval_loss(&self, samples: &[LifeTrainSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples
            .iter()
            .map(|s| self.loss_and_grads_internal(s).0)
            .sum::<f64>()
            / (samples.len() as f64)
    }

    pub fn train_epoch(&mut self, samples: &[LifeTrainSample], lr: f64, weight_decay: f64) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        let mut acc = LifeGrads::zeros();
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
        self.timeline_transformer
            .apply_grads(&acc.tb, lr, weight_decay);
        apply(&mut self.w1, &acc.w1, weight_decay);
        apply(&mut self.b1, &acc.b1, 0.0);
        apply(&mut self.w2, &acc.w2, weight_decay);
        apply(&mut self.b2, &acc.b2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }
}

pub fn bootstrap_life_dataset() -> Vec<LifeTrainSample> {
    let z_sleep = [-0.8, -0.5, 0.1, -0.4, 0.0, 0.0, -0.6, 0.2];
    let z_study = [0.6, 0.7, -0.2, 0.3, -0.2, 0.1, 0.5, -0.1];
    let z_stroll = [0.5, -0.2, 0.8, 0.4, 0.2, -0.3, 0.3, 0.5];
    let z_music = [-0.2, -0.3, -0.2, 0.8, 0.3, 0.2, -0.1, 0.4];
    let z_game = [0.3, -0.4, -0.1, 0.5, 0.85, 0.1, 0.4, 0.3];
    let z_meal = [0.2, 0.0, 0.3, 0.2, 0.0, 0.85, 0.1, 0.2];

    let mk = |hist: Vec<[f64; LIFE_IN_DIM]>,
              dts: Vec<f64>,
              prev: [f64; 8],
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
            history_seq: hist,
            dt_secs: dts,
            x: build_life_features(&prev, hour, wknd, energy, sleep_p, rain, temp, dt),
            target_latent: tgt_z,
            target_activity: act as usize,
        }
    };

    let h_morning_study = build_life_features(&z_meal, 9.5, false, 0.82, 0.18, 0.0, 14.0, 1.5);
    let h_rain_noon = build_life_features(&z_study, 12.2, false, 0.62, 0.34, 0.85, 11.0, 1.5);
    let h_evening_music = build_life_features(&z_game, 23.0, false, 0.35, 0.68, 0.0, 7.0, 1.2);

    vec![
        mk(
            vec![h_evening_music],
            vec![10800.0, 0.0],
            z_music,
            2.0,
            false,
            0.18,
            0.88,
            0.0,
            5.0,
            1.5,
            z_sleep,
            LifeActivityKind::RestingOrSleep,
        ),
        mk(
            vec![],
            vec![0.0],
            z_sleep,
            4.5,
            true,
            0.15,
            0.92,
            0.2,
            4.0,
            2.0,
            z_sleep,
            LifeActivityKind::RestingOrSleep,
        ),
        mk(
            vec![],
            vec![0.0],
            z_meal,
            9.5,
            false,
            0.82,
            0.18,
            0.0,
            14.0,
            1.5,
            z_study,
            LifeActivityKind::ClassOrStudy,
        ),
        mk(
            vec![h_morning_study],
            vec![18000.0, 0.0],
            z_study,
            14.5,
            false,
            0.72,
            0.30,
            0.1,
            18.0,
            1.5,
            z_study,
            LifeActivityKind::ClassOrStudy,
        ),
        mk(
            vec![h_morning_study],
            vec![9600.0, 0.0],
            z_study,
            12.2,
            false,
            0.65,
            0.32,
            0.0,
            16.0,
            1.0,
            z_meal,
            LifeActivityKind::MealOrTeaBreak,
        ),
        mk(
            vec![],
            vec![0.0],
            z_stroll,
            18.3,
            true,
            0.60,
            0.42,
            0.0,
            15.0,
            1.2,
            z_meal,
            LifeActivityKind::MealOrTeaBreak,
        ),
        mk(
            vec![],
            vec![0.0],
            z_meal,
            15.5,
            true,
            0.78,
            0.25,
            0.0,
            20.0,
            1.5,
            z_stroll,
            LifeActivityKind::CampusStroll,
        ),
        mk(
            vec![h_morning_study],
            vec![25200.0, 0.0],
            z_study,
            16.8,
            false,
            0.68,
            0.35,
            0.0,
            19.0,
            1.2,
            z_stroll,
            LifeActivityKind::CampusStroll,
        ),
        // 上午上课 + 中午淋雨 → 下午自然更想窝着听歌发呆
        mk(
            vec![h_morning_study, h_rain_noon],
            vec![23400.0, 13680.0, 0.0],
            z_study,
            16.0,
            true,
            0.48,
            0.48,
            0.85,
            10.0,
            1.5,
            z_music,
            LifeActivityKind::ListeningMusicChill,
        ),
        mk(
            vec![],
            vec![0.0],
            z_game,
            22.8,
            false,
            0.38,
            0.66,
            0.1,
            8.0,
            1.2,
            z_music,
            LifeActivityKind::ListeningMusicChill,
        ),
        mk(
            vec![],
            vec![0.0],
            z_meal,
            20.5,
            true,
            0.74,
            0.36,
            0.2,
            12.0,
            1.5,
            z_game,
            LifeActivityKind::GamingOrHobby,
        ),
        mk(
            vec![],
            vec![0.0],
            z_meal,
            21.0,
            false,
            0.66,
            0.44,
            0.0,
            11.0,
            1.5,
            z_game,
            LifeActivityKind::GamingOrHobby,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autobio_life_analytical_gradients_match_finite_differences() {
        let net = NeuralAutobiographicalLifeNet::init_seeded(1229);
        assert_eq!(net.param_count(), AUTOBIO_LIFE_PARAM_COUNT);
        let sample = &bootstrap_life_dataset()[8];
        let (_, g) = net.loss_and_grads_internal(sample);
        let eps = 1e-5;

        for idx in [0usize, 45, g.w_tok.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_tok[idx] += eps;
            m.w_tok[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w_tok[idx] - num).abs() < 1e-5, "w_tok[{idx}]");
        }
        for idx in [0usize, 77, g.tb.w_q.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.timeline_transformer.w_q[idx] += eps;
            m.timeline_transformer.w_q[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.tb.w_q[idx] - num).abs() < 1e-5, "tb.w_q[{idx}]");
        }
        for idx in [0usize, 70, g.w1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w1[idx] - num).abs() < 1e-5, "w1[{idx}]");
        }
    }

    #[test]
    fn autobio_life_evolves_consistently_across_day_and_night() {
        let mut net = NeuralAutobiographicalLifeNet::bootstrapped(2026_1229);
        let t0 = 1_700_000_000_000i64;
        let night = net.step_life_stream(t0, 2.0, false, 0.16, 0.90, 0.0, 4.0, "晴 4℃");
        assert_eq!(night.activity, LifeActivityKind::RestingOrSleep);
        assert!(night.new_episode.is_some());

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

        // 高频 15 秒轮询绝不能抖动切态或刷爆时间线
        for k in 1..=6 {
            let rapid = net.step_life_stream(
                t0 + 7 * 3_600_000 + k * 15_000,
                9.52,
                false,
                0.84,
                0.16,
                0.0,
                15.0,
                "晴 15℃",
            );
            assert!(!rapid.activity_changed);
            assert!(rapid.new_episode.is_none());
        }
        assert_eq!(net.recent_timeline.len(), 2);
    }
}
