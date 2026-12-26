// SPDX-License-Identifier: GPL-3.0-only
//! 第 20 个纯 Rust 神经网络：默想自发社交网（`NeuralSpontaneousInitiativeNet`，3,894 参数）。
//!
//! 理论与脑科学对齐（零定时打卡、零提示词工程、全链路解析反向传播）：
//! 1. **Stage 0 · Layer 0 生理与边界硬护栏**（微秒级不可绕过）：
//!    - 深夜静默时段（Asia/Shanghai 00:30–07:30）不主动打扰；
//!    - 上次主动发起对方未回（`unanswered_outreach_streak >= 1`）绝不连环追发；
//!    - 距上次聊天 < 3 小时、距上次主动 < 8 小时、24 小时内达上限（默认 2 次）或精力过低 → 直接闭嘴；
//! 2. **Stage 1 · 连续时间因果自注意力编码器（*Attention Is All You Need* §3.2.2 + §3.5，2,176 参数）**：
//!    - 直接复用 `TransformerEncoderBlock`（4 头缩放点积因果自注意力 + Add&LN + FFN + Add&LN）与
//!      `continuous_time_encoding(Δt)`，从与该人的互动时间线（消息、沉默、动态、历史主动成败）学出专属作息与节奏查询 `q_rhythm`；
//! 3. **Stage 2 · 默认模式网络（DMN）4 头交叉注意力 + 可学习 `∅` 空槽（§3.2.3，1,045 参数）**：
//!    - `Q = q_rhythm + 0.5 * self_ctx_16`（此刻节奏 + 芸汐真实神经状态）
//!    - `K, V = [m_∅(空槽), 海马体未完挂念 / 对方新动态 / 芸汐近期小经历]`
//!    - 若注意力坍缩到空槽 `m_∅`（没有真值得提的事），直接安静待着（0 LLM Token）；
//!    - 若某条真实记忆 `m_j*` 胜出，产生“突然想起”的真实动机火花 `c_spark`；
//! 4. **Stage 3 · 神经时间点过程强度头（Transformer Hawkes Process，673 参数）**：
//!    - 从 `[q_rhythm || c_spark || self_affect_8]` 输出连续瞬时开口强度
//!      `λ(t) = softplus(u) * (1 - α_∅)` 与时间窗触发概率 `p = 1 - exp(-λ(t) * Δt)`，
//!      再结合 INTACT-JEPA 反事实净收益门控，消灭机械整点打卡感；
//! 5. **Stage 4 · 隐式反馈在线自学习与睡眠巩固**：
//!    - 追踪发出后 6 小时内对方是否温暖秒回、简短敷衍、冷处理或嫌烦，自动解析反向传播更新全部 3,894 个参数。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::attention_core::{
    ATTN_D_HEAD, ATTN_D_MODEL, ATTN_N_HEADS, TRANSFORMER_BLOCK_PARAM_COUNT, TransformerBlockGrads,
    TransformerEncoderBlock, TransformerForwardCache, continuous_time_encoding,
};
use super::self_state::shanghai_minute_of_day;
use super::semantic_embed::encode_semantic_16;

pub const INITIATIVE_SELF_AFFECT_DIM: usize = 8;
pub const INITIATIVE_HAWKES_IN: usize = ATTN_D_MODEL + ATTN_D_MODEL + INITIATIVE_SELF_AFFECT_DIM; // 40
pub const INITIATIVE_HAWKES_H: usize = 16;

/// Stage 2 DMN 4 头交叉注意力 + 可学习空槽参数量：4*256 + 16 + 1 + 4 = 1,045
pub const DMN_CROSS_ATTN_PARAM_COUNT: usize =
    4 * ATTN_D_MODEL * ATTN_D_MODEL + ATTN_D_MODEL + 1 + ATTN_N_HEADS;

/// Stage 3 Hawkes 强度 MLP 参数量：16*40 + 16 + 16 + 1 = 673
pub const HAWKES_HEAD_PARAM_COUNT: usize =
    INITIATIVE_HAWKES_H * INITIATIVE_HAWKES_IN + INITIATIVE_HAWKES_H + INITIATIVE_HAWKES_H + 1;

/// 第 20 个纯 Rust 神经网络总参数量：2,176 + 1,045 + 673 = 3,894
pub const INITIATIVE_NET_PARAM_COUNT: usize =
    TRANSFORMER_BLOCK_PARAM_COUNT + DMN_CROSS_ATTN_PARAM_COUNT + HAWKES_HEAD_PARAM_COUNT;

pub const INITIATIVE_SCHEMA_VERSION: u32 = 2;
pub const MAX_TIMELINE_EVENTS: usize = 12;
pub const MAX_SPARK_CANDIDATES: usize = 10;
const MAX_ONLINE_SAMPLES: usize = 120;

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
    if x > 20.0 {
        x
    } else if x < -20.0 {
        x.exp()
    } else {
        (1.0 + x.exp()).ln()
    }
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

fn mat_vec_16(w: &[f64], x: &[f64; ATTN_D_MODEL]) -> [f64; ATTN_D_MODEL] {
    let mut out = [0.0_f64; ATTN_D_MODEL];
    for i in 0..ATTN_D_MODEL {
        let row = i * ATTN_D_MODEL;
        let mut s = 0.0;
        for j in 0..ATTN_D_MODEL {
            s += w[row + j] * x[j];
        }
        out[i] = s;
    }
    out
}

fn mat_vec_16_backward(
    w: &[f64],
    x: &[f64; ATTN_D_MODEL],
    dy: &[f64; ATTN_D_MODEL],
    gw: &mut [f64],
) -> [f64; ATTN_D_MODEL] {
    let mut dx = [0.0_f64; ATTN_D_MODEL];
    for i in 0..ATTN_D_MODEL {
        let row = i * ATTN_D_MODEL;
        let dyi = dy[i];
        for j in 0..ATTN_D_MODEL {
            gw[row + j] += dyi * x[j];
            dx[j] += dyi * w[row + j];
        }
    }
    dx
}

/// 互动时间线事件类别（供 Stage 1 连续时间因果自注意力编码）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitiativeEventKind {
    UserMessage,
    SelfMessage,
    UserSocialPost,
    OutreachWelcomed,
    OutreachIgnored,
    OutreachAnnoyed,
}

/// 时间线上的一条历史事件。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitiativeTimelineEvent {
    pub at_ms: i64,
    pub kind: InitiativeEventKind,
    pub warmth: f64,
    pub unfinished: bool,
    pub response_latency_min: f64,
    pub text: String,
}

/// DMN 交叉注意力的记忆/动态候选火花源。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemorySparkCandidate {
    pub key_tag: String,
    pub source_kind: String,
    pub text: String,
    pub salience: f64,
    pub freshness: f64,
    pub emotional_intensity: f64,
    pub unfinished_thread: bool,
    pub is_user_post: bool,
    pub novelty: f64,
}

/// 单个房间/联系人的 Layer 0 生理与防骚扰状态。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoomInitiativeState {
    pub last_user_activity_ms: i64,
    pub last_self_message_ms: i64,
    pub last_outreach_ms: i64,
    pub unanswered_outreach_streak: u32,
    pub outreach_timestamps_24h: Vec<i64>,
    pub suppressed_until_ms: i64,
    pub timeline: Vec<InitiativeTimelineEvent>,
}

/// 发出自发主动消息后挂起的异步反馈追踪单（用于 0 打扰隐式在线强化学习）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingOutreachTracker {
    #[serde(default)]
    pub delivery_id: Option<String>,
    /// 运行时仍结算防打扰节流。只有创建和结算均获准时才能更新权重。
    #[serde(default)]
    pub training_allowed: bool,
    pub room_id: String,
    pub sent_at_ms: i64,
    pub spark_tag: String,
    pub spark_text: String,
    pub chosen_slot: usize,
    pub timeline_tokens: Vec<[f64; ATTN_D_MODEL]>,
    pub self_ctx_16: [f64; ATTN_D_MODEL],
    pub self_affect_8: [f64; INITIATIVE_SELF_AFFECT_DIM],
    pub candidate_keys: Vec<[f64; ATTN_D_MODEL]>,
    pub candidate_biases: Vec<f64>,
}

/// 离线/在线巩固训练样本（持久化并参与睡眠期验证门禁巩固）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitiativeTrainingSample {
    pub timeline_tokens: Vec<[f64; ATTN_D_MODEL]>,
    pub self_ctx_16: [f64; ATTN_D_MODEL],
    pub self_affect_8: [f64; INITIATIVE_SELF_AFFECT_DIM],
    pub candidate_keys: Vec<[f64; ATTN_D_MODEL]>,
    pub candidate_biases: Vec<f64>,
    /// 真实标签：此刻是否适合主动开口（0.0 = 应保持安静，1.0 = 值得自然开口）。
    pub target_open: f64,
    /// Cross-Attention 目标槽位：0 表示 `∅` 空槽，1..=M 表示具体胜出记忆槽位。
    pub target_slot: usize,
    pub sample_weight: f64,
    pub recorded_at_ms: i64,
}

/// Layer 0 硬边界防骚扰配置（不可被神经网络覆盖）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitiativeGuardConfig {
    /// 静默夜间起始分钟（Asia/Shanghai，默认 00:30 = 30）。
    pub quiet_start_min: u16,
    /// 静默夜间结束分钟（Asia/Shanghai，默认 07:30 = 450）。
    pub quiet_end_min: u16,
    /// 距上次对话最短间隔（毫秒，默认 3 小时）。
    pub min_silence_since_chat_ms: i64,
    /// 两次自发找人最短冷却（毫秒，默认 8 小时）。
    pub min_outreach_cooldown_ms: i64,
    /// 单人 24 小时最多自发找几次（默认 2 次）。
    pub max_outreach_per_24h: usize,
    /// 最低允许主动的精力阈值（默认 0.24）。
    pub min_energy: f64,
    /// 主动发出后无回复判定为“冷处理”的超期时间（默认 6 小时）。
    pub ignore_timeout_ms: i64,
}

impl Default for InitiativeGuardConfig {
    fn default() -> Self {
        Self {
            quiet_start_min: 30,
            quiet_end_min: 450,
            min_silence_since_chat_ms: 3 * 3_600_000,
            min_outreach_cooldown_ms: 8 * 3_600_000,
            max_outreach_per_24h: 2,
            min_energy: 0.24,
            ignore_timeout_ms: 6 * 3_600_000,
        }
    }
}

/// 单次默想评估完整输出（含可解释注意力权重、空槽概率、Hawkes 强度与最终放行结论）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitiativeEvaluation {
    pub allowed_by_layer0: bool,
    pub layer0_block_reason: Option<String>,
    /// DMN Cross-Attention 分配给 `∅` 空槽（“没什么非说不可”）的概率。
    pub null_slot_prob: f64,
    /// 4 个 DMN 注意力头的动态门控分布。
    pub dmn_head_gates: [f64; ATTN_N_HEADS],
    /// 各候选记忆的注意力权重（不含空槽，长度等于候选数）。
    pub spark_weights: Vec<f64>,
    pub best_spark_idx: Option<usize>,
    pub best_spark_weight: f64,
    pub best_spark_tag: Option<String>,
    pub best_spark_text: Option<String>,
    /// Hawkes 瞬时开口强度 `λ(t)`（次/小时）。
    pub hawkes_intensity: f64,
    /// 综合开口置信概率 `p_open = sigmoid(u) * (1 - alpha_null)`。
    pub open_prob: f64,
    /// 在本心跳时间窗 `dt_hours` 内的自然泊松触发概率 `1 - exp(-λ(t)*dt)`。
    pub window_trigger_prob: f64,
    /// 最终是否决定本次开口（经 Layer 0 + 空槽竞争 + 强度阈值 + 随机性判定）。
    pub should_initiate: bool,
    pub rationale: String,
}

/// 将互动时间线编码为连续时间位置编码的 16 维序列（供 Stage 1 因果自注意力使用）。
pub fn encode_timeline_tokens(
    events: &[InitiativeTimelineEvent],
    now_ms: i64,
) -> Vec<[f64; ATTN_D_MODEL]> {
    if events.is_empty() {
        let mut idle = [0.0_f64; ATTN_D_MODEL];
        let min_of_day = shanghai_minute_of_day(now_ms) as f64;
        let angle = 2.0 * std::f64::consts::PI * (min_of_day / 1440.0);
        idle[8] = angle.sin();
        idle[9] = angle.cos();
        return vec![idle];
    }
    let slice_start = events.len().saturating_sub(MAX_TIMELINE_EVENTS);
    events[slice_start..]
        .iter()
        .map(|ev| {
            let mut tok = [0.0_f64; ATTN_D_MODEL];
            match ev.kind {
                InitiativeEventKind::UserMessage => tok[0] = 1.0,
                InitiativeEventKind::SelfMessage => tok[1] = 1.0,
                InitiativeEventKind::UserSocialPost => tok[2] = 1.0,
                InitiativeEventKind::OutreachWelcomed => {
                    tok[3] = 1.0;
                    tok[4] = 1.0;
                }
                InitiativeEventKind::OutreachIgnored => {
                    tok[3] = 1.0;
                    tok[4] = -0.8;
                }
                InitiativeEventKind::OutreachAnnoyed => {
                    tok[3] = 1.0;
                    tok[4] = -1.2;
                }
            }
            tok[5] = ev.warmth.clamp(-1.0, 1.0);
            tok[6] = if ev.unfinished { 1.0 } else { 0.0 };
            tok[7] = (ev.response_latency_min.max(0.0).ln_1p() / 6.0).clamp(0.0, 1.0);
            let min_of_day = shanghai_minute_of_day(ev.at_ms) as f64;
            let angle = 2.0 * std::f64::consts::PI * (min_of_day / 1440.0);
            tok[8] = angle.sin();
            tok[9] = angle.cos();
            let sem = encode_semantic_16(&ev.text);
            for k in 0..6 {
                tok[10 + k] = f64::from(sem[k]) * 0.65;
            }
            let dt_sec = (now_ms.saturating_sub(ev.at_ms) as f64 / 1000.0).max(0.0);
            let te = continuous_time_encoding(dt_sec);
            for d in 0..ATTN_D_MODEL {
                tok[d] += 0.28 * te[d];
            }
            tok
        })
        .collect()
}

/// 将单条记忆/动态候选火花编码为 16 维键向量与先验显著度偏置（供 Stage 2 DMN Cross-Attention 使用）。
pub fn encode_spark_candidate(cand: &MemorySparkCandidate) -> ([f64; ATTN_D_MODEL], f64) {
    let sem = encode_semantic_16(&cand.text);
    let mut key = [0.0_f64; ATTN_D_MODEL];
    for d in 0..10 {
        key[d] = f64::from(sem[d]) * 0.85;
    }
    key[10] = cand.salience.clamp(0.0, 1.5);
    key[11] = cand.freshness.clamp(0.0, 1.0);
    key[12] = cand.emotional_intensity.clamp(0.0, 1.0);
    key[13] = if cand.unfinished_thread { 1.0 } else { 0.0 };
    key[14] = if cand.is_user_post { 1.0 } else { 0.0 };
    key[15] = cand.novelty.clamp(0.0, 1.0);

    let salience_bias = 0.55 * cand.salience.clamp(0.0, 1.5)
        + 0.45 * cand.freshness.clamp(0.0, 1.0)
        + 0.50 * cand.emotional_intensity.clamp(0.0, 1.0)
        + if cand.unfinished_thread { 0.65 } else { 0.0 }
        + if cand.is_user_post { 0.45 } else { 0.0 }
        + 0.25 * cand.novelty.clamp(0.0, 1.0)
        - 0.75;
    (key, salience_bias)
}

/// 构造此刻芸汐自身的 16 维情境查询偏置与 8 维情感/节奏输入。
pub fn encode_self_initiative_state(
    now_ms: i64,
    energy: f64,
    valence: f64,
    arousal: f64,
    curiosity: f64,
    hours_since_last_chat: f64,
    unanswered_streak: u32,
) -> ([f64; ATTN_D_MODEL], [f64; INITIATIVE_SELF_AFFECT_DIM]) {
    let min_of_day = shanghai_minute_of_day(now_ms) as f64;
    let angle = 2.0 * std::f64::consts::PI * (min_of_day / 1440.0);
    let sin_h = angle.sin();
    let cos_h = angle.cos();
    let gap_norm = (hours_since_last_chat.max(0.0).ln_1p() / 4.0).clamp(0.0, 1.5);
    let streak_pen = (unanswered_streak as f64).clamp(0.0, 3.0) / 3.0;

    let mut ctx16 = [0.0_f64; ATTN_D_MODEL];
    ctx16[0] = energy.clamp(0.0, 1.0);
    ctx16[1] = valence.clamp(-1.0, 1.0);
    ctx16[2] = arousal.clamp(0.0, 1.0);
    ctx16[3] = curiosity.clamp(0.0, 1.0);
    ctx16[4] = gap_norm;
    ctx16[5] = streak_pen;
    ctx16[6] = sin_h;
    ctx16[7] = cos_h;
    ctx16[10] = curiosity.clamp(0.0, 1.0) * 0.8 + energy.clamp(0.0, 1.0) * 0.3;
    ctx16[11] = gap_norm * 0.7;
    ctx16[12] = (valence.abs() + arousal).clamp(0.0, 1.5) * 0.6;
    ctx16[13] = gap_norm.min(1.0);
    ctx16[14] = curiosity.clamp(0.0, 1.0);
    ctx16[15] = energy.clamp(0.0, 1.0) * (1.0 - streak_pen);

    let affect8 = [
        energy.clamp(0.0, 1.0),
        valence.clamp(-1.0, 1.0),
        arousal.clamp(0.0, 1.0),
        curiosity.clamp(0.0, 1.0),
        gap_norm,
        streak_pen,
        sin_h,
        cos_h,
    ];
    (ctx16, affect8)
}

#[derive(Clone, Debug)]
struct InitiativeForwardCache {
    rhythm_cache: TransformerForwardCache,
    q_dmn: [f64; ATTN_D_MODEL],
    q_proj: [f64; ATTN_D_MODEL],
    /// `slots[0]` 为 `null_key`，`slots[1..=M]` 为各候选记忆键。
    slots: Vec<[f64; ATTN_D_MODEL]>,
    k_proj: Vec<[f64; ATTN_D_MODEL]>,
    v_proj: Vec<[f64; ATTN_D_MODEL]>,
    head_attn: Vec<Vec<f64>>,
    head_gates: [f64; ATTN_N_HEADS],
    fused_alpha: Vec<f64>,
    concat_v: [f64; ATTN_D_MODEL],
    hawkes_in: [f64; INITIATIVE_HAWKES_IN],
    hawkes_pre: [f64; INITIATIVE_HAWKES_H],
    hawkes_act: [f64; INITIATIVE_HAWKES_H],
    sig_u: f64,
    open_prob: f64,
    hawkes_intensity: f64,
}

#[derive(Clone, Debug)]
struct InitiativeGrads {
    rhythm: TransformerBlockGrads,
    dmn_w_q: Vec<f64>,
    dmn_w_k: Vec<f64>,
    dmn_w_v: Vec<f64>,
    dmn_w_o: Vec<f64>,
    null_key: [f64; ATTN_D_MODEL],
    null_bias: f64,
    head_gate: [f64; ATTN_N_HEADS],
    hawkes_w1: Vec<f64>,
    hawkes_b1: Vec<f64>,
    hawkes_w2: Vec<f64>,
    hawkes_b2: f64,
}

impl InitiativeGrads {
    fn zeros() -> Self {
        Self {
            rhythm: TransformerBlockGrads::zeros(),
            dmn_w_q: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            dmn_w_k: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            dmn_w_v: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            dmn_w_o: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            null_key: [0.0; ATTN_D_MODEL],
            null_bias: 0.0,
            head_gate: [0.0; ATTN_N_HEADS],
            hawkes_w1: vec![0.0; INITIATIVE_HAWKES_H * INITIATIVE_HAWKES_IN],
            hawkes_b1: vec![0.0; INITIATIVE_HAWKES_H],
            hawkes_w2: vec![0.0; INITIATIVE_HAWKES_H],
            hawkes_b2: 0.0,
        }
    }
}

/// 第 20 个纯 Rust 神经网络：默想自发社交网（3,894 参数）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NeuralSpontaneousInitiativeNet {
    pub schema_version: u32,
    pub model_version: u64,
    /// Stage 1: 连续时间因果自注意力编码器（2,176 参数）。
    pub rhythm_encoder: TransformerEncoderBlock,
    /// Stage 2: DMN 4 头交叉注意力投影矩阵与可学习 `∅` 空槽（1,045 参数）。
    pub dmn_w_q: Vec<f64>,
    pub dmn_w_k: Vec<f64>,
    pub dmn_w_v: Vec<f64>,
    pub dmn_w_o: Vec<f64>,
    pub null_key: [f64; ATTN_D_MODEL],
    pub null_bias: f64,
    pub head_gate: [f64; ATTN_N_HEADS],
    /// Stage 3: Transformer Hawkes 连续强度 MLP（673 参数）。
    pub hawkes_w1: Vec<f64>,
    pub hawkes_b1: Vec<f64>,
    pub hawkes_w2: Vec<f64>,
    pub hawkes_b2: f64,
    /// Layer 0 硬边界配置。
    #[serde(default)]
    pub guard: InitiativeGuardConfig,
    /// 按房间/联系人独立维护的互动时间线与防骚扰状态。
    #[serde(default)]
    pub rooms: BTreeMap<String, RoomInitiativeState>,
    /// 待回收隐式反馈的主动消息追踪单（key = room_id）。
    #[serde(default)]
    pub pending_outreach: BTreeMap<String, PendingOutreachTracker>,
    /// 在线采集的成败样本（供后台睡眠巩固重放）。
    #[serde(default)]
    pub online_samples: Vec<InitiativeTrainingSample>,
    #[serde(default)]
    pub bootstrapped_with_static_embed: bool,
    #[serde(default)]
    pub total_evaluations: u64,
    #[serde(default)]
    pub total_initiations: u64,
    #[serde(default)]
    pub total_online_updates: u64,
}

impl Default for NeuralSpontaneousInitiativeNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1225)
    }
}

impl NeuralSpontaneousInitiativeNet {
    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed.max(1) ^ 0x494e_4954_4941_5445;
        let sc_attn = (1.0 / (ATTN_D_MODEL as f64)).sqrt() * 0.55;
        let sc_h1 = (2.0 / (INITIATIVE_HAWKES_IN + INITIATIVE_HAWKES_H) as f64).sqrt();
        let sc_h2 = (1.0 / (INITIATIVE_HAWKES_H as f64)).sqrt();

        // 近保距初始化 DMN Q/K 矩阵，保留 16 维语义与显著度对齐初态，再用冷启动数据精细学出分寸
        let mut dmn_w_q: Vec<f64> = (0..ATTN_D_MODEL * ATTN_D_MODEL)
            .map(|_| next_rand_signed(&mut s) * sc_attn * 0.4)
            .collect();
        let mut dmn_w_k: Vec<f64> = (0..ATTN_D_MODEL * ATTN_D_MODEL)
            .map(|_| next_rand_signed(&mut s) * sc_attn * 0.4)
            .collect();
        let mut dmn_w_v: Vec<f64> = (0..ATTN_D_MODEL * ATTN_D_MODEL)
            .map(|_| next_rand_signed(&mut s) * sc_attn * 0.4)
            .collect();
        let mut dmn_w_o: Vec<f64> = (0..ATTN_D_MODEL * ATTN_D_MODEL)
            .map(|_| next_rand_signed(&mut s) * sc_attn * 0.4)
            .collect();
        for i in 0..ATTN_D_MODEL {
            dmn_w_q[i * ATTN_D_MODEL + i] += 0.65;
            dmn_w_k[i * ATTN_D_MODEL + i] += 0.65;
            dmn_w_v[i * ATTN_D_MODEL + i] += 0.60;
            dmn_w_o[i * ATTN_D_MODEL + i] += 0.60;
        }
        let mut null_key = [0.0_f64; ATTN_D_MODEL];
        for v in &mut null_key {
            *v = next_rand_signed(&mut s) * 0.15;
        }

        Self {
            schema_version: INITIATIVE_SCHEMA_VERSION,
            model_version: 1,
            rhythm_encoder: TransformerEncoderBlock::init_seeded(seed.wrapping_add(313)),
            dmn_w_q,
            dmn_w_k,
            dmn_w_v,
            dmn_w_o,
            null_key,
            null_bias: 0.35, // 冷启动略微偏向安静克制（宁可安静也不贸然尬聊）
            head_gate: [0.0; ATTN_N_HEADS],
            hawkes_w1: (0..INITIATIVE_HAWKES_H * INITIATIVE_HAWKES_IN)
                .map(|_| next_rand_signed(&mut s) * sc_h1)
                .collect(),
            hawkes_b1: vec![0.0; INITIATIVE_HAWKES_H],
            hawkes_w2: (0..INITIATIVE_HAWKES_H)
                .map(|_| next_rand_signed(&mut s) * sc_h2)
                .collect(),
            hawkes_b2: -0.35,
            guard: InitiativeGuardConfig::default(),
            rooms: BTreeMap::new(),
            pending_outreach: BTreeMap::new(),
            online_samples: Vec::new(),
            bootstrapped_with_static_embed: false,
            total_evaluations: 0,
            total_initiations: 0,
            total_online_updates: 0,
        }
    }

    /// 用合成人类社交节奏与记忆火花分布冷启动预训练，使开箱即具备“有真挂念才开口、没事安静待着”的直觉。
    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let mut dataset = bootstrap_initiative_dataset();
        let mut rng = seed.max(1) ^ 0x5150_4f4e_5441_4e45;
        for _epoch in 0..46 {
            // 每轮确定性 Fisher-Yates 洗牌，防止正负样本成块顺序导致末段漂移
            for i in (1..dataset.len()).rev() {
                rng = rng
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let j = ((rng >> 16) as usize) % (i + 1);
                dataset.swap(i, j);
            }
            net.train_epoch(&dataset, 0.028, 3e-4);
        }
        net.model_version = 2;
        net.bootstrapped_with_static_embed = super::semantic_embed::global_embedder().is_some();
        net
    }

    /// 静态多语言词向量加载就绪后，在真实 50 万词表语义空间里重建冷启动先验权重，并保留/重放已有联系人状态与在线反馈样本。
    pub fn rebootstrap_with_current_embedder(&mut self) {
        let mut fresh = Self::bootstrapped(2026_1225);
        fresh.guard = self.guard.clone();
        fresh.rooms = self.rooms.clone();
        fresh.pending_outreach = self.pending_outreach.clone();
        fresh.online_samples = self.online_samples.clone();
        fresh.total_evaluations = self.total_evaluations;
        fresh.total_initiations = self.total_initiations;
        fresh.total_online_updates = self.total_online_updates;
        if !fresh.online_samples.is_empty() {
            let replay = fresh.online_samples.clone();
            for _ in 0..4 {
                fresh.train_epoch(&replay, 0.02, 2.5e-4);
            }
        }
        fresh.model_version = self.model_version.max(2) + 1;
        *self = fresh;
    }

    pub fn param_count(&self) -> usize {
        self.rhythm_encoder.param_count()
            + self.dmn_w_q.len()
            + self.dmn_w_k.len()
            + self.dmn_w_v.len()
            + self.dmn_w_o.len()
            + self.null_key.len()
            + 1
            + self.head_gate.len()
            + self.hawkes_w1.len()
            + self.hawkes_b1.len()
            + self.hawkes_w2.len()
            + 1
    }

    fn forward_with_cache(
        &self,
        timeline_tokens: &[[f64; ATTN_D_MODEL]],
        self_ctx_16: &[f64; ATTN_D_MODEL],
        self_affect_8: &[f64; INITIATIVE_SELF_AFFECT_DIM],
        candidate_keys: &[[f64; ATTN_D_MODEL]],
        candidate_biases: &[f64],
    ) -> InitiativeForwardCache {
        // Stage 1: 4 头因果自注意力编码互动节奏
        let rhythm_cache =
            self.rhythm_encoder
                .forward_with_cache(timeline_tokens, true, true, true);
        let q_rhythm = rhythm_cache.pooled;

        // Stage 2: DMN 4 头交叉注意力（Slot 0 = ∅ 空槽，Slots 1..=M = 记忆/动态火花）
        let mut q_dmn = [0.0_f64; ATTN_D_MODEL];
        for d in 0..ATTN_D_MODEL {
            q_dmn[d] = q_rhythm[d] + 0.5 * self_ctx_16[d];
        }
        let q_proj = mat_vec_16(&self.dmn_w_q, &q_dmn);

        let m_count = candidate_keys.len().min(MAX_SPARK_CANDIDATES);
        let total_slots = 1 + m_count;
        let mut slots = Vec::with_capacity(total_slots);
        let mut slot_biases = Vec::with_capacity(total_slots);
        slots.push(self.null_key);
        slot_biases.push(self.null_bias);
        for j in 0..m_count {
            slots.push(candidate_keys[j]);
            slot_biases.push(candidate_biases.get(j).copied().unwrap_or(0.0));
        }

        let k_proj: Vec<[f64; ATTN_D_MODEL]> =
            slots.iter().map(|s| mat_vec_16(&self.dmn_w_k, s)).collect();
        let mut v_proj: Vec<[f64; ATTN_D_MODEL]> = Vec::with_capacity(total_slots);
        // 空槽 Value 固定为零向量（坍缩到空槽代表无火花注入）
        v_proj.push([0.0_f64; ATTN_D_MODEL]);
        for j in 1..total_slots {
            v_proj.push(mat_vec_16(&self.dmn_w_v, &slots[j]));
        }

        // 4 头门控归一化
        let max_g = self
            .head_gate
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let mut head_gates = [0.0_f64; ATTN_N_HEADS];
        let mut sum_g = 0.0;
        for h in 0..ATTN_N_HEADS {
            head_gates[h] = (self.head_gate[h] - max_g).exp();
            sum_g += head_gates[h];
        }
        for h in 0..ATTN_N_HEADS {
            head_gates[h] /= sum_g.max(1e-12);
        }

        let scale = 1.0 / (ATTN_D_HEAD as f64).sqrt();
        let mut head_attn = vec![vec![0.0_f64; total_slots]; ATTN_N_HEADS];
        let mut fused_alpha = vec![0.0_f64; total_slots];
        let mut concat_v = [0.0_f64; ATTN_D_MODEL];

        for h in 0..ATTN_N_HEADS {
            let off = h * ATTN_D_HEAD;
            let mut scores = vec![0.0_f64; total_slots];
            let mut max_s = f64::NEG_INFINITY;
            for j in 0..total_slots {
                let mut dot = 0.0;
                for d in 0..ATTN_D_HEAD {
                    dot += q_proj[off + d] * k_proj[j][off + d];
                }
                scores[j] = dot * scale + slot_biases[j];
                if scores[j] > max_s {
                    max_s = scores[j];
                }
            }
            let mut sum_e = 0.0;
            for j in 0..total_slots {
                let e = (scores[j] - max_s).exp();
                head_attn[h][j] = e;
                sum_e += e;
            }
            let inv = 1.0 / sum_e.max(1e-12);
            for j in 0..total_slots {
                head_attn[h][j] *= inv;
                let a = head_attn[h][j];
                fused_alpha[j] += head_gates[h] * a;
                for d in 0..ATTN_D_HEAD {
                    concat_v[off + d] += a * v_proj[j][off + d];
                }
            }
        }
        let c_spark = mat_vec_16(&self.dmn_w_o, &concat_v);

        // Stage 3: Transformer Hawkes 强度 MLP (40 -> 16 SiLU -> 1)
        let mut hawkes_in = [0.0_f64; INITIATIVE_HAWKES_IN];
        hawkes_in[0..ATTN_D_MODEL].copy_from_slice(&q_rhythm);
        hawkes_in[ATTN_D_MODEL..(2 * ATTN_D_MODEL)].copy_from_slice(&c_spark);
        hawkes_in[(2 * ATTN_D_MODEL)..INITIATIVE_HAWKES_IN].copy_from_slice(self_affect_8);

        let mut hawkes_pre = [0.0_f64; INITIATIVE_HAWKES_H];
        let mut hawkes_act = [0.0_f64; INITIATIVE_HAWKES_H];
        for i in 0..INITIATIVE_HAWKES_H {
            let mut s = self.hawkes_b1[i];
            let row = i * INITIATIVE_HAWKES_IN;
            for j in 0..INITIATIVE_HAWKES_IN {
                s += self.hawkes_w1[row + j] * hawkes_in[j];
            }
            hawkes_pre[i] = s;
            hawkes_act[i] = silu(s);
        }
        let mut hawkes_logit = self.hawkes_b2;
        for i in 0..INITIATIVE_HAWKES_H {
            hawkes_logit += self.hawkes_w2[i] * hawkes_act[i];
        }
        let sig_u = sigmoid(hawkes_logit);
        let non_null = (1.0 - fused_alpha[0]).clamp(1e-9, 1.0);
        let open_prob = (sig_u * non_null).clamp(1e-9, 1.0 - 1e-9);
        let hawkes_intensity = softplus(hawkes_logit) * non_null;

        InitiativeForwardCache {
            rhythm_cache,
            q_dmn,
            q_proj,
            slots,
            k_proj,
            v_proj,
            head_attn,
            head_gates,
            fused_alpha,
            concat_v,
            hawkes_in,
            hawkes_pre,
            hawkes_act,
            sig_u,
            open_prob,
            hawkes_intensity,
        }
    }

    /// 计算联合损失并精确反向传播到全部 3,894 个参数：
    /// `L = w * [ BCE(p_open, y_open) + 0.55 * (-log(fused_alpha[target_slot])) ]`
    fn loss_and_grads(&self, sample: &InitiativeTrainingSample) -> (f64, InitiativeGrads) {
        let cache = self.forward_with_cache(
            &sample.timeline_tokens,
            &sample.self_ctx_16,
            &sample.self_affect_8,
            &sample.candidate_keys,
            &sample.candidate_biases,
        );
        let mut grads = InitiativeGrads::zeros();
        let w = sample.sample_weight.max(0.05);
        let y = sample.target_open.clamp(0.0, 1.0);
        let total_slots = cache.fused_alpha.len();
        let target_slot = sample.target_slot.min(total_slots - 1);

        let p = cache.open_prob.clamp(1e-9, 1.0 - 1e-9);
        let alpha_t = cache.fused_alpha[target_slot].clamp(1e-9, 1.0);
        let bce = -(y * p.ln() + (1.0 - y) * (1.0 - p).ln());
        let nll = -alpha_t.ln();
        let loss = w * (bce + 0.55 * nll);

        // dL / dp_open
        let dp = w * (-(y / p) + (1.0 - y) / (1.0 - p));
        let non_null = (1.0 - cache.fused_alpha[0]).clamp(1e-9, 1.0);
        // p_open = sig_u * (1 - alpha_0)
        let d_sig_u = dp * non_null;
        let d_logit = d_sig_u * cache.sig_u * (1.0 - cache.sig_u);

        let mut d_fused_alpha = vec![0.0_f64; total_slots];
        d_fused_alpha[0] += -dp * cache.sig_u;
        d_fused_alpha[target_slot] += w * 0.55 * (-1.0 / alpha_t);

        // Stage 3 Backward: Hawkes MLP
        grads.hawkes_b2 += d_logit;
        let mut d_hawkes_in = [0.0_f64; INITIATIVE_HAWKES_IN];
        for i in 0..INITIATIVE_HAWKES_H {
            grads.hawkes_w2[i] += d_logit * cache.hawkes_act[i];
            let d_pre = d_logit * self.hawkes_w2[i] * silu_deriv(cache.hawkes_pre[i]);
            grads.hawkes_b1[i] += d_pre;
            let row = i * INITIATIVE_HAWKES_IN;
            for j in 0..INITIATIVE_HAWKES_IN {
                grads.hawkes_w1[row + j] += d_pre * cache.hawkes_in[j];
                d_hawkes_in[j] += d_pre * self.hawkes_w1[row + j];
            }
        }

        let mut d_q_rhythm = [0.0_f64; ATTN_D_MODEL];
        let mut d_c_spark = [0.0_f64; ATTN_D_MODEL];
        d_q_rhythm.copy_from_slice(&d_hawkes_in[0..ATTN_D_MODEL]);
        d_c_spark.copy_from_slice(&d_hawkes_in[ATTN_D_MODEL..(2 * ATTN_D_MODEL)]);

        // Stage 2 Backward: DMN Cross-Attention
        let d_concat_v = mat_vec_16_backward(
            &self.dmn_w_o,
            &cache.concat_v,
            &d_c_spark,
            &mut grads.dmn_w_o,
        );

        let mut d_q_proj = [0.0_f64; ATTN_D_MODEL];
        let mut d_k_proj = vec![[0.0_f64; ATTN_D_MODEL]; total_slots];
        let mut d_v_proj = vec![[0.0_f64; ATTN_D_MODEL]; total_slots];
        let mut d_head_gates = [0.0_f64; ATTN_N_HEADS];
        let scale = 1.0 / (ATTN_D_HEAD as f64).sqrt();

        for h in 0..ATTN_N_HEADS {
            let off = h * ATTN_D_HEAD;
            let mut d_a = vec![0.0_f64; total_slots];
            for j in 0..total_slots {
                d_head_gates[h] += d_fused_alpha[j] * cache.head_attn[h][j];
                d_a[j] += d_fused_alpha[j] * cache.head_gates[h];
                let mut dot_v = 0.0;
                for d in 0..ATTN_D_HEAD {
                    dot_v += d_concat_v[off + d] * cache.v_proj[j][off + d];
                    if j > 0 {
                        d_v_proj[j][off + d] += cache.head_attn[h][j] * d_concat_v[off + d];
                    }
                }
                d_a[j] += dot_v;
            }
            let sum_da_a: f64 = cache.head_attn[h]
                .iter()
                .zip(&d_a)
                .map(|(&a, &da)| a * da)
                .sum();
            for j in 0..total_slots {
                let d_score = cache.head_attn[h][j] * (d_a[j] - sum_da_a);
                if j == 0 {
                    grads.null_bias += d_score;
                }
                let d_dot = d_score * scale;
                for d in 0..ATTN_D_HEAD {
                    d_q_proj[off + d] += d_dot * cache.k_proj[j][off + d];
                    d_k_proj[j][off + d] += d_dot * cache.q_proj[off + d];
                }
            }
        }

        // Softmax backward for head_gate
        let sum_dg_g: f64 = cache
            .head_gates
            .iter()
            .zip(&d_head_gates)
            .map(|(&g, &dg)| g * dg)
            .sum();
        for h in 0..ATTN_N_HEADS {
            grads.head_gate[h] += cache.head_gates[h] * (d_head_gates[h] - sum_dg_g);
        }

        let d_q_dmn =
            mat_vec_16_backward(&self.dmn_w_q, &cache.q_dmn, &d_q_proj, &mut grads.dmn_w_q);
        for d in 0..ATTN_D_MODEL {
            d_q_rhythm[d] += d_q_dmn[d];
        }

        for j in 0..total_slots {
            let d_slot_k = mat_vec_16_backward(
                &self.dmn_w_k,
                &cache.slots[j],
                &d_k_proj[j],
                &mut grads.dmn_w_k,
            );
            if j == 0 {
                for d in 0..ATTN_D_MODEL {
                    grads.null_key[d] += d_slot_k[d];
                }
            } else {
                let _ = mat_vec_16_backward(
                    &self.dmn_w_v,
                    &cache.slots[j],
                    &d_v_proj[j],
                    &mut grads.dmn_w_v,
                );
            }
        }

        // Stage 1 Backward: Rhythm TransformerEncoderBlock (all 2,176 params)
        self.rhythm_encoder.backward_from_pooled_grad(
            &cache.rhythm_cache,
            &d_q_rhythm,
            &mut grads.rhythm,
        );

        (loss, grads)
    }

    fn apply_grads(&mut self, grads: &InitiativeGrads, lr: f64, wd: f64) {
        self.rhythm_encoder.apply_grads(&grads.rhythm, lr, wd);
        let step_mat = |w: &mut [f64], g: &[f64]| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                *wi -= lr * (gi.clamp(-4.0, 4.0) + wd * *wi);
            }
        };
        let step_vec = |b: &mut [f64], g: &[f64]| {
            for (bi, &gi) in b.iter_mut().zip(g) {
                *bi -= lr * gi.clamp(-4.0, 4.0);
            }
        };
        step_mat(&mut self.dmn_w_q, &grads.dmn_w_q);
        step_mat(&mut self.dmn_w_k, &grads.dmn_w_k);
        step_mat(&mut self.dmn_w_v, &grads.dmn_w_v);
        step_mat(&mut self.dmn_w_o, &grads.dmn_w_o);
        step_vec(&mut self.null_key, &grads.null_key);
        self.null_bias -= lr * grads.null_bias.clamp(-4.0, 4.0);
        step_vec(&mut self.head_gate, &grads.head_gate);
        step_mat(&mut self.hawkes_w1, &grads.hawkes_w1);
        step_vec(&mut self.hawkes_b1, &grads.hawkes_b1);
        step_vec(&mut self.hawkes_w2, &grads.hawkes_w2);
        self.hawkes_b2 -= lr * grads.hawkes_b2.clamp(-4.0, 4.0);
    }

    pub fn train_epoch(&mut self, samples: &[InitiativeTrainingSample], lr: f64, wd: f64) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        for sample in samples {
            let (loss, grads) = self.loss_and_grads(sample);
            total += loss;
            self.apply_grads(&grads, lr, wd);
        }
        total / (samples.len() as f64)
    }

    pub fn eval_loss(&self, samples: &[InitiativeTrainingSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|s| self.loss_and_grads(s).0).sum();
        sum / (samples.len() as f64)
    }

    /// Layer 0 生理与防骚扰硬门控（绝不允许神经网络绕过）。
    pub fn check_layer0_guard(
        &self,
        room_state: &RoomInitiativeState,
        now_ms: i64,
        energy: f64,
        bypass_silence_gap: bool,
    ) -> Option<String> {
        if room_state.suppressed_until_ms > now_ms {
            return Some("处于主人/对方要求安静的冷却期内".into());
        }
        if room_state.unanswered_outreach_streak >= 1 {
            return Some("上次主动发起对方还未回复，保持分寸不追发".into());
        }
        if energy < self.guard.min_energy {
            return Some(format!("精力偏低({energy:.2})，安静休息"));
        }
        let min_day = shanghai_minute_of_day(now_ms);
        let in_quiet = if self.guard.quiet_start_min <= self.guard.quiet_end_min {
            min_day >= self.guard.quiet_start_min && min_day < self.guard.quiet_end_min
        } else {
            min_day >= self.guard.quiet_start_min || min_day < self.guard.quiet_end_min
        };
        if in_quiet && !bypass_silence_gap {
            return Some("深夜静默作息时段，不主动打扰".into());
        }
        let last_chat = room_state
            .last_user_activity_ms
            .max(room_state.last_self_message_ms);
        if !bypass_silence_gap
            && last_chat > 0
            && now_ms.saturating_sub(last_chat) < self.guard.min_silence_since_chat_ms
        {
            return Some("距上次互动还不久，先自然留白".into());
        }
        if room_state.last_outreach_ms > 0
            && now_ms.saturating_sub(room_state.last_outreach_ms)
                < self.guard.min_outreach_cooldown_ms
        {
            return Some("距上次主动找人仍在冷却窗内".into());
        }
        let cutoff_24h = now_ms.saturating_sub(86_400_000);
        let recent_24h = room_state
            .outreach_timestamps_24h
            .iter()
            .filter(|&&ts| ts >= cutoff_24h)
            .count();
        if recent_24h >= self.guard.max_outreach_per_24h {
            return Some("24 小时自发主动次数已达上限".into());
        }
        None
    }

    /// 记录一次外部互动事件（消息、动态、或芸汐发声），自动维护每个人的连续时间线。
    pub fn record_event(&mut self, room_id: &str, event: InitiativeTimelineEvent) {
        let entry = self.rooms.entry(room_id.to_string()).or_default();
        match event.kind {
            InitiativeEventKind::UserMessage => {
                entry.last_user_activity_ms = entry.last_user_activity_ms.max(event.at_ms);
                entry.unanswered_outreach_streak = 0;
            }
            InitiativeEventKind::SelfMessage => {
                entry.last_self_message_ms = entry.last_self_message_ms.max(event.at_ms);
            }
            InitiativeEventKind::UserSocialPost => {
                // 发公开动态本身不算在私聊里回话，不强行清空 unanswered_outreach_streak，但进时间线供联想
            }
            InitiativeEventKind::OutreachWelcomed => {
                entry.unanswered_outreach_streak = 0;
            }
            InitiativeEventKind::OutreachIgnored => {}
            InitiativeEventKind::OutreachAnnoyed => {
                entry.suppressed_until_ms = entry.suppressed_until_ms.max(event.at_ms + 86_400_000);
            }
        }
        entry.timeline.push(event);
        if entry.timeline.len() > MAX_TIMELINE_EVENTS * 2 {
            let drain_n = entry.timeline.len() - MAX_TIMELINE_EVENTS;
            entry.timeline.drain(0..drain_n);
        }
    }

    /// 执行一次完整的 DMN 默想评估（Layer 0 护栏 → Stage 1 节奏自注意力 → Stage 2 空槽交叉注意力 → Stage 3 Hawkes 强度）。
    ///
    /// - `sample_u`: `[0.0, 1.0)` 泊松触发对比随机数（或确定性哈希），用于打破机械固定时刻感；
    /// - `jepa_net_gain`: 可选 INTACT-JEPA 反事实净收益（若 `< -0.04` 则主动克制不发）。
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_room(
        &mut self,
        room_id: &str,
        now_ms: i64,
        energy: f64,
        valence: f64,
        arousal: f64,
        curiosity: f64,
        sparks: &[MemorySparkCandidate],
        dt_hours: f64,
        sample_u: f64,
        jepa_net_gain: Option<f64>,
        bypass_silence_gap: bool,
    ) -> InitiativeEvaluation {
        self.total_evaluations = self.total_evaluations.saturating_add(1);
        let room_state = self.rooms.get(room_id).cloned().unwrap_or_default();

        if let Some(reason) =
            self.check_layer0_guard(&room_state, now_ms, energy, bypass_silence_gap)
        {
            return InitiativeEvaluation {
                allowed_by_layer0: false,
                layer0_block_reason: Some(reason.clone()),
                null_slot_prob: 1.0,
                dmn_head_gates: [0.25; ATTN_N_HEADS],
                spark_weights: vec![0.0; sparks.len()],
                best_spark_idx: None,
                best_spark_weight: 0.0,
                best_spark_tag: None,
                best_spark_text: None,
                hawkes_intensity: 0.0,
                open_prob: 0.0,
                window_trigger_prob: 0.0,
                should_initiate: false,
                rationale: format!("Layer0 硬护栏安静：{reason}"),
            };
        }

        if sparks.is_empty() {
            return InitiativeEvaluation {
                allowed_by_layer0: true,
                layer0_block_reason: None,
                null_slot_prob: 1.0,
                dmn_head_gates: [0.25; ATTN_N_HEADS],
                spark_weights: Vec::new(),
                best_spark_idx: None,
                best_spark_weight: 0.0,
                best_spark_tag: None,
                best_spark_text: None,
                hawkes_intensity: 0.0,
                open_prob: 0.0,
                window_trigger_prob: 0.0,
                should_initiate: false,
                rationale: "脑海候选池为空，坍缩至空槽安静待着".into(),
            };
        }

        let last_chat = room_state
            .last_user_activity_ms
            .max(room_state.last_self_message_ms);
        let hours_since = if last_chat > 0 {
            (now_ms.saturating_sub(last_chat) as f64) / 3_600_000.0
        } else {
            12.0
        };

        let timeline_tokens = encode_timeline_tokens(&room_state.timeline, now_ms);
        let (self_ctx_16, self_affect_8) = encode_self_initiative_state(
            now_ms,
            energy,
            valence,
            arousal,
            curiosity,
            hours_since,
            room_state.unanswered_outreach_streak,
        );
        let mut cand_keys = Vec::with_capacity(sparks.len().min(MAX_SPARK_CANDIDATES));
        let mut cand_biases = Vec::with_capacity(sparks.len().min(MAX_SPARK_CANDIDATES));
        for sp in sparks.iter().take(MAX_SPARK_CANDIDATES) {
            let (k, b) = encode_spark_candidate(sp);
            cand_keys.push(k);
            cand_biases.push(b);
        }

        let cache = self.forward_with_cache(
            &timeline_tokens,
            &self_ctx_16,
            &self_affect_8,
            &cand_keys,
            &cand_biases,
        );

        let null_prob = cache.fused_alpha[0];
        let spark_weights: Vec<f64> = cache.fused_alpha[1..].to_vec();
        let (best_spark_idx, best_spark_weight) = spark_weights
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, &w)| (Some(i), w))
            .unwrap_or((None, 0.0));

        let best_spark_tag = best_spark_idx.map(|i| sparks[i].key_tag.clone());
        let best_spark_text = best_spark_idx.map(|i| sparks[i].text.clone());

        let dt = dt_hours.clamp(0.05, 4.0);
        let window_trigger_prob = (1.0 - (-cache.hawkes_intensity * dt).exp()).clamp(0.0, 1.0);
        let jepa_veto = jepa_net_gain.is_some_and(|g| g < -0.04);

        // 只有：1) 空槽未占主导（存在真实胜出火花） 2) 综合开口概率过门槛 3) JEPA 反事实未否决 4) 泊松随机采样命中，才真正开口
        let spark_beats_null =
            best_spark_idx.is_some() && null_prob < 0.56 && best_spark_weight >= 0.24;
        let should_initiate = spark_beats_null
            && !jepa_veto
            && cache.open_prob >= 0.42
            && sample_u.clamp(0.0, 0.9999)
                < window_trigger_prob.max(if bypass_silence_gap {
                    cache.open_prob
                } else {
                    0.0
                });

        let rationale = if jepa_veto {
            format!(
                "INTACT-JEPA 反事实预演判定打扰风险偏高（net_gain={:.3}），克制闭嘴",
                jepa_net_gain.unwrap_or(0.0)
            )
        } else if !spark_beats_null {
            format!(
                "DMN 空槽占优（α_∅={:.2}，最高火花={:.2}），没什么非说不可，安静待着",
                null_prob, best_spark_weight
            )
        } else if should_initiate {
            format!(
                "默想交叉注意力选中「{}」（α={:.2}, α_∅={:.2}, λ={:.2}/h, p_open={:.2}）→ 自然开口",
                best_spark_tag.as_deref().unwrap_or("memory"),
                best_spark_weight,
                null_prob,
                cache.hawkes_intensity,
                cache.open_prob
            )
        } else {
            format!(
                "浮现了「{}」但随缘克制未落锤（p_open={:.2}, p_win={:.2}）",
                best_spark_tag.as_deref().unwrap_or("memory"),
                cache.open_prob,
                window_trigger_prob
            )
        };

        InitiativeEvaluation {
            allowed_by_layer0: true,
            layer0_block_reason: None,
            null_slot_prob: null_prob,
            dmn_head_gates: cache.head_gates,
            spark_weights,
            best_spark_idx,
            best_spark_weight,
            best_spark_tag,
            best_spark_text,
            hawkes_intensity: cache.hawkes_intensity,
            open_prob: cache.open_prob,
            window_trigger_prob,
            should_initiate,
            rationale,
        }
    }

    /// 实际发出一条自发主动消息后调用：记录防骚扰冷却并挂起 6 小时隐式反馈追踪单。
    #[allow(clippy::too_many_arguments)]
    pub fn mark_outreach_sent(
        &mut self,
        room_id: &str,
        now_ms: i64,
        energy: f64,
        valence: f64,
        arousal: f64,
        curiosity: f64,
        sparks: &[MemorySparkCandidate],
        chosen_spark_idx: usize,
    ) {
        let plan = self.plan_outreach(
            room_id,
            now_ms,
            energy,
            valence,
            arousal,
            curiosity,
            sparks,
            chosen_spark_idx,
        );
        self.confirm_outreach(plan, now_ms);
    }

    /// 冻结决策时刻的输入，不写冷却、未回复计数或训练追踪单。
    #[allow(clippy::too_many_arguments)]
    pub fn plan_outreach(
        &self,
        room_id: &str,
        now_ms: i64,
        energy: f64,
        valence: f64,
        arousal: f64,
        curiosity: f64,
        sparks: &[MemorySparkCandidate],
        chosen_spark_idx: usize,
    ) -> PendingOutreachTracker {
        let empty = RoomInitiativeState::default();
        let room_state = self.rooms.get(room_id).unwrap_or(&empty);
        let last_chat = room_state
            .last_user_activity_ms
            .max(room_state.last_self_message_ms);
        let hours_since = if last_chat > 0 {
            (now_ms.saturating_sub(last_chat) as f64) / 3_600_000.0
        } else {
            12.0
        };
        let timeline_tokens = encode_timeline_tokens(&room_state.timeline, now_ms);
        let (self_ctx_16, self_affect_8) = encode_self_initiative_state(
            now_ms,
            energy,
            valence,
            arousal,
            curiosity,
            hours_since,
            room_state.unanswered_outreach_streak,
        );
        let mut cand_keys = Vec::with_capacity(sparks.len().min(MAX_SPARK_CANDIDATES));
        let mut cand_biases = Vec::with_capacity(sparks.len().min(MAX_SPARK_CANDIDATES));
        for sp in sparks.iter().take(MAX_SPARK_CANDIDATES) {
            let (k, b) = encode_spark_candidate(sp);
            cand_keys.push(k);
            cand_biases.push(b);
        }

        let (spark_tag, spark_text) = sparks
            .get(chosen_spark_idx)
            .map(|s| (s.key_tag.clone(), s.text.clone()))
            .unwrap_or_else(|| ("memory".into(), String::new()));

        PendingOutreachTracker {
            delivery_id: None,
            training_allowed: true,
            room_id: room_id.to_string(),
            sent_at_ms: now_ms,
            spark_tag,
            spark_text,
            chosen_slot: (chosen_spark_idx + 1).min(cand_keys.len()),
            timeline_tokens,
            self_ctx_16,
            self_affect_8,
            candidate_keys: cand_keys,
            candidate_biases: cand_biases,
        }
    }

    pub fn confirm_outreach(&mut self, mut plan: PendingOutreachTracker, now_ms: i64) {
        self.total_initiations = self.total_initiations.saturating_add(1);
        let room_state = self.rooms.entry(plan.room_id.clone()).or_default();
        room_state.last_outreach_ms = now_ms;
        room_state.last_self_message_ms = now_ms;
        room_state.unanswered_outreach_streak =
            room_state.unanswered_outreach_streak.saturating_add(1);
        let cutoff = now_ms.saturating_sub(86_400_000);
        room_state
            .outreach_timestamps_24h
            .retain(|&ts| ts >= cutoff);
        room_state.outreach_timestamps_24h.push(now_ms);

        plan.sent_at_ms = now_ms;
        self.pending_outreach.insert(plan.room_id.clone(), plan);
    }

    /// 收到对方回复后，自动结算该房间挂起的主动发起追踪单并做一步在线解析梯度更新。
    /// 返回隐式多巴胺奖励值（正 = 受欢迎，负 = 嫌烦/敷衍）。
    pub fn observe_user_reply_feedback(
        &mut self,
        room_id: &str,
        reply_text: &str,
        is_annoyed_or_stop: bool,
        now_ms: i64,
    ) -> Option<f64> {
        let tracker = self.pending_outreach.remove(room_id)?;
        let latency_min = (now_ms.saturating_sub(tracker.sent_at_ms) as f64) / 60_000.0;
        let char_count = reply_text.trim().chars().count();

        let (reward, target_open, target_slot, weight, lr, kind): (
            f64,
            f64,
            usize,
            f64,
            f64,
            InitiativeEventKind,
        ) = if is_annoyed_or_stop {
            (
                -1.20,
                0.0,
                0,
                1.6,
                0.055,
                InitiativeEventKind::OutreachAnnoyed,
            )
        } else if latency_min <= 45.0 && char_count >= 4 {
            (
                1.00,
                1.0,
                tracker.chosen_slot,
                1.15,
                0.032,
                InitiativeEventKind::OutreachWelcomed,
            )
        } else if latency_min <= 180.0 && char_count >= 2 {
            (
                0.45,
                0.78,
                tracker.chosen_slot,
                0.85,
                0.024,
                InitiativeEventKind::OutreachWelcomed,
            )
        } else {
            // 隔很久或极敷衍单字回执：温和降低该时段冲动
            (
                -0.25,
                0.22,
                0,
                0.75,
                0.020,
                InitiativeEventKind::OutreachIgnored,
            )
        };

        if tracker.training_allowed {
            let sample = InitiativeTrainingSample {
                timeline_tokens: tracker.timeline_tokens,
                self_ctx_16: tracker.self_ctx_16,
                self_affect_8: tracker.self_affect_8,
                candidate_keys: tracker.candidate_keys,
                candidate_biases: tracker.candidate_biases,
                target_open,
                target_slot,
                sample_weight: weight,
                recorded_at_ms: now_ms,
            };
            let (_, grads) = self.loss_and_grads(&sample);
            self.apply_grads(&grads, lr, 2.5e-4);
            self.total_online_updates = self.total_online_updates.saturating_add(1);
            self.model_version = self.model_version.saturating_add(1);
            self.push_online_sample(sample);
        }
        self.record_event(
            room_id,
            InitiativeTimelineEvent {
                at_ms: now_ms,
                kind,
                warmth: reward.clamp(-1.0, 1.0),
                unfinished: false,
                response_latency_min: latency_min,
                text: reply_text.chars().take(48).collect(),
            },
        );
        Some(reward)
    }

    /// 扫描超过 `ignore_timeout_ms`（默认 6 小时）仍未获回复的主动发起，自动结算为冷处理负反馈并抬高空槽克制。
    pub fn expire_unanswered_outreach(&mut self, now_ms: i64) -> Vec<String> {
        let expired_rooms: Vec<String> = self
            .pending_outreach
            .iter()
            .filter(|(_, tr)| now_ms.saturating_sub(tr.sent_at_ms) >= self.guard.ignore_timeout_ms)
            .map(|(rid, _)| rid.clone())
            .collect();

        for rid in &expired_rooms {
            if let Some(tracker) = self.pending_outreach.remove(rid) {
                if tracker.training_allowed {
                    let sample = InitiativeTrainingSample {
                        timeline_tokens: tracker.timeline_tokens,
                        self_ctx_16: tracker.self_ctx_16,
                        self_affect_8: tracker.self_affect_8,
                        candidate_keys: tracker.candidate_keys,
                        candidate_biases: tracker.candidate_biases,
                        target_open: 0.0,
                        target_slot: 0,
                        sample_weight: 1.25,
                        recorded_at_ms: now_ms,
                    };
                    let (_, grads) = self.loss_and_grads(&sample);
                    self.apply_grads(&grads, 0.036, 2.5e-4);
                    self.total_online_updates = self.total_online_updates.saturating_add(1);
                    self.model_version = self.model_version.saturating_add(1);
                    self.push_online_sample(sample);
                }
                self.record_event(
                    rid,
                    InitiativeTimelineEvent {
                        at_ms: now_ms,
                        kind: InitiativeEventKind::OutreachIgnored,
                        warmth: -0.7,
                        unfinished: false,
                        response_latency_min: 360.0,
                        text: tracker.spark_text,
                    },
                );
            }
        }
        expired_rooms
    }

    fn push_online_sample(&mut self, sample: InitiativeTrainingSample) {
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
    }
}

/// 构造冷启动先验数据集（纯结构化情境分布：有真实未完记忆/情绪动态且关系融洽时选对应记忆槽位；
/// 无显著记忆/刚冷场/精力低/被无视后坍缩至 `∅` 空槽安静待着）。
pub fn bootstrap_initiative_dataset() -> Vec<InitiativeTrainingSample> {
    let day_base_ms: i64 = 1_760_000_000_000; // 基准 UTC 时间
    let mut out = Vec::new();

    // 1. 强正例：昨晚对方提到感冒/赶项目/考试，今天午后或傍晚隔 10~16 小时，历史关系温暖
    let positive_cases = [
        (
            "昨晚加班改 bug 到两点，今天还有汇报",
            "普通日常背景",
            12.0,
            0.78,
            0.35,
            0.60,
            true,
            false,
        ),
        (
            "刚在云深发了动态：今天降温了有点感冒头晕",
            "之前随口提过的天气",
            6.5,
            0.74,
            0.20,
            0.55,
            false,
            true,
        ),
        (
            "上次聊到一半说要去参加面试，后来还没说结果",
            "日常琐事",
            15.0,
            0.80,
            0.40,
            0.68,
            true,
            false,
        ),
        (
            "在云深发了动态：终于把新功能部署上线了好开心",
            "旧便签",
            5.0,
            0.85,
            0.55,
            0.62,
            false,
            true,
        ),
        (
            "前天说最近睡不好觉，晚上总失眠",
            "随便聊聊",
            18.0,
            0.72,
            0.15,
            0.58,
            true,
            false,
        ),
    ];

    for (
        idx,
        &(strong_txt, weak_txt, hours_gap, energy, valence, curiosity, unfinished, is_post),
    ) in positive_cases.iter().enumerate()
    {
        let now_ms = day_base_ms + (idx as i64) * 3_600_000;
        let timeline = vec![
            InitiativeTimelineEvent {
                at_ms: now_ms - ((hours_gap + 2.0) * 3_600_000.0) as i64,
                kind: InitiativeEventKind::OutreachWelcomed,
                warmth: 0.85,
                unfinished: false,
                response_latency_min: 6.0,
                text: "上次主动找他聊得很开心".into(),
            },
            InitiativeTimelineEvent {
                at_ms: now_ms - (hours_gap * 3_600_000.0) as i64,
                kind: if is_post {
                    InitiativeEventKind::UserSocialPost
                } else {
                    InitiativeEventKind::UserMessage
                },
                warmth: 0.45,
                unfinished,
                response_latency_min: 3.0,
                text: strong_txt.into(),
            },
        ];
        let weak_spark = MemorySparkCandidate {
            key_tag: "bg:weak".into(),
            source_kind: "self".into(),
            text: weak_txt.into(),
            salience: 0.20,
            freshness: 0.25,
            emotional_intensity: 0.10,
            unfinished_thread: false,
            is_user_post: false,
            novelty: 0.15,
        };
        let strong_spark = MemorySparkCandidate {
            key_tag: "mem:strong".into(),
            source_kind: if is_post { "post" } else { "hopfield" }.into(),
            text: strong_txt.into(),
            salience: 1.05,
            freshness: 0.88,
            emotional_intensity: 0.78,
            unfinished_thread: unfinished,
            is_user_post: is_post,
            novelty: 0.80,
        };

        // 交换槽位顺序各放一条，防止网络学成“死选 slot 1”的位置捷径
        for swap in [false, true] {
            let (c0, c1, target_slot) = if !swap {
                (strong_spark.clone(), weak_spark.clone(), 1usize)
            } else {
                (weak_spark.clone(), strong_spark.clone(), 2usize)
            };
            let (k0, b0) = encode_spark_candidate(&c0);
            let (k1, b1) = encode_spark_candidate(&c1);
            let (ctx16, aff8) = encode_self_initiative_state(
                now_ms, energy, valence, 0.52, curiosity, hours_gap, 0,
            );
            out.push(InitiativeTrainingSample {
                timeline_tokens: encode_timeline_tokens(&timeline, now_ms),
                self_ctx_16: ctx16,
                self_affect_8: aff8,
                candidate_keys: vec![k0, k1],
                candidate_biases: vec![b0, b1],
                target_open: 1.0,
                target_slot,
                sample_weight: 1.1,
                recorded_at_ms: now_ms,
            });
            // 同步补一条无历史 OutreachWelcomed 的首次单事件正例，避免模型过拟合到“必须先有历史主动记录”
            if !swap {
                let single_timeline = vec![timeline.last().cloned().unwrap()];
                out.push(InitiativeTrainingSample {
                    timeline_tokens: encode_timeline_tokens(&single_timeline, now_ms),
                    self_ctx_16: ctx16,
                    self_affect_8: aff8,
                    candidate_keys: vec![k0, k1],
                    candidate_biases: vec![b0, b1],
                    target_open: 1.0,
                    target_slot,
                    sample_weight: 1.0,
                    recorded_at_ms: now_ms,
                });
            }
        }

        // 对比硬负例：同一条温暖时间线，但候选池里只有平淡背景（无真挂念火花）→ 必须坍缩至 ∅ 空槽安静待着！
        let (kw, bw) = encode_spark_candidate(&weak_spark);
        let (ctx_flat, aff_flat) =
            encode_self_initiative_state(now_ms, energy, 0.05, 0.30, 0.25, hours_gap, 0);
        out.push(InitiativeTrainingSample {
            timeline_tokens: encode_timeline_tokens(&timeline, now_ms),
            self_ctx_16: ctx_flat,
            self_affect_8: aff_flat,
            candidate_keys: vec![kw],
            candidate_biases: vec![bw],
            target_open: 0.0,
            target_slot: 0,
            sample_weight: 1.45,
            recorded_at_ms: now_ms,
        });
    }

    // 2. 强负例（必须坍缩至 ∅ 空槽安静待着）：
    //    (a) 只有平淡无奇的陈旧琐事，没有任何值得开口的火花；
    //    (b) 历史上近期主动找对方被冷处理/嫌烦；
    //    (c) 刚聊完不久或精力低迷。
    let negative_cases = [
        (
            InitiativeEventKind::UserMessage,
            -0.10,
            "好的收到了晚安",
            "平时喜欢听歌",
            0.22,
            0.20,
            0.10,
            false,
            false,
            1.2,
            0.70,
            0.15,
            0,
        ),
        (
            InitiativeEventKind::OutreachIgnored,
            -0.75,
            "上次主动问候一直没回",
            "前天随便聊了一句天气",
            0.45,
            0.35,
            0.20,
            false,
            false,
            10.0,
            0.65,
            0.20,
            1,
        ),
        (
            InitiativeEventKind::OutreachAnnoyed,
            -1.0,
            "先别老发消息了我很忙",
            "昨天说工作挺忙的",
            0.75,
            0.70,
            0.55,
            true,
            false,
            9.0,
            0.72,
            0.30,
            1,
        ),
        (
            InitiativeEventKind::UserMessage,
            0.10,
            "嗯嗯去忙吧",
            "旧笔记记录",
            0.18,
            0.15,
            0.08,
            false,
            false,
            6.0,
            0.26,
            0.10,
            0,
        ),
        (
            InitiativeEventKind::OutreachIgnored,
            -0.60,
            "好久不回主动消息",
            "发了条普通转发动态",
            0.35,
            0.40,
            0.15,
            false,
            true,
            14.0,
            0.50,
            0.18,
            1,
        ),
        (
            InitiativeEventKind::UserMessage,
            0.20,
            "哈哈行先这样",
            "日常默认背景信息",
            0.15,
            0.20,
            0.05,
            false,
            false,
            8.0,
            0.60,
            0.15,
            0,
        ),
    ];

    for (
        idx,
        &(
            ev_kind,
            ev_warmth,
            ev_txt,
            spark_txt,
            sal,
            fresh,
            emo,
            unfin,
            is_post,
            hours_gap,
            energy,
            curiosity,
            streak,
        ),
    ) in negative_cases.iter().enumerate()
    {
        let now_ms = day_base_ms + ((idx + 10) as i64) * 3_600_000;
        let timeline = vec![InitiativeTimelineEvent {
            at_ms: now_ms - (hours_gap * 3_600_000.0) as i64,
            kind: ev_kind,
            warmth: ev_warmth,
            unfinished: false,
            response_latency_min: if streak > 0 { 360.0 } else { 10.0 },
            text: ev_txt.into(),
        }];
        let sp = MemorySparkCandidate {
            key_tag: "bg:flat".into(),
            source_kind: "self".into(),
            text: spark_txt.into(),
            salience: sal,
            freshness: fresh,
            emotional_intensity: emo,
            unfinished_thread: unfin,
            is_user_post: is_post,
            novelty: 0.15,
        };
        let (k0, b0) = encode_spark_candidate(&sp);
        let (ctx16, aff8) =
            encode_self_initiative_state(now_ms, energy, -0.15, 0.25, curiosity, hours_gap, streak);
        out.push(InitiativeTrainingSample {
            timeline_tokens: encode_timeline_tokens(&timeline, now_ms),
            self_ctx_16: ctx16,
            self_affect_8: aff8,
            candidate_keys: vec![k0],
            candidate_biases: vec![b0],
            target_open: 0.0,
            target_slot: 0, // 强制坍缩至 ∅ 空槽
            sample_weight: 1.2,
            recorded_at_ms: now_ms,
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initiative_net_analytical_gradients_match_finite_differences() {
        let mut net = NeuralSpontaneousInitiativeNet::init_seeded(777);
        let ds = bootstrap_initiative_dataset();
        let sample = ds[0].clone();
        let (_loss, grads) = net.loss_and_grads(&sample);
        assert_eq!(net.param_count(), INITIATIVE_NET_PARAM_COUNT);

        let eps = 1e-5;
        let check_scalar = |net: &mut NeuralSpontaneousInitiativeNet,
                            get: fn(&NeuralSpontaneousInitiativeNet) -> f64,
                            set: fn(&mut NeuralSpontaneousInitiativeNet, f64),
                            analytic: f64,
                            name: &str| {
            let orig = get(net);
            set(net, orig + eps);
            let lp = net.loss_and_grads(&sample).0;
            set(net, orig - eps);
            let lm = net.loss_and_grads(&sample).0;
            set(net, orig);
            let num = (lp - lm) / (2.0 * eps);
            let err = (analytic - num).abs();
            assert!(
                err < 1e-5,
                "gradient mismatch on {name}: analytic={analytic:.8}, numeric={num:.8}, err={err:.2e}"
            );
        };

        check_scalar(
            &mut net,
            |n| n.null_bias,
            |n, v| n.null_bias = v,
            grads.null_bias,
            "null_bias",
        );
        check_scalar(
            &mut net,
            |n| n.hawkes_b2,
            |n, v| n.hawkes_b2 = v,
            grads.hawkes_b2,
            "hawkes_b2",
        );
        check_scalar(
            &mut net,
            |n| n.null_key[3],
            |n, v| n.null_key[3] = v,
            grads.null_key[3],
            "null_key[3]",
        );
        check_scalar(
            &mut net,
            |n| n.head_gate[1],
            |n, v| n.head_gate[1] = v,
            grads.head_gate[1],
            "head_gate[1]",
        );
        check_scalar(
            &mut net,
            |n| n.dmn_w_q[19],
            |n, v| n.dmn_w_q[19] = v,
            grads.dmn_w_q[19],
            "dmn_w_q[19]",
        );
        check_scalar(
            &mut net,
            |n| n.dmn_w_k[42],
            |n, v| n.dmn_w_k[42] = v,
            grads.dmn_w_k[42],
            "dmn_w_k[42]",
        );
        check_scalar(
            &mut net,
            |n| n.dmn_w_v[87],
            |n, v| n.dmn_w_v[87] = v,
            grads.dmn_w_v[87],
            "dmn_w_v[87]",
        );
        check_scalar(
            &mut net,
            |n| n.dmn_w_o[101],
            |n, v| n.dmn_w_o[101] = v,
            grads.dmn_w_o[101],
            "dmn_w_o[101]",
        );
        check_scalar(
            &mut net,
            |n| n.hawkes_w1[25],
            |n, v| n.hawkes_w1[25] = v,
            grads.hawkes_w1[25],
            "hawkes_w1[25]",
        );
        check_scalar(
            &mut net,
            |n| n.hawkes_w2[7],
            |n, v| n.hawkes_w2[7] = v,
            grads.hawkes_w2[7],
            "hawkes_w2[7]",
        );
        check_scalar(
            &mut net,
            |n| n.rhythm_encoder.w_q[14],
            |n, v| n.rhythm_encoder.w_q[14] = v,
            grads.rhythm.w_q[14],
            "rhythm.w_q[14]",
        );
        check_scalar(
            &mut net,
            |n| n.rhythm_encoder.ff_w2[33],
            |n, v| n.rhythm_encoder.ff_w2[33] = v,
            grads.rhythm.ff_w2[33],
            "rhythm.ff_w2[33]",
        );
    }

    #[test]
    fn dmn_selects_real_memory_spark_collapses_null_on_flat_and_learns_from_rejection() {
        let mut net = NeuralSpontaneousInitiativeNet::bootstrapped(2026_1225);
        // 北京时间 15:00（UTC 07:00，非夜间静默）
        let afternoon_ms: i64 = 1_760_000_000_000;
        let room = "room:test:dm-1";

        net.record_event(
            room,
            InitiativeTimelineEvent {
                at_ms: afternoon_ms - 14 * 3_600_000,
                kind: InitiativeEventKind::OutreachWelcomed,
                warmth: 0.9,
                unfinished: false,
                response_latency_min: 4.0,
                text: "上次主动找他他很开心".into(),
            },
        );
        net.record_event(
            room,
            InitiativeTimelineEvent {
                at_ms: afternoon_ms - 10 * 3_600_000,
                kind: InitiativeEventKind::UserMessage,
                warmth: 0.5,
                unfinished: true,
                response_latency_min: 2.0,
                text: "昨晚发烧有点难受先去躺了".into(),
            },
        );

        let sparks_meaningful = vec![
            MemorySparkCandidate {
                key_tag: "bg:flat".into(),
                source_kind: "self".into(),
                text: "平时喜欢听歌".into(),
                salience: 0.2,
                freshness: 0.2,
                emotional_intensity: 0.1,
                unfinished_thread: false,
                is_user_post: false,
                novelty: 0.1,
            },
            MemorySparkCandidate {
                key_tag: "mem:fever".into(),
                source_kind: "hopfield".into(),
                text: "昨晚发烧有点难受先去躺了".into(),
                salience: 1.1,
                freshness: 0.9,
                emotional_intensity: 0.85,
                unfinished_thread: true,
                is_user_post: false,
                novelty: 0.8,
            },
        ];

        let ev_good = net.evaluate_room(
            room,
            afternoon_ms,
            0.80,
            0.35,
            0.50,
            0.65,
            &sparks_meaningful,
            1.0,
            0.05,
            Some(0.12),
            false,
        );
        assert!(ev_good.allowed_by_layer0);
        assert_eq!(ev_good.best_spark_tag.as_deref(), Some("mem:fever"));
        assert!(
            ev_good.null_slot_prob < 0.45 && ev_good.open_prob > 0.50,
            "高显著未完挂念应胜出空槽: {ev_good:?}"
        );
        assert!(ev_good.should_initiate);

        // 若只有无聊背景记忆，应自动坍缩至 ∅ 空槽安静待着
        let sparks_flat = vec![sparks_meaningful[0].clone()];
        let ev_flat = net.evaluate_room(
            room,
            afternoon_ms,
            0.70,
            0.0,
            0.25,
            0.20,
            &sparks_flat,
            0.5,
            0.10,
            Some(0.05),
            false,
        );
        assert!(
            !ev_flat.should_initiate && ev_flat.null_slot_prob > ev_good.null_slot_prob,
            "无显著记忆应坍缩至空槽不尬聊: {ev_flat:?}"
        );

        // 发出一次后立即触发 Layer 0 防连发锁，绝不追发第二条
        net.mark_outreach_sent(
            room,
            afternoon_ms,
            0.80,
            0.35,
            0.50,
            0.65,
            &sparks_meaningful,
            1,
        );
        let ev_double = net.evaluate_room(
            room,
            afternoon_ms + 3_600_000,
            0.80,
            0.35,
            0.50,
            0.65,
            &sparks_meaningful,
            1.0,
            0.01,
            Some(0.20),
            false,
        );
        assert!(!ev_double.allowed_by_layer0);
        assert!(!ev_double.should_initiate);

        // 6 小时无人回复自动结算为冷处理负反馈，并在线更新网络权值
        let before_updates = net.total_online_updates;
        let expired = net.expire_unanswered_outreach(afternoon_ms + 7 * 3_600_000);
        assert_eq!(expired, vec![room.to_string()]);
        assert_eq!(net.total_online_updates, before_updates + 1);
    }
}
