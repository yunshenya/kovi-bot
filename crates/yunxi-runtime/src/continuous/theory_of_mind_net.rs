// SPDX-License-Identifier: GPL-3.0-only
//! #27 颞顶联合区心智理论与潜台词信念状态网（`NeuralTheoryOfMindNet`，纯 Rust 多头时序注意力）。
//!
//! 脑科学 & 论文对齐：
//! - **rTPJ / dmPFC Mentalizing（Saxe & Kanwisher, 2003）**：
//!   不同于表面情绪识别（#23）和长期关系熟人图式（#24），心智理论（Theory of Mind）专门追踪
//!   “对方此刻没直接说出口的隐藏信念状态”：对方现在忙不忙、是不是在嘴硬/口是心非、耐心还剩多少、
//!   以及此刻是不是更想安静独处；
//! - **Machine Theory of Mind（Rabinowitz et al., 2018, ToMnet）**：
//!   使用多头时序注意力扫描该房间最近若干轮互动的行为轨迹（回复间隔、字数骤变、标点/寒暄冷热、
//!   主动权占比、表层语气与行为衰减的反差），融合当前轮特征前向推断 4 维隐状态 belief，
//!   并通过连续 FiLM 系数直接调制 `#10` 韵律粒子与 `#20` 主动打扰门槛；
//! - **严格房间隔离**：每个 `room_id` 拥有独立的心智轨迹缓冲与信念快照，绝不跨房泄露。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

pub const TOM_TURN_IN_DIM: usize = 10;
pub const TOM_D_MODEL: usize = 16;
pub const TOM_N_HEADS: usize = 4;
pub const TOM_D_HEAD: usize = TOM_D_MODEL / TOM_N_HEADS; // 4
pub const TOM_CTX_DIM: usize = 8;
pub const TOM_MLP_IN: usize = TOM_D_MODEL + TOM_CTX_DIM; // 24
pub const TOM_MLP_HIDDEN: usize = 24;
pub const TOM_OUT_DIM: usize = 4; // [busy_prob, subtext_masking, patience_reserve, space_need]

pub const TOM_NET_PARAM_COUNT: usize =
    (TOM_D_MODEL * TOM_TURN_IN_DIM + TOM_D_MODEL) // w_enc, b_enc = 176
    + TOM_D_MODEL // q_probe = 16
    + TOM_D_MODEL // null_token = 16
    + 3 * (TOM_D_MODEL * TOM_D_MODEL) // w_k, w_v, w_o = 768
    + 2 * TOM_D_MODEL // ln_gamma, ln_beta = 32
    + (TOM_MLP_HIDDEN * TOM_MLP_IN + TOM_MLP_HIDDEN) // w1, b1 = 600
    + (TOM_OUT_DIM * TOM_MLP_HIDDEN + TOM_OUT_DIM); // w2, b2 = 100 -> total 1,708

const LN_EPS: f64 = 1e-5;
const MAX_HISTORY_TURNS: usize = 8;
const MAX_ONLINE_SAMPLES: usize = 96;
const MAX_TRACKED_ROOMS: usize = 128;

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

fn layer_norm_forward(
    x: &[f64; TOM_D_MODEL],
    gamma: &[f64],
    beta: &[f64],
) -> ([f64; TOM_D_MODEL], [f64; TOM_D_MODEL], f64) {
    let mean = x.iter().sum::<f64>() / (TOM_D_MODEL as f64);
    let var = x
        .iter()
        .map(|&v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / (TOM_D_MODEL as f64);
    let inv_std = 1.0 / (var + LN_EPS).sqrt();
    let mut x_hat = [0.0_f64; TOM_D_MODEL];
    let mut y = [0.0_f64; TOM_D_MODEL];
    for i in 0..TOM_D_MODEL {
        x_hat[i] = (x[i] - mean) * inv_std;
        y[i] = gamma[i] * x_hat[i] + beta[i];
    }
    (y, x_hat, inv_std)
}

fn layer_norm_backward(
    dy: &[f64; TOM_D_MODEL],
    x_hat: &[f64; TOM_D_MODEL],
    inv_std: f64,
    gamma: &[f64],
    dgamma: &mut [f64],
    dbeta: &mut [f64],
) -> [f64; TOM_D_MODEL] {
    let n = TOM_D_MODEL as f64;
    let mut dx_hat = [0.0_f64; TOM_D_MODEL];
    let mut sum_dx_hat = 0.0;
    let mut sum_dx_hat_xhat = 0.0;
    for i in 0..TOM_D_MODEL {
        dgamma[i] += dy[i] * x_hat[i];
        dbeta[i] += dy[i];
        dx_hat[i] = dy[i] * gamma[i];
        sum_dx_hat += dx_hat[i];
        sum_dx_hat_xhat += dx_hat[i] * x_hat[i];
    }
    let mut dx = [0.0_f64; TOM_D_MODEL];
    for i in 0..TOM_D_MODEL {
        dx[i] = (inv_std / n) * (n * dx_hat[i] - sum_dx_hat - x_hat[i] * sum_dx_hat_xhat);
    }
    dx
}

/// 单轮用户互动行为观测（纯客观物理量与上游神经表征，零关键词表）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TomTurnObservation {
    pub at_ms: i64,
    pub features: [f64; TOM_TURN_IN_DIM],
}

/// 构造单轮 10 维心智观测向量。
///
/// 维度定义：
/// - `0`: `chars_norm` = `ln(1 + chars) / ln(65)`
/// - `1`: `char_drop_ratio` = 与近几轮均值相比字数骤减程度 `[-1, 1]`（正值=骤短变敷衍）
/// - `2`: `reply_gap_log` = `ln(1 + gap_secs / 15) / 4`（回复拖延程度）
/// - `3`: `surface_valence` = 当前表面情绪效价 `[-1, 1]`
/// - `4`: `prior_valence` = 前文情绪效价 `[-1, 1]`
/// - `5`: `valence_surface_gap` = 表面平和/礼貌与前文低落或骤短的潜在反差 `[0, 1]`
/// - `6`: `question_engagement` = 互动延伸感（是否带问句/分享细节）`[0, 1]`
/// - `7`: `user_initiated` = 本轮是否对方主动发起 `0/1`
/// - `8`: `late_night_flag` = 深夜疲惫时段 `[0, 1]`
/// - `9`: `multimodal_mismatch` = `#23` 声文情绪反差度 `[0, 1]`
#[allow(clippy::too_many_arguments)]
pub fn build_tom_turn_features(
    chars: usize,
    avg_prev_chars: f64,
    reply_gap_secs: f64,
    surface_valence: f64,
    prior_valence: f64,
    question_engagement: f64,
    user_initiated: bool,
    late_night_flag: f64,
    multimodal_mismatch: f64,
) -> [f64; TOM_TURN_IN_DIM] {
    let chars_f = chars as f64;
    let chars_norm = (1.0 + chars_f).ln() / 65.0_f64.ln();
    let baseline = avg_prev_chars.max(6.0);
    let char_drop = ((baseline - chars_f) / baseline).clamp(-1.0, 1.0);
    let gap_log = ((1.0 + reply_gap_secs.max(0.0) / 15.0).ln() / 4.0).clamp(0.0, 1.5);
    let sv = surface_valence.clamp(-1.0, 1.0);
    let pv = prior_valence.clamp(-1.0, 1.0);
    // 当表面看似平和/略正向，但字数骤短或前文低落或声文反差大时，产生反差信号
    let surface_gap = (((sv - pv).max(0.0) * 0.55)
        + (char_drop.max(0.0) * 0.45 * (1.0 - (sv - 0.1).abs()).clamp(0.0, 1.0))
        + multimodal_mismatch.clamp(0.0, 1.0) * 0.65)
        .clamp(0.0, 1.0);
    [
        chars_norm.clamp(0.0, 1.5),
        char_drop,
        gap_log,
        sv,
        pv,
        surface_gap,
        question_engagement.clamp(0.0, 1.0),
        if user_initiated { 1.0 } else { 0.0 },
        late_night_flag.clamp(0.0, 1.0),
        multimodal_mismatch.clamp(0.0, 1.0),
    ]
}

/// 构造 8 维当前上下文融合特征。
#[allow(clippy::too_many_arguments)]
pub fn build_tom_context_features(
    current_chars_norm: f64,
    current_char_drop: f64,
    current_gap_log: f64,
    current_surface_gap: f64,
    familiarity: f64,
    recent_unanswered_by_user: f64,
    is_group: bool,
    late_night: f64,
) -> [f64; TOM_CTX_DIM] {
    [
        current_chars_norm.clamp(0.0, 1.5),
        current_char_drop.clamp(-1.0, 1.0),
        current_gap_log.clamp(0.0, 1.5),
        current_surface_gap.clamp(0.0, 1.0),
        familiarity.clamp(0.0, 1.0),
        recent_unanswered_by_user.clamp(0.0, 1.0),
        if is_group { 1.0 } else { 0.0 },
        late_night.clamp(0.0, 1.0),
    ]
}

/// `#27` 实时心智信念推断输出。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MentalStateBelief {
    /// 对方当下忙碌/分心概率 `0..1`
    pub busy_prob: f64,
    /// 对方情绪掩饰 / 口是心非 / 潜台词概率 `0..1`
    pub subtext_masking: f64,
    /// 对方当前耐心余量 `0..1`（低时应精简少打扰）
    pub patience_reserve: f64,
    /// 对方此刻想要安静独处/减少追问的倾向 `0..1`
    pub space_need: f64,
    /// 连续 FiLM 调制系数：作用在 `#10` 气泡拆分粒度上（`0.65..1.15`）
    pub prosody_granularity_scale: f64,
    /// 连续 FiLM 调制系数：叠加在 `#20` 主动打扰门槛上的偏移（`-0.06..+0.25`）
    pub initiative_restraint_bias: f64,
}

impl Default for MentalStateBelief {
    fn default() -> Self {
        Self {
            busy_prob: 0.25,
            subtext_masking: 0.15,
            patience_reserve: 0.78,
            space_need: 0.20,
            prosody_granularity_scale: 1.0,
            initiative_restraint_bias: 0.0,
        }
    }
}

impl MentalStateBelief {
    /// 仅当检测到高置信隐藏心智信号时，给出极简客观观察（绝非僵硬规则指令）。
    pub fn subtle_observation_hint(&self) -> Option<String> {
        if self.subtext_masking >= 0.64 {
            Some(format!(
                "对方回复骤简或语气反差偏明显（潜台词掩饰度 {:.0}%），可能嘴上轻描淡写但心里有点闷或累，温和接住别敷衍也别强迫倾诉。",
                self.subtext_masking * 100.0
            ))
        } else if self.space_need >= 0.68 || self.patience_reserve <= 0.32 {
            Some(format!(
                "对方当前似乎有点累或更想静静（独处倾向 {:.0}%，耐心余量 {:.0}%），简短轻盈回一下就好，别连环追问。",
                self.space_need * 100.0,
                self.patience_reserve * 100.0
            ))
        } else if self.busy_prob >= 0.70 {
            Some(format!(
                "对方回复间隔拉长且很简短，大概率手头正忙（忙碌度 {:.0}%），简短体贴不拖节奏。",
                self.busy_prob * 100.0
            ))
        } else {
            None
        }
    }
}

/// 单个房间隔离的心智状态历史。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoomMentalState {
    pub turns: VecDeque<TomTurnObservation>,
    pub last_belief: MentalStateBelief,
    pub last_updated_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TomTrainSample {
    pub turns: Vec<[f64; TOM_TURN_IN_DIM]>,
    pub ctx: [f64; TOM_CTX_DIM],
    pub target: [f64; TOM_OUT_DIM],
}

/// `#27 NeuralTheoryOfMindNet`（1,708 参数纯 Rust 多头时序注意力心智模型）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralTheoryOfMindNet {
    pub w_enc: Vec<f64>,
    pub b_enc: Vec<f64>,
    pub q_probe: Vec<f64>,
    pub null_token: Vec<f64>,
    pub w_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub ln_gamma: Vec<f64>,
    pub ln_beta: Vec<f64>,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub model_version: u64,
    pub total_inferences: u64,
    pub total_online_updates: u64,
    #[serde(default)]
    pub room_states: BTreeMap<String, RoomMentalState>,
    #[serde(default)]
    pub online_samples: Vec<TomTrainSample>,
}

struct TomGrads {
    w_enc: Vec<f64>,
    b_enc: Vec<f64>,
    q_probe: Vec<f64>,
    null_token: Vec<f64>,
    w_k: Vec<f64>,
    w_v: Vec<f64>,
    w_o: Vec<f64>,
    ln_gamma: Vec<f64>,
    ln_beta: Vec<f64>,
    w1: Vec<f64>,
    b1: Vec<f64>,
    w2: Vec<f64>,
    b2: Vec<f64>,
}

impl TomGrads {
    fn zeros() -> Self {
        Self {
            w_enc: vec![0.0; TOM_D_MODEL * TOM_TURN_IN_DIM],
            b_enc: vec![0.0; TOM_D_MODEL],
            q_probe: vec![0.0; TOM_D_MODEL],
            null_token: vec![0.0; TOM_D_MODEL],
            w_k: vec![0.0; TOM_D_MODEL * TOM_D_MODEL],
            w_v: vec![0.0; TOM_D_MODEL * TOM_D_MODEL],
            w_o: vec![0.0; TOM_D_MODEL * TOM_D_MODEL],
            ln_gamma: vec![0.0; TOM_D_MODEL],
            ln_beta: vec![0.0; TOM_D_MODEL],
            w1: vec![0.0; TOM_MLP_HIDDEN * TOM_MLP_IN],
            b1: vec![0.0; TOM_MLP_HIDDEN],
            w2: vec![0.0; TOM_OUT_DIM * TOM_MLP_HIDDEN],
            b2: vec![0.0; TOM_OUT_DIM],
        }
    }

    fn add_assign(&mut self, other: &Self) {
        let acc = |a: &mut [f64], b: &[f64]| {
            for (x, &y) in a.iter_mut().zip(b) {
                *x += y;
            }
        };
        acc(&mut self.w_enc, &other.w_enc);
        acc(&mut self.b_enc, &other.b_enc);
        acc(&mut self.q_probe, &other.q_probe);
        acc(&mut self.null_token, &other.null_token);
        acc(&mut self.w_k, &other.w_k);
        acc(&mut self.w_v, &other.w_v);
        acc(&mut self.w_o, &other.w_o);
        acc(&mut self.ln_gamma, &other.ln_gamma);
        acc(&mut self.ln_beta, &other.ln_beta);
        acc(&mut self.w1, &other.w1);
        acc(&mut self.b1, &other.b1);
        acc(&mut self.w2, &other.w2);
        acc(&mut self.b2, &other.b2);
    }
}

impl Default for NeuralTheoryOfMindNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1227)
    }
}

impl NeuralTheoryOfMindNet {
    pub fn param_count(&self) -> usize {
        self.w_enc.len()
            + self.b_enc.len()
            + self.q_probe.len()
            + self.null_token.len()
            + self.w_k.len()
            + self.w_v.len()
            + self.w_o.len()
            + self.ln_gamma.len()
            + self.ln_beta.len()
            + self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x544f_4d32_3700_0001;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        let init_vec = |n: usize, scale: f64, st: &mut u64| -> Vec<f64> {
            (0..n).map(|_| next_rand_signed(st) * scale).collect()
        };
        Self {
            w_enc: init_mat(TOM_D_MODEL, TOM_TURN_IN_DIM, &mut s),
            b_enc: vec![0.0; TOM_D_MODEL],
            q_probe: init_vec(TOM_D_MODEL, 0.25, &mut s),
            null_token: init_vec(TOM_D_MODEL, 0.15, &mut s),
            w_k: init_mat(TOM_D_MODEL, TOM_D_MODEL, &mut s),
            w_v: init_mat(TOM_D_MODEL, TOM_D_MODEL, &mut s),
            w_o: init_mat(TOM_D_MODEL, TOM_D_MODEL, &mut s),
            ln_gamma: vec![1.0; TOM_D_MODEL],
            ln_beta: vec![0.0; TOM_D_MODEL],
            w1: init_mat(TOM_MLP_HIDDEN, TOM_MLP_IN, &mut s),
            b1: vec![0.0; TOM_MLP_HIDDEN],
            w2: init_mat(TOM_OUT_DIM, TOM_MLP_HIDDEN, &mut s),
            b2: vec![-0.4, -0.8, 0.8, -0.7],
            model_version: 0,
            total_inferences: 0,
            total_online_updates: 0,
            room_states: BTreeMap::new(),
            online_samples: Vec::new(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_tom_dataset();
        for epoch in 0..600 {
            let lr = if epoch < 300 { 0.45 } else { 0.22 };
            let _ = net.train_epoch(&data, lr, 2e-4);
        }
        net.model_version = 1;
        net
    }

    /// 实时前向推理单个房间的心智信念状态（不修改历史，仅计数）。
    pub fn predict_belief(
        &self,
        turns: &[[f64; TOM_TURN_IN_DIM]],
        ctx: &[f64; TOM_CTX_DIM],
    ) -> MentalStateBelief {
        let probs = self.forward_probs(turns, ctx);
        Self::probs_to_belief(probs)
    }

    fn probs_to_belief(probs: [f64; TOM_OUT_DIM]) -> MentalStateBelief {
        let busy = probs[0].clamp(0.0, 1.0);
        let masking = probs[1].clamp(0.0, 1.0);
        let patience = probs[2].clamp(0.0, 1.0);
        let space = probs[3].clamp(0.0, 1.0);
        // 连续 FiLM 调制：对方忙或耐心低/想独处时收敛碎句拆分并提高主动打扰门槛
        let gran_scale = (1.0 - 0.25 * busy - 0.22 * space + 0.14 * (patience - 0.5))
            .clamp(0.65, 1.15);
        let init_bias =
            (0.20 * space + 0.14 * busy - 0.08 * (patience - 0.5)).clamp(-0.06, 0.28);
        MentalStateBelief {
            busy_prob: busy,
            subtext_masking: masking,
            patience_reserve: patience,
            space_need: space,
            prosody_granularity_scale: gran_scale,
            initiative_restraint_bias: init_bias,
        }
    }

    /// 记录房间最新一轮观测并返回实时心智信念状态（严格隔离每个 `room_id`）。
    pub fn observe_turn_and_infer(
        &mut self,
        room_id: &str,
        obs: TomTurnObservation,
        ctx: [f64; TOM_CTX_DIM],
    ) -> MentalStateBelief {
        if !self.room_states.contains_key(room_id) && self.room_states.len() >= MAX_TRACKED_ROOMS
            && let Some(oldest_key) = self
                .room_states
                .iter()
                .min_by_key(|(_, st)| st.last_updated_ms)
                .map(|(k, _)| k.clone())
        {
            self.room_states.remove(&oldest_key);
        }
        let at_ms = obs.at_ms;
        let history_vecs: Vec<[f64; TOM_TURN_IN_DIM]> = {
            let entry = self.room_states.entry(room_id.to_string()).or_default();
            if entry.turns.len() >= MAX_HISTORY_TURNS {
                entry.turns.pop_front();
            }
            entry.turns.push_back(obs);
            entry.turns.iter().map(|t| t.features).collect()
        };
        let belief = self.predict_belief(&history_vecs, &ctx);
        if let Some(entry) = self.room_states.get_mut(room_id) {
            entry.last_belief = belief;
            entry.last_updated_ms = at_ms;
        }
        self.total_inferences = self.total_inferences.saturating_add(1);
        belief
    }

    /// 线上自监督校准：当对方后续实际表现出沉默、热情续聊或明确需要安静时微调 ToM 权重。
    pub fn record_online_feedback(
        &mut self,
        room_id: &str,
        ctx: [f64; TOM_CTX_DIM],
        target: [f64; TOM_OUT_DIM],
    ) {
        let turns: Vec<[f64; TOM_TURN_IN_DIM]> = self
            .room_states
            .get(room_id)
            .map(|st| st.turns.iter().map(|t| t.features).collect())
            .unwrap_or_default();
        let sample = TomTrainSample { turns, ctx, target };
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    pub fn purge_room(&mut self, room_id: &str) -> bool {
        self.room_states.remove(room_id).is_some()
    }

    fn forward_probs(
        &self,
        turns: &[[f64; TOM_TURN_IN_DIM]],
        ctx: &[f64; TOM_CTX_DIM],
    ) -> [f64; TOM_OUT_DIM] {
        let tokens = self.encode_tokens(turns);
        let (_, pooled_ln) = self.attend_tokens(&tokens);
        let mut mlp_in = [0.0_f64; TOM_MLP_IN];
        mlp_in[..TOM_D_MODEL].copy_from_slice(&pooled_ln);
        mlp_in[TOM_D_MODEL..].copy_from_slice(ctx);

        let mut h = [0.0_f64; TOM_MLP_HIDDEN];
        for r in 0..TOM_MLP_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * TOM_MLP_IN;
            for c in 0..TOM_MLP_IN {
                acc += self.w1[row + c] * mlp_in[c];
            }
            h[r] = silu(acc);
        }
        let mut probs = [0.0_f64; TOM_OUT_DIM];
        for o in 0..TOM_OUT_DIM {
            let mut acc = self.b2[o];
            let row = o * TOM_MLP_HIDDEN;
            for r in 0..TOM_MLP_HIDDEN {
                acc += self.w2[row + r] * h[r];
            }
            probs[o] = sigmoid(acc);
        }
        probs
    }

    fn encode_tokens(&self, turns: &[[f64; TOM_TURN_IN_DIM]]) -> Vec<[f64; TOM_D_MODEL]> {
        let mut tokens = Vec::with_capacity(turns.len() + 1);
        let mut null_t = [0.0_f64; TOM_D_MODEL];
        null_t.copy_from_slice(&self.null_token);
        tokens.push(null_t);
        for x in turns {
            let mut tok = [0.0_f64; TOM_D_MODEL];
            for r in 0..TOM_D_MODEL {
                let mut acc = self.b_enc[r];
                let row = r * TOM_TURN_IN_DIM;
                for c in 0..TOM_TURN_IN_DIM {
                    acc += self.w_enc[row + c] * x[c];
                }
                tok[r] = silu(acc);
            }
            tokens.push(tok);
        }
        tokens
    }

    fn attend_tokens(
        &self,
        tokens: &[[f64; TOM_D_MODEL]],
    ) -> ([f64; TOM_D_MODEL], [f64; TOM_D_MODEL]) {
        let n = tokens.len();
        let mut ks = vec![[0.0_f64; TOM_D_MODEL]; n];
        let mut vs = vec![[0.0_f64; TOM_D_MODEL]; n];
        for t in 0..n {
            for r in 0..TOM_D_MODEL {
                let mut ak = 0.0;
                let mut av = 0.0;
                let row = r * TOM_D_MODEL;
                for c in 0..TOM_D_MODEL {
                    ak += self.w_k[row + c] * tokens[t][c];
                    av += self.w_v[row + c] * tokens[t][c];
                }
                ks[t][r] = ak;
                vs[t][r] = av;
            }
        }
        let scale = 1.0 / (TOM_D_HEAD as f64).sqrt();
        let mut concat = [0.0_f64; TOM_D_MODEL];
        for h in 0..TOM_N_HEADS {
            let off = h * TOM_D_HEAD;
            let mut scores = vec![0.0_f64; n];
            let mut max_s = f64::NEG_INFINITY;
            for t in 0..n {
                let mut dot = 0.0;
                for d in 0..TOM_D_HEAD {
                    dot += self.q_probe[off + d] * ks[t][off + d];
                }
                let s = dot * scale;
                scores[t] = s;
                if s > max_s {
                    max_s = s;
                }
            }
            let mut sum_e = 0.0;
            for s in &mut scores {
                *s = (*s - max_s).exp();
                sum_e += *s;
            }
            for t in 0..n {
                let w = scores[t] / sum_e.max(1e-12);
                for d in 0..TOM_D_HEAD {
                    concat[off + d] += w * vs[t][off + d];
                }
            }
        }
        let mut proj = [0.0_f64; TOM_D_MODEL];
        for r in 0..TOM_D_MODEL {
            let mut acc = self.q_probe[r]; // 残差连接
            let row = r * TOM_D_MODEL;
            for c in 0..TOM_D_MODEL {
                acc += self.w_o[row + c] * concat[c];
            }
            proj[r] = acc;
        }
        let (ln_out, _, _) = layer_norm_forward(&proj, &self.ln_gamma, &self.ln_beta);
        (proj, ln_out)
    }

    fn loss_and_grads_internal(&self, sample: &TomTrainSample) -> (f64, TomGrads) {
        let mut g = TomGrads::zeros();
        let n_turns = sample.turns.len();
        let n = n_turns + 1;

        // 1. Token 编码缓存
        let mut pre_enc = vec![[0.0_f64; TOM_D_MODEL]; n_turns];
        let mut tokens = vec![[0.0_f64; TOM_D_MODEL]; n];
        tokens[0].copy_from_slice(&self.null_token);
        for (i, x) in sample.turns.iter().enumerate() {
            for r in 0..TOM_D_MODEL {
                let mut acc = self.b_enc[r];
                let row = r * TOM_TURN_IN_DIM;
                for c in 0..TOM_TURN_IN_DIM {
                    acc += self.w_enc[row + c] * x[c];
                }
                pre_enc[i][r] = acc;
                tokens[i + 1][r] = silu(acc);
            }
        }

        // 2. 多头时序注意力前向缓存
        let mut ks = vec![[0.0_f64; TOM_D_MODEL]; n];
        let mut vs = vec![[0.0_f64; TOM_D_MODEL]; n];
        for t in 0..n {
            for r in 0..TOM_D_MODEL {
                let mut ak = 0.0;
                let mut av = 0.0;
                let row = r * TOM_D_MODEL;
                for c in 0..TOM_D_MODEL {
                    ak += self.w_k[row + c] * tokens[t][c];
                    av += self.w_v[row + c] * tokens[t][c];
                }
                ks[t][r] = ak;
                vs[t][r] = av;
            }
        }
        let scale = 1.0 / (TOM_D_HEAD as f64).sqrt();
        let mut attn_w = vec![vec![0.0_f64; n]; TOM_N_HEADS];
        let mut concat = [0.0_f64; TOM_D_MODEL];
        for h in 0..TOM_N_HEADS {
            let off = h * TOM_D_HEAD;
            let mut max_s = f64::NEG_INFINITY;
            for t in 0..n {
                let mut dot = 0.0;
                for d in 0..TOM_D_HEAD {
                    dot += self.q_probe[off + d] * ks[t][off + d];
                }
                let s = dot * scale;
                attn_w[h][t] = s;
                if s > max_s {
                    max_s = s;
                }
            }
            let mut sum_e = 0.0;
            for t in 0..n {
                attn_w[h][t] = (attn_w[h][t] - max_s).exp();
                sum_e += attn_w[h][t];
            }
            for t in 0..n {
                attn_w[h][t] /= sum_e.max(1e-12);
                for d in 0..TOM_D_HEAD {
                    concat[off + d] += attn_w[h][t] * vs[t][off + d];
                }
            }
        }
        let mut proj = [0.0_f64; TOM_D_MODEL];
        for r in 0..TOM_D_MODEL {
            let mut acc = self.q_probe[r];
            let row = r * TOM_D_MODEL;
            for c in 0..TOM_D_MODEL {
                acc += self.w_o[row + c] * concat[c];
            }
            proj[r] = acc;
        }
        let (ln_out, x_hat, inv_std) = layer_norm_forward(&proj, &self.ln_gamma, &self.ln_beta);

        // 3. 融合 MLP 前向缓存
        let mut mlp_in = [0.0_f64; TOM_MLP_IN];
        mlp_in[..TOM_D_MODEL].copy_from_slice(&ln_out);
        mlp_in[TOM_D_MODEL..].copy_from_slice(&sample.ctx);
        let mut pre_h = [0.0_f64; TOM_MLP_HIDDEN];
        let mut h = [0.0_f64; TOM_MLP_HIDDEN];
        for r in 0..TOM_MLP_HIDDEN {
            let mut acc = self.b1[r];
            let row = r * TOM_MLP_IN;
            for c in 0..TOM_MLP_IN {
                acc += self.w1[row + c] * mlp_in[c];
            }
            pre_h[r] = acc;
            h[r] = silu(acc);
        }

        // 4. 4 头二元交叉熵损失（带精确解析梯度）
        let mut loss = 0.0;
        let mut d_logit = [0.0_f64; TOM_OUT_DIM];
        for o in 0..TOM_OUT_DIM {
            let mut z = self.b2[o];
            let row = o * TOM_MLP_HIDDEN;
            for r in 0..TOM_MLP_HIDDEN {
                z += self.w2[row + r] * h[r];
            }
            let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
            let y = sample.target[o].clamp(0.0, 1.0);
            loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) / (TOM_OUT_DIM as f64);
            d_logit[o] = (p - y) / (TOM_OUT_DIM as f64);
        }

        // 5. 反向传播：MLP
        let mut dh = [0.0_f64; TOM_MLP_HIDDEN];
        for o in 0..TOM_OUT_DIM {
            g.b2[o] = d_logit[o];
            let row = o * TOM_MLP_HIDDEN;
            for r in 0..TOM_MLP_HIDDEN {
                g.w2[row + r] = d_logit[o] * h[r];
                dh[r] += d_logit[o] * self.w2[row + r];
            }
        }
        let mut d_ln_out = [0.0_f64; TOM_D_MODEL];
        for r in 0..TOM_MLP_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre_h[r]);
            g.b1[r] = dpre;
            let row = r * TOM_MLP_IN;
            for c in 0..TOM_MLP_IN {
                g.w1[row + c] = dpre * mlp_in[c];
            }
            for c in 0..TOM_D_MODEL {
                d_ln_out[c] += dpre * self.w1[row + c];
            }
        }

        // 6. 反向传播：LayerNorm + 输出投影 + 残差
        let d_proj = layer_norm_backward(
            &d_ln_out,
            &x_hat,
            inv_std,
            &self.ln_gamma,
            &mut g.ln_gamma,
            &mut g.ln_beta,
        );
        let mut d_concat = [0.0_f64; TOM_D_MODEL];
        for r in 0..TOM_D_MODEL {
            g.q_probe[r] += d_proj[r];
            let row = r * TOM_D_MODEL;
            for c in 0..TOM_D_MODEL {
                g.w_o[row + c] += d_proj[r] * concat[c];
                d_concat[c] += d_proj[r] * self.w_o[row + c];
            }
        }

        // 7. 反向传播：多头注意力
        let mut d_ks = vec![[0.0_f64; TOM_D_MODEL]; n];
        let mut d_vs = vec![[0.0_f64; TOM_D_MODEL]; n];
        for h_idx in 0..TOM_N_HEADS {
            let off = h_idx * TOM_D_HEAD;
            let mut d_alpha = vec![0.0_f64; n];
            for t in 0..n {
                for d in 0..TOM_D_HEAD {
                    d_alpha[t] += d_concat[off + d] * vs[t][off + d];
                    d_vs[t][off + d] += attn_w[h_idx][t] * d_concat[off + d];
                }
            }
            let dot_da: f64 = (0..n).map(|t| attn_w[h_idx][t] * d_alpha[t]).sum();
            for t in 0..n {
                let d_score = attn_w[h_idx][t] * (d_alpha[t] - dot_da) * scale;
                for d in 0..TOM_D_HEAD {
                    g.q_probe[off + d] += d_score * ks[t][off + d];
                    d_ks[t][off + d] += d_score * self.q_probe[off + d];
                }
            }
        }

        // 8. 反向传播：K/V 线性投影与 token 编码器
        let mut d_tokens = vec![[0.0_f64; TOM_D_MODEL]; n];
        for t in 0..n {
            for r in 0..TOM_D_MODEL {
                let row = r * TOM_D_MODEL;
                for c in 0..TOM_D_MODEL {
                    g.w_k[row + c] += d_ks[t][r] * tokens[t][c];
                    g.w_v[row + c] += d_vs[t][r] * tokens[t][c];
                    d_tokens[t][c] +=
                        d_ks[t][r] * self.w_k[row + c] + d_vs[t][r] * self.w_v[row + c];
                }
            }
        }
        for d in 0..TOM_D_MODEL {
            g.null_token[d] += d_tokens[0][d];
        }
        for (i, x) in sample.turns.iter().enumerate() {
            for r in 0..TOM_D_MODEL {
                let dpre = d_tokens[i + 1][r] * silu_deriv(pre_enc[i][r]);
                g.b_enc[r] += dpre;
                let row = r * TOM_TURN_IN_DIM;
                for c in 0..TOM_TURN_IN_DIM {
                    g.w_enc[row + c] += dpre * x[c];
                }
            }
        }
        (loss, g)
    }

    pub fn eval_loss(&self, samples: &[TomTrainSample]) -> f64 {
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
        samples: &[TomTrainSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc = TomGrads::zeros();
        for s in samples {
            let (l, g) = self.loss_and_grads_internal(s);
            total_loss += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                let grad = (gi * inv_n).clamp(-3.0, 3.0);
                *wi = *wi * (1.0 - lr * wd) - lr * grad;
            }
        };
        apply(&mut self.w_enc, &acc.w_enc, weight_decay);
        apply(&mut self.b_enc, &acc.b_enc, 0.0);
        apply(&mut self.q_probe, &acc.q_probe, weight_decay);
        apply(&mut self.null_token, &acc.null_token, weight_decay);
        apply(&mut self.w_k, &acc.w_k, weight_decay);
        apply(&mut self.w_v, &acc.w_v, weight_decay);
        apply(&mut self.w_o, &acc.w_o, weight_decay);
        apply(&mut self.ln_gamma, &acc.ln_gamma, 0.0);
        apply(&mut self.ln_beta, &acc.ln_beta, 0.0);
        apply(&mut self.w1, &acc.w1, weight_decay);
        apply(&mut self.b1, &acc.b1, 0.0);
        apply(&mut self.w2, &acc.w2, weight_decay);
        apply(&mut self.b2, &acc.b2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total_loss * inv_n
    }
}

/// 心智理论先验引导数据集（覆盖热络闲聊、忙碌简回、口是心非/情绪掩饰、疲惫求静、群聊围观等核心心智原型）。
pub fn bootstrap_tom_dataset() -> Vec<TomTrainSample> {
    let mk_sample = |turns: Vec<[f64; TOM_TURN_IN_DIM]>,
                     fam: f64,
                     unanswered: f64,
                     grp: bool,
                     night: f64,
                     target: [f64; TOM_OUT_DIM]|
     -> TomTrainSample {
        let last = turns.last().copied().unwrap_or([0.4, 0.0, 0.1, 0.2, 0.2, 0.0, 0.5, 1.0, night, 0.0]);
        TomTrainSample {
            ctx: build_tom_context_features(
                last[0], last[1], last[2], last[5], fam, unanswered, grp, night,
            ),
            turns,
            target,
        }
    };

    vec![
        // 1. 放松热络聊天：回复快、字数丰富、带延伸感
        mk_sample(
            vec![
                build_tom_turn_features(26, 22.0, 12.0, 0.55, 0.45, 0.85, true, 0.1, 0.0),
                build_tom_turn_features(32, 26.0, 9.0, 0.65, 0.55, 0.90, true, 0.1, 0.0),
            ],
            0.82,
            0.0,
            false,
            0.1,
            [0.08, 0.06, 0.92, 0.08],
        ),
        // 2. 明显嘴硬/情绪掩饰：前文低落、这一句骤短 + 表面平和 + 声文反差
        mk_sample(
            vec![
                build_tom_turn_features(30, 28.0, 18.0, -0.55, -0.20, 0.35, true, 0.5, 0.2),
                build_tom_turn_features(5, 29.0, 95.0, 0.05, -0.55, 0.05, false, 0.6, 0.72),
            ],
            0.80,
            0.1,
            false,
            0.6,
            [0.28, 0.90, 0.48, 0.45],
        ),
        // 3. 深夜强撑“没事早点睡”型口是心非（无语音，纯字数骤降+效价反差）
        mk_sample(
            vec![
                build_tom_turn_features(28, 25.0, 25.0, -0.60, -0.30, 0.25, true, 0.85, 0.1),
                build_tom_turn_features(4, 26.0, 140.0, 0.10, -0.60, 0.0, false, 0.9, 0.25),
            ],
            0.78,
            0.2,
            false,
            0.9,
            [0.32, 0.86, 0.38, 0.58],
        ),
        // 4. 手头正忙：白天回复极慢 + 仅 2~4 字简回 + 无情绪低落
        mk_sample(
            vec![
                build_tom_turn_features(4, 22.0, 420.0, 0.10, 0.20, 0.05, false, 0.0, 0.0),
                build_tom_turn_features(3, 18.0, 600.0, 0.08, 0.10, 0.0, false, 0.0, 0.0),
            ],
            0.75,
            0.65,
            false,
            0.0,
            [0.92, 0.14, 0.42, 0.62],
        ),
        // 5. 明显累了/想独处/耐心见底：深夜连发极简冷回 + 未回前文
        mk_sample(
            vec![
                build_tom_turn_features(3, 20.0, 220.0, -0.25, -0.15, 0.0, false, 0.95, 0.15),
                build_tom_turn_features(2, 16.0, 310.0, -0.35, -0.25, 0.0, false, 0.95, 0.15),
            ],
            0.70,
            0.80,
            false,
            0.95,
            [0.62, 0.35, 0.14, 0.90],
        ),
        // 6. 敞开心扉倾诉难过（表里一致低落，并非嘴硬，耐心高且想被陪伴）
        mk_sample(
            vec![
                build_tom_turn_features(42, 24.0, 14.0, -0.65, -0.50, 0.75, true, 0.4, 0.05),
                build_tom_turn_features(38, 32.0, 12.0, -0.70, -0.65, 0.80, true, 0.4, 0.05),
            ],
            0.85,
            0.0,
            false,
            0.4,
            [0.10, 0.12, 0.86, 0.12],
        ),
        // 7. 刚认识不久的新人客气对话（无历史，依靠 null_token 兜底）
        mk_sample(vec![], 0.25, 0.0, false, 0.2, [0.22, 0.12, 0.80, 0.22]),
        // 8. 大群随口插话：不忙但群体语境下克制
        mk_sample(
            vec![build_tom_turn_features(
                14, 15.0, 20.0, 0.30, 0.25, 0.55, true, 0.15, 0.0,
            )],
            0.55,
            0.0,
            true,
            0.15,
            [0.24, 0.10, 0.78, 0.26],
        ),
        // 9. 白天轻松摸鱼短句连聊：虽然短但回复飞快且主动提问 → 不忙、耐心高
        mk_sample(
            vec![
                build_tom_turn_features(8, 10.0, 4.0, 0.45, 0.40, 0.80, true, 0.0, 0.0),
                build_tom_turn_features(10, 9.0, 5.0, 0.50, 0.45, 0.85, true, 0.0, 0.0),
            ],
            0.85,
            0.0,
            false,
            0.0,
            [0.08, 0.08, 0.90, 0.10],
        ),
        // 10. 表面客气但连被追问后渐冷（耐心衰减 + 独处需求上升）
        mk_sample(
            vec![
                build_tom_turn_features(16, 22.0, 60.0, 0.05, 0.25, 0.20, false, 0.3, 0.1),
                build_tom_turn_features(5, 18.0, 180.0, -0.05, 0.05, 0.0, false, 0.35, 0.1),
            ],
            0.60,
            0.70,
            false,
            0.35,
            [0.72, 0.32, 0.22, 0.78],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tom_net_analytical_gradients_match_finite_differences() {
        let net = NeuralTheoryOfMindNet::init_seeded(2026);
        assert_eq!(net.param_count(), TOM_NET_PARAM_COUNT);
        let sample = &bootstrap_tom_dataset()[1];
        let (_, g) = net.loss_and_grads_internal(sample);
        let eps = 1e-5;

        for idx in [0usize, 19, g.w_enc.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_enc[idx] += eps;
            m.w_enc[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w_enc[idx] - num).abs() < 1e-5, "w_enc[{idx}]");
        }
        for idx in [0usize, 7, TOM_D_MODEL - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.q_probe[idx] += eps;
            m.q_probe[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.q_probe[idx] - num).abs() < 1e-5, "q_probe[{idx}]");
        }
        for idx in [0usize, 55, g.w_k.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_k[idx] += eps;
            m.w_k[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w_k[idx] - num).abs() < 1e-5, "w_k[{idx}]");
        }
        for idx in [0usize, 33, g.w1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w1[idx] - num).abs() < 1e-5, "w1[{idx}]");
        }
        for idx in [0usize, 11, g.w2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w2[idx] - num).abs() < 1e-5, "w2[{idx}]");
        }
    }

    #[test]
    fn tom_net_distinguishes_subtext_masking_busy_and_warm_chat() {
        let net = NeuralTheoryOfMindNet::bootstrapped(2026_1227);
        let data = bootstrap_tom_dataset();

        let warm = net.predict_belief(&data[0].turns, &data[0].ctx);
        let masking = net.predict_belief(&data[1].turns, &data[1].ctx);
        let busy = net.predict_belief(&data[3].turns, &data[3].ctx);
        let exhausted = net.predict_belief(&data[4].turns, &data[4].ctx);

        assert!(warm.patience_reserve > 0.75 && warm.subtext_masking < 0.25, "warm={warm:?}");
        assert!(masking.subtext_masking > 0.65, "masking={masking:?}");
        assert!(busy.busy_prob > 0.70, "busy={busy:?}");
        assert!(
            exhausted.space_need > 0.70 && exhausted.patience_reserve < 0.35,
            "exhausted={exhausted:?}"
        );
        assert!(masking.subtle_observation_hint().is_some());
    }
}
