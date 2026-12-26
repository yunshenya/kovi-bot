// SPDX-License-Identifier: GPL-3.0-only
//! #24 互补学习系统关系图式与熟人演化网（`NeuralRelationalSchemaNet`，2,316 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Complementary Learning Systems（McClelland, McNaughton & O'Reilly, 1995）**：
//!   海马体（#5 Modern Hopfield）负责快速记住单次情景事件，而新皮层在睡眠巩固期将同一房间积累的碎片情景记忆
//!   压缩归纳为稳定的连续关系潜变量 $\mathbf{r}_u \in [-1, 1]^{16}$ 与熟人特征图式；
//! - **Attention Is All You Need（Vaswani et al., 2017）§3.2 多头交叉注意力池化**：
//!   4 个可学习关系探针 Query（亲密度、调侃自在度、信任深度、照料敏感度）在 4 头交叉注意力下
//!   扫描该房间严格隔离的 Hopfield 记忆痕集合（含显式 `null_token` 兜底刚认识的陌生人），
//!   自动浮现随相处天数平滑演化的熟人感（第 1 天礼貌客气 → 第 30 天熟络接梗 → 第 180 天默契如老友）；
//! - **严格房间隔离**：
//!   只读取 `room:{room_id}:*` 记忆痕，绝不混入其他用户私聊记忆或 `self:*` 公共背景。

#![allow(clippy::needless_range_loop)]

use super::hopfield_memory::{HOPFIELD_LATENT, MemoryTrace};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const REL_D_MODEL: usize = 16;
pub const REL_N_HEADS: usize = 4;
pub const REL_D_HEAD: usize = REL_D_MODEL / REL_N_HEADS; // 4
pub const REL_N_PROBES: usize = 4;
pub const REL_MEM_IN_DIM: usize = HOPFIELD_LATENT + 4; // 20 = [stored_key_16, stability_norm, strength, recalls_norm, recency_norm]
pub const REL_STATS_DIM: usize = 8;
pub const REL_MLP_IN_DIM: usize = REL_D_MODEL + REL_STATS_DIM; // 24
pub const REL_MLP_HIDDEN: usize = 24;
pub const REL_OUT_DIM: usize = REL_D_MODEL + 4; // 20 = [latent_16, familiarity, playfulness, trust, care]

pub const RELATIONAL_SCHEMA_PARAM_COUNT: usize = (REL_D_MODEL * REL_MEM_IN_DIM + REL_D_MODEL) // w_mem, b_mem = 336
    + (REL_N_PROBES * REL_D_MODEL) // q_probes = 64
    + REL_D_MODEL // null_token = 16
    + 3 * (REL_D_MODEL * REL_D_MODEL) // w_k, w_v, w_o = 768
    + 2 * REL_D_MODEL // ln_gamma, ln_beta = 32
    + (REL_MLP_HIDDEN * REL_MLP_IN_DIM + REL_MLP_HIDDEN) // w1, b1 = 600
    + (REL_OUT_DIM * REL_MLP_HIDDEN + REL_OUT_DIM); // w2, b2 = 500 -> total 2,316

const LN_EPS: f64 = 1e-5;
const MAX_TRACES_PER_ROOM_ATTN: usize = 32;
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

fn layer_norm_forward(
    x: &[f64; REL_D_MODEL],
    gamma: &[f64],
    beta: &[f64],
) -> ([f64; REL_D_MODEL], [f64; REL_D_MODEL], f64) {
    let mean = x.iter().sum::<f64>() / (REL_D_MODEL as f64);
    let var = x
        .iter()
        .map(|&v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / (REL_D_MODEL as f64);
    let inv_std = 1.0 / (var + LN_EPS).sqrt();
    let mut x_hat = [0.0_f64; REL_D_MODEL];
    let mut y = [0.0_f64; REL_D_MODEL];
    for i in 0..REL_D_MODEL {
        x_hat[i] = (x[i] - mean) * inv_std;
        y[i] = gamma[i] * x_hat[i] + beta[i];
    }
    (y, x_hat, inv_std)
}

fn layer_norm_backward(
    dy: &[f64; REL_D_MODEL],
    x_hat: &[f64; REL_D_MODEL],
    inv_std: f64,
    gamma: &[f64],
    dgamma: &mut [f64],
    dbeta: &mut [f64],
) -> [f64; REL_D_MODEL] {
    let n = REL_D_MODEL as f64;
    let mut dx_hat = [0.0_f64; REL_D_MODEL];
    let mut sum_dx_hat = 0.0;
    let mut sum_dx_hat_xhat = 0.0;
    for i in 0..REL_D_MODEL {
        dgamma[i] += dy[i] * x_hat[i];
        dbeta[i] += dy[i];
        dx_hat[i] = dy[i] * gamma[i];
        sum_dx_hat += dx_hat[i];
        sum_dx_hat_xhat += dx_hat[i] * x_hat[i];
    }
    let mut dx = [0.0_f64; REL_D_MODEL];
    for i in 0..REL_D_MODEL {
        dx[i] = (inv_std / n) * (n * dx_hat[i] - sum_dx_hat - x_hat[i] * sum_dx_hat_xhat);
    }
    dx
}

/// 单房间的互动演化统计（仅客观计数与 EMA，零规则打分）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoomInteractionStats {
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    pub interaction_count: u64,
    pub media_shared_count: u64,
    pub warmth_ema: f64,
    pub friction_ema: f64,
}

impl Default for RoomInteractionStats {
    fn default() -> Self {
        Self {
            first_seen_ms: 0,
            last_seen_ms: 0,
            interaction_count: 0,
            media_shared_count: 0,
            warmth_ema: 0.5,
            friction_ema: 0.05,
        }
    }
}

/// 单个房间的睡眠巩固关系图式（新皮层压缩表征）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RelationalSchemaProfile {
    pub room_id: String,
    pub updated_at_ms: i64,
    pub memory_count: usize,
    pub latent_16: [f64; REL_D_MODEL],
    /// 熟悉度 `0..1`（0.2 刚认识 → 0.55 聊得来 → 0.85 老友默契）
    pub familiarity_score: f64,
    /// 轻松调侃/开玩笑自在度 `0..1`
    pub playfulness_comfort: f64,
    /// 情感信任深度 `0..1`
    pub trust_depth: f64,
    /// 照料敏感度 `0..1`
    pub care_sensitivity: f64,
    /// 睡眠期交叉注意力选出的该对象最高稳定度核心特征（严格隔离单房，绝不跨房泄露）
    pub top_stable_traits: Vec<String>,
    /// 睡眠期交叉注意力选出的共享经历锚点（自然回忆梗源）
    pub shared_anchor_memories: Vec<String>,
}

impl RelationalSchemaProfile {
    pub fn familiarity_stage_zh(&self) -> &'static str {
        if self.familiarity_score >= 0.76 {
            "很熟的老朋友"
        } else if self.familiarity_score >= 0.52 {
            "聊得来的熟人"
        } else if self.familiarity_score >= 0.34 {
            "刚混个脸熟"
        } else {
            "刚认识不久"
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RelationalSchemaSample {
    pub mem_tokens: Vec<[f64; REL_MEM_IN_DIM]>,
    pub stats_8: [f64; REL_STATS_DIM],
    pub target_familiarity: f64,
    pub target_playfulness: f64,
    pub target_trust: f64,
    pub target_care: f64,
}

/// #24 互补学习系统关系图式与熟人演化网（2,316 参数纯 Rust）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralRelationalSchemaNet {
    pub model_version: u64,
    pub w_mem: Vec<f64>,      // 16 x 20
    pub b_mem: Vec<f64>,      // 16
    pub q_probes: Vec<f64>,   // 4 x 16
    pub null_token: Vec<f64>, // 16
    pub w_k: Vec<f64>,        // 16 x 16
    pub w_v: Vec<f64>,        // 16 x 16
    pub w_o: Vec<f64>,        // 16 x 16
    pub ln_gamma: Vec<f64>,   // 16
    pub ln_beta: Vec<f64>,    // 16
    pub w1: Vec<f64>,         // 24 x 24
    pub b1: Vec<f64>,         // 24
    pub w2: Vec<f64>,         // 20 x 24
    pub b2: Vec<f64>,         // 20
    #[serde(default)]
    pub room_stats: BTreeMap<String, RoomInteractionStats>,
    #[serde(default)]
    pub room_schemas: BTreeMap<String, RelationalSchemaProfile>,
    #[serde(default)]
    pub online_samples: Vec<RelationalSchemaSample>,
    #[serde(default)]
    pub total_consolidations: u64,
}

impl Default for NeuralRelationalSchemaNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1224)
    }
}

struct RelForwardCache {
    mem_inputs: Vec<[f64; REL_MEM_IN_DIM]>,
    /// Slot 0 = null_token, slots 1..=N = encoded memories
    tokens: Vec<[f64; REL_D_MODEL]>,
    k_vecs: Vec<[f64; REL_D_MODEL]>,
    v_vecs: Vec<[f64; REL_D_MODEL]>,
    /// alphas[probe][head][slot]
    alphas: Vec<Vec<Vec<f64>>>,
    /// per-probe attention concat ctx
    probe_ctx: [[f64; REL_D_MODEL]; REL_N_PROBES],
    ln_xhat: [f64; REL_D_MODEL],
    ln_inv_std: f64,
    mlp_in: [f64; REL_MLP_IN_DIM],
    pre1: [f64; REL_MLP_HIDDEN],
    h1: [f64; REL_MLP_HIDDEN],
    latent_16: [f64; REL_D_MODEL],
    scores_4: [f64; 4],
    /// 平均到每条真实记忆上的注意力重要度（长度 N）
    memory_importance: Vec<f64>,
}

struct RelGrads {
    w_mem: Vec<f64>,
    b_mem: Vec<f64>,
    q_probes: Vec<f64>,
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

impl RelGrads {
    fn zeros() -> Self {
        Self {
            w_mem: vec![0.0; REL_D_MODEL * REL_MEM_IN_DIM],
            b_mem: vec![0.0; REL_D_MODEL],
            q_probes: vec![0.0; REL_N_PROBES * REL_D_MODEL],
            null_token: vec![0.0; REL_D_MODEL],
            w_k: vec![0.0; REL_D_MODEL * REL_D_MODEL],
            w_v: vec![0.0; REL_D_MODEL * REL_D_MODEL],
            w_o: vec![0.0; REL_D_MODEL * REL_D_MODEL],
            ln_gamma: vec![0.0; REL_D_MODEL],
            ln_beta: vec![0.0; REL_D_MODEL],
            w1: vec![0.0; REL_MLP_HIDDEN * REL_MLP_IN_DIM],
            b1: vec![0.0; REL_MLP_HIDDEN],
            w2: vec![0.0; REL_OUT_DIM * REL_MLP_HIDDEN],
            b2: vec![0.0; REL_OUT_DIM],
        }
    }

    fn add_assign(&mut self, o: &Self) {
        for (a, b) in self.w_mem.iter_mut().zip(&o.w_mem) {
            *a += *b;
        }
        for (a, b) in self.b_mem.iter_mut().zip(&o.b_mem) {
            *a += *b;
        }
        for (a, b) in self.q_probes.iter_mut().zip(&o.q_probes) {
            *a += *b;
        }
        for (a, b) in self.null_token.iter_mut().zip(&o.null_token) {
            *a += *b;
        }
        for (a, b) in self.w_k.iter_mut().zip(&o.w_k) {
            *a += *b;
        }
        for (a, b) in self.w_v.iter_mut().zip(&o.w_v) {
            *a += *b;
        }
        for (a, b) in self.w_o.iter_mut().zip(&o.w_o) {
            *a += *b;
        }
        for (a, b) in self.ln_gamma.iter_mut().zip(&o.ln_gamma) {
            *a += *b;
        }
        for (a, b) in self.ln_beta.iter_mut().zip(&o.ln_beta) {
            *a += *b;
        }
        for (a, b) in self.w1.iter_mut().zip(&o.w1) {
            *a += *b;
        }
        for (a, b) in self.b1.iter_mut().zip(&o.b1) {
            *a += *b;
        }
        for (a, b) in self.w2.iter_mut().zip(&o.w2) {
            *a += *b;
        }
        for (a, b) in self.b2.iter_mut().zip(&o.b2) {
            *a += *b;
        }
    }
}

pub fn encode_trace_for_schema(trace: &MemoryTrace, now_ms: i64) -> [f64; REL_MEM_IN_DIM] {
    let mut v = [0.0_f64; REL_MEM_IN_DIM];
    for i in 0..HOPFIELD_LATENT {
        v[i] = trace.stored_key_16[i] as f64;
    }
    let stability_norm = (trace.stability_hours.max(1.0).ln() / 7.5).clamp(0.0, 1.0);
    let strength = trace.strength.clamp(0.0, 1.0);
    let recalls_norm = ((trace.recall_count as f64).ln_1p() / 3.2).clamp(0.0, 1.0);
    let age_days = ((now_ms.saturating_sub(trace.created_at_ms)).max(0) as f64) / 86_400_000.0;
    let recency_norm = (-age_days / 21.0).exp().clamp(0.0, 1.0);
    v[16] = stability_norm;
    v[17] = strength;
    v[18] = recalls_norm;
    v[19] = recency_norm;
    v
}

pub fn encode_room_stats_8(
    stats: &RoomInteractionStats,
    traces: &[&MemoryTrace],
    now_ms: i64,
) -> [f64; REL_STATS_DIM] {
    let interactions_norm = ((stats.interaction_count as f64).ln_1p() / 4.2).clamp(0.0, 1.0);
    let mem_count_norm = ((traces.len() as f64).ln_1p() / 2.6).clamp(0.0, 1.0);
    let days_known = if stats.first_seen_ms > 0 {
        ((now_ms.saturating_sub(stats.first_seen_ms)).max(0) as f64) / 86_400_000.0
    } else {
        0.0
    };
    let days_norm = (days_known.ln_1p() / 4.2).clamp(0.0, 1.0);
    let avg_stability = if traces.is_empty() {
        0.0
    } else {
        traces
            .iter()
            .map(|t| (t.stability_hours.max(1.0).ln() / 7.5).clamp(0.0, 1.0))
            .sum::<f64>()
            / (traces.len() as f64)
    };
    let recall_density = if traces.is_empty() {
        0.0
    } else {
        traces
            .iter()
            .map(|t| ((t.recall_count as f64).ln_1p() / 3.0).clamp(0.0, 1.0))
            .sum::<f64>()
            / (traces.len() as f64)
    };
    let media_ratio = if stats.interaction_count == 0 {
        0.0
    } else {
        (stats.media_shared_count as f64 / (stats.interaction_count as f64).max(1.0))
            .clamp(0.0, 1.0)
    };
    [
        interactions_norm,
        mem_count_norm,
        days_norm,
        stats.warmth_ema.clamp(0.0, 1.0),
        avg_stability,
        recall_density,
        media_ratio,
        stats.friction_ema.clamp(0.0, 1.0),
    ]
}

impl NeuralRelationalSchemaNet {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(29);
        let mut init_mat = |rows: usize, cols: usize, scale: f64| -> Vec<f64> {
            (0..(rows * cols))
                .map(|_| next_rand_signed(&mut rng) * scale)
                .collect()
        };
        let d_scale = (2.0 / (REL_D_MODEL as f64)).sqrt() * 0.32;
        Self {
            model_version: 1,
            w_mem: init_mat(REL_D_MODEL, REL_MEM_IN_DIM, 0.25),
            b_mem: vec![0.0; REL_D_MODEL],
            q_probes: init_mat(REL_N_PROBES, REL_D_MODEL, 0.35),
            null_token: init_mat(1, REL_D_MODEL, 0.20),
            w_k: init_mat(REL_D_MODEL, REL_D_MODEL, d_scale),
            w_v: init_mat(REL_D_MODEL, REL_D_MODEL, d_scale),
            w_o: init_mat(REL_D_MODEL, REL_D_MODEL, d_scale),
            ln_gamma: vec![1.0; REL_D_MODEL],
            ln_beta: vec![0.0; REL_D_MODEL],
            w1: init_mat(REL_MLP_HIDDEN, REL_MLP_IN_DIM, 0.24),
            b1: vec![0.0; REL_MLP_HIDDEN],
            w2: init_mat(REL_OUT_DIM, REL_MLP_HIDDEN, 0.22),
            b2: vec![0.0; REL_OUT_DIM],
            room_stats: BTreeMap::new(),
            room_schemas: BTreeMap::new(),
            online_samples: Vec::new(),
            total_consolidations: 0,
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_relational_schema_dataset();
        for ep in 0..420 {
            let lr = if ep < 200 { 0.14 } else { 0.06 };
            net.train_epoch(&data, lr, 1.5e-4);
        }
        net.model_version = 1;
        net
    }

    pub fn param_count(&self) -> usize {
        self.w_mem.len()
            + self.b_mem.len()
            + self.q_probes.len()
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

    /// 每次私聊互动记录客观节奏统计（供关系图式演化）。
    pub fn record_room_interaction(
        &mut self,
        room_id: &str,
        warmth: f64,
        friction: f64,
        is_media: bool,
        now_ms: i64,
    ) {
        let entry = self.room_stats.entry(room_id.to_string()).or_default();
        if entry.first_seen_ms == 0 {
            entry.first_seen_ms = now_ms;
        }
        entry.last_seen_ms = now_ms;
        entry.interaction_count = entry.interaction_count.saturating_add(1);
        if is_media {
            entry.media_shared_count = entry.media_shared_count.saturating_add(1);
        }
        let w = warmth.clamp(0.0, 1.0);
        let f = friction.clamp(0.0, 1.0);
        entry.warmth_ema = 0.85 * entry.warmth_ema + 0.15 * w;
        entry.friction_ema = 0.82 * entry.friction_ema + 0.18 * f;
    }

    /// 清理指定房间的关系图式与统计（与 `DELETE /api/jarvis/rooms/{room_id}/memory` 同步）。
    pub fn purge_room(&mut self, room_id: &str) -> bool {
        let a = self.room_stats.remove(room_id).is_some();
        let b = self.room_schemas.remove(room_id).is_some();
        a || b
    }

    pub fn profile_for_room(&self, room_id: &str) -> Option<&RelationalSchemaProfile> {
        self.room_schemas.get(room_id)
    }

    fn forward_cached(
        &self,
        mem_inputs: &[[f64; REL_MEM_IN_DIM]],
        stats_8: &[f64; REL_STATS_DIM],
    ) -> RelForwardCache {
        let n_mem = mem_inputs.len();
        let n_slots = 1 + n_mem;

        let mut tokens = Vec::with_capacity(n_slots);
        let mut null_tok = [0.0_f64; REL_D_MODEL];
        null_tok.copy_from_slice(&self.null_token);
        tokens.push(null_tok);

        for m in mem_inputs {
            let mut t = [0.0_f64; REL_D_MODEL];
            for r in 0..REL_D_MODEL {
                let mut s = self.b_mem[r];
                for c in 0..REL_MEM_IN_DIM {
                    s += self.w_mem[r * REL_MEM_IN_DIM + c] * m[c];
                }
                t[r] = s.tanh();
            }
            tokens.push(t);
        }

        let mut k_vecs = vec![[0.0_f64; REL_D_MODEL]; n_slots];
        let mut v_vecs = vec![[0.0_f64; REL_D_MODEL]; n_slots];
        for s in 0..n_slots {
            for r in 0..REL_D_MODEL {
                let mut sk = 0.0;
                let mut sv = 0.0;
                for c in 0..REL_D_MODEL {
                    sk += self.w_k[r * REL_D_MODEL + c] * tokens[s][c];
                    sv += self.w_v[r * REL_D_MODEL + c] * tokens[s][c];
                }
                k_vecs[s][r] = sk;
                v_vecs[s][r] = sv;
            }
        }

        let scale = 1.0 / (REL_D_HEAD as f64).sqrt();
        let mut alphas = vec![vec![vec![0.0_f64; n_slots]; REL_N_HEADS]; REL_N_PROBES];
        let mut probe_ctx = [[0.0_f64; REL_D_MODEL]; REL_N_PROBES];
        let mut memory_importance = vec![0.0_f64; n_mem];
        let mut pooled_raw = [0.0_f64; REL_D_MODEL];

        for p in 0..REL_N_PROBES {
            let q_off = p * REL_D_MODEL;
            for h in 0..REL_N_HEADS {
                let off = h * REL_D_HEAD;
                let mut scores = vec![0.0_f64; n_slots];
                let mut max_s = f64::NEG_INFINITY;
                for s in 0..n_slots {
                    let mut dot = 0.0;
                    for d in 0..REL_D_HEAD {
                        dot += self.q_probes[q_off + off + d] * k_vecs[s][off + d];
                    }
                    scores[s] = dot * scale;
                    if scores[s] > max_s {
                        max_s = scores[s];
                    }
                }
                let mut denom = 0.0;
                for s in 0..n_slots {
                    alphas[p][h][s] = (scores[s] - max_s).exp();
                    denom += alphas[p][h][s];
                }
                for s in 0..n_slots {
                    alphas[p][h][s] /= denom.max(1e-12);
                    if s > 0 {
                        memory_importance[s - 1] +=
                            alphas[p][h][s] / ((REL_N_PROBES * REL_N_HEADS) as f64);
                    }
                    for d in 0..REL_D_HEAD {
                        probe_ctx[p][off + d] += alphas[p][h][s] * v_vecs[s][off + d];
                    }
                }
            }
            for r in 0..REL_D_MODEL {
                let mut out_r = 0.0;
                for c in 0..REL_D_MODEL {
                    out_r += self.w_o[r * REL_D_MODEL + c] * probe_ctx[p][c];
                }
                pooled_raw[r] += (self.q_probes[q_off + r] + out_r) / (REL_N_PROBES as f64);
            }
        }

        let (pooled_ln, ln_xhat, ln_inv_std) =
            layer_norm_forward(&pooled_raw, &self.ln_gamma, &self.ln_beta);

        let mut mlp_in = [0.0_f64; REL_MLP_IN_DIM];
        mlp_in[..REL_D_MODEL].copy_from_slice(&pooled_ln);
        mlp_in[REL_D_MODEL..].copy_from_slice(stats_8);

        let mut pre1 = [0.0_f64; REL_MLP_HIDDEN];
        let mut h1 = [0.0_f64; REL_MLP_HIDDEN];
        for r in 0..REL_MLP_HIDDEN {
            let mut s = self.b1[r];
            for c in 0..REL_MLP_IN_DIM {
                s += self.w1[r * REL_MLP_IN_DIM + c] * mlp_in[c];
            }
            pre1[r] = s;
            h1[r] = silu(s);
        }

        let mut out_raw = [0.0_f64; REL_OUT_DIM];
        for k in 0..REL_OUT_DIM {
            let mut s = self.b2[k];
            for r in 0..REL_MLP_HIDDEN {
                s += self.w2[k * REL_MLP_HIDDEN + r] * h1[r];
            }
            out_raw[k] = s;
        }

        let mut latent_16 = [0.0_f64; REL_D_MODEL];
        for i in 0..REL_D_MODEL {
            latent_16[i] = out_raw[i].tanh();
        }
        let scores_4 = [
            sigmoid(out_raw[REL_D_MODEL]),
            sigmoid(out_raw[REL_D_MODEL + 1]),
            sigmoid(out_raw[REL_D_MODEL + 2]),
            sigmoid(out_raw[REL_D_MODEL + 3]),
        ];

        RelForwardCache {
            mem_inputs: mem_inputs.to_vec(),
            tokens,
            k_vecs,
            v_vecs,
            alphas,
            probe_ctx,
            ln_xhat,
            ln_inv_std,
            mlp_in,
            pre1,
            h1,
            latent_16,
            scores_4,
            memory_importance,
        }
    }

    /// 严格隔离地为单个房间做 CLS 睡眠期图式归纳（只读取 `room:{room_id}:*` 记忆痕）。
    pub fn consolidate_room_from_traces(
        &mut self,
        room_id: &str,
        all_traces: &[MemoryTrace],
        now_ms: i64,
    ) -> RelationalSchemaProfile {
        let prefix = format!("room:{room_id}:");
        let mut room_traces: Vec<&MemoryTrace> = all_traces
            .iter()
            .filter(|t| t.key_tag.starts_with(&prefix))
            .collect();
        room_traces.sort_by(|a, b| {
            let sa = a.stability_hours * (1.0 + a.recall_count as f64 * 0.4) * a.strength;
            let sb = b.stability_hours * (1.0 + b.recall_count as f64 * 0.4) * b.strength;
            sb.total_cmp(&sa)
        });
        room_traces.truncate(MAX_TRACES_PER_ROOM_ATTN);

        let stats = self.room_stats.get(room_id).cloned().unwrap_or_default();
        let mem_inputs: Vec<[f64; REL_MEM_IN_DIM]> = room_traces
            .iter()
            .map(|t| encode_trace_for_schema(t, now_ms))
            .collect();
        let stats_8 = encode_room_stats_8(&stats, &room_traces, now_ms);
        let cache = self.forward_cached(&mem_inputs, &stats_8);

        // 根据交叉注意力重要度 × FSRS 稳定性挑出该房间最稳定的长期特征与共同回忆锚点
        let mut ranked_traits: Vec<(f64, &MemoryTrace)> = room_traces
            .iter()
            .enumerate()
            .map(|(idx, &t)| {
                let attn = cache.memory_importance.get(idx).copied().unwrap_or(0.0);
                let stable_score = attn * 1.4
                    + (t.stability_hours.max(1.0).ln() / 7.5).clamp(0.0, 1.0) * 0.8
                    + t.strength * 0.4;
                (stable_score, t)
            })
            .collect();
        ranked_traits.sort_by(|a, b| b.0.total_cmp(&a.0));

        let mut top_stable_traits = Vec::new();
        for (_, t) in &ranked_traits {
            if t.key_tag.contains(":ep-") {
                continue;
            }
            let cleaned = t.text.trim();
            if cleaned.is_empty() || top_stable_traits.iter().any(|x: &String| x == cleaned) {
                continue;
            }
            top_stable_traits.push(cleaned.to_string());
            if top_stable_traits.len() >= 3 {
                break;
            }
        }

        let mut ranked_anchors: Vec<(f64, &MemoryTrace)> = room_traces
            .iter()
            .enumerate()
            .map(|(idx, &t)| {
                let attn = cache.memory_importance.get(idx).copied().unwrap_or(0.0);
                let recall_boost = ((t.recall_count as f64).ln_1p() / 3.0).clamp(0.0, 1.0);
                let visual_boost = if t.key_tag.contains(":vision-") {
                    0.35
                } else {
                    0.0
                };
                (attn + recall_boost * 0.9 + visual_boost, t)
            })
            .collect();
        ranked_anchors.sort_by(|a, b| b.0.total_cmp(&a.0));

        let mut shared_anchor_memories = Vec::new();
        for (_, t) in &ranked_anchors {
            let cleaned = t.text.trim();
            if cleaned.is_empty()
                || top_stable_traits.iter().any(|x| x == cleaned)
                || shared_anchor_memories.iter().any(|x: &String| x == cleaned)
            {
                continue;
            }
            shared_anchor_memories.push(cleaned.to_string());
            if shared_anchor_memories.len() >= 2 {
                break;
            }
        }

        let profile = RelationalSchemaProfile {
            room_id: room_id.to_string(),
            updated_at_ms: now_ms,
            memory_count: room_traces.len(),
            latent_16: cache.latent_16,
            familiarity_score: cache.scores_4[0],
            playfulness_comfort: cache.scores_4[1],
            trust_depth: cache.scores_4[2],
            care_sensitivity: cache.scores_4[3],
            top_stable_traits,
            shared_anchor_memories,
        };
        self.room_schemas
            .insert(room_id.to_string(), profile.clone());
        self.total_consolidations = self.total_consolidations.saturating_add(1);
        profile
    }

    /// 睡眠期对所有活跃私聊房间逐一做严格隔离的关系图式巩固。
    pub fn consolidate_all_rooms(&mut self, all_traces: &[MemoryTrace], now_ms: i64) -> usize {
        let mut rooms: Vec<String> = self.room_stats.keys().cloned().collect();
        for t in all_traces {
            if let Some(rest) = t.key_tag.strip_prefix("room:")
                && let Some((room_id, _)) = rest.rsplit_once(':')
                && !rooms.iter().any(|r| r == room_id)
            {
                rooms.push(room_id.to_string());
            }
        }
        let mut count = 0usize;
        for room_id in rooms {
            self.consolidate_room_from_traces(&room_id, all_traces, now_ms);
            count += 1;
        }
        count
    }

    pub fn record_online_sample(&mut self, sample: RelationalSchemaSample) {
        self.online_samples.push(sample);
        if self.online_samples.len() > MAX_ONLINE_SAMPLES {
            let excess = self.online_samples.len() - MAX_ONLINE_SAMPLES;
            self.online_samples.drain(0..excess);
        }
    }

    fn loss_and_grads(&self, sample: &RelationalSchemaSample) -> (f64, RelGrads) {
        let c = self.forward_cached(&sample.mem_tokens, &sample.stats_8);
        let mut g = RelGrads::zeros();

        let targets = [
            sample.target_familiarity.clamp(0.0, 1.0),
            sample.target_playfulness.clamp(0.0, 1.0),
            sample.target_trust.clamp(0.0, 1.0),
            sample.target_care.clamp(0.0, 1.0),
        ];

        let mut loss = 0.0;
        let mut dout = [0.0_f64; REL_OUT_DIM];
        // 对 latent_16 加轻微 L2 能量正则，让未监督潜空间平滑紧致且梯度完全解析
        for i in 0..REL_D_MODEL {
            let z = c.latent_16[i];
            loss += 0.002 * z * z;
            dout[i] = 0.004 * z * (1.0 - z * z);
        }
        for k in 0..4 {
            let p = c.scores_4[k];
            let d = p - targets[k];
            loss += 0.5 * d * d;
            dout[REL_D_MODEL + k] = d * p * (1.0 - p);
        }

        let mut dh1 = [0.0_f64; REL_MLP_HIDDEN];
        for k in 0..REL_OUT_DIM {
            g.b2[k] = dout[k];
            for r in 0..REL_MLP_HIDDEN {
                g.w2[k * REL_MLP_HIDDEN + r] = dout[k] * c.h1[r];
                dh1[r] += dout[k] * self.w2[k * REL_MLP_HIDDEN + r];
            }
        }

        let mut dmlp_in = [0.0_f64; REL_MLP_IN_DIM];
        for r in 0..REL_MLP_HIDDEN {
            let dpre = dh1[r] * silu_deriv(c.pre1[r]);
            g.b1[r] = dpre;
            for col in 0..REL_MLP_IN_DIM {
                g.w1[r * REL_MLP_IN_DIM + col] = dpre * c.mlp_in[col];
                dmlp_in[col] += dpre * self.w1[r * REL_MLP_IN_DIM + col];
            }
        }

        let mut dpooled_ln = [0.0_f64; REL_D_MODEL];
        dpooled_ln.copy_from_slice(&dmlp_in[..REL_D_MODEL]);
        let dpooled_raw = layer_norm_backward(
            &dpooled_ln,
            &c.ln_xhat,
            c.ln_inv_std,
            &self.ln_gamma,
            &mut g.ln_gamma,
            &mut g.ln_beta,
        );

        let n_slots = c.tokens.len();
        let inv_p = 1.0 / (REL_N_PROBES as f64);
        let scale = 1.0 / (REL_D_HEAD as f64).sqrt();
        let mut dk_vecs = vec![[0.0_f64; REL_D_MODEL]; n_slots];
        let mut dv_vecs = vec![[0.0_f64; REL_D_MODEL]; n_slots];

        for p in 0..REL_N_PROBES {
            let q_off = p * REL_D_MODEL;
            let mut dctx = [0.0_f64; REL_D_MODEL];
            for r in 0..REL_D_MODEL {
                let d_out_r = dpooled_raw[r] * inv_p;
                g.q_probes[q_off + r] += d_out_r;
                for col in 0..REL_D_MODEL {
                    g.w_o[r * REL_D_MODEL + col] += d_out_r * c.probe_ctx[p][col];
                    dctx[col] += d_out_r * self.w_o[r * REL_D_MODEL + col];
                }
            }
            for h in 0..REL_N_HEADS {
                let off = h * REL_D_HEAD;
                let mut dalpha = vec![0.0_f64; n_slots];
                for s in 0..n_slots {
                    let mut dot = 0.0;
                    for d in 0..REL_D_HEAD {
                        dot += dctx[off + d] * c.v_vecs[s][off + d];
                        dv_vecs[s][off + d] += c.alphas[p][h][s] * dctx[off + d];
                    }
                    dalpha[s] = dot;
                }
                let mut sum_ad = 0.0;
                for s in 0..n_slots {
                    sum_ad += c.alphas[p][h][s] * dalpha[s];
                }
                for s in 0..n_slots {
                    let dscore = c.alphas[p][h][s] * (dalpha[s] - sum_ad) * scale;
                    for d in 0..REL_D_HEAD {
                        g.q_probes[q_off + off + d] += dscore * c.k_vecs[s][off + d];
                        dk_vecs[s][off + d] += dscore * self.q_probes[q_off + off + d];
                    }
                }
            }
        }

        let mut dtokens = vec![[0.0_f64; REL_D_MODEL]; n_slots];
        for s in 0..n_slots {
            for r in 0..REL_D_MODEL {
                for col in 0..REL_D_MODEL {
                    g.w_k[r * REL_D_MODEL + col] += dk_vecs[s][r] * c.tokens[s][col];
                    dtokens[s][col] += dk_vecs[s][r] * self.w_k[r * REL_D_MODEL + col];
                    g.w_v[r * REL_D_MODEL + col] += dv_vecs[s][r] * c.tokens[s][col];
                    dtokens[s][col] += dv_vecs[s][r] * self.w_v[r * REL_D_MODEL + col];
                }
            }
        }

        for r in 0..REL_D_MODEL {
            g.null_token[r] += dtokens[0][r];
        }
        for (idx, m_in) in c.mem_inputs.iter().enumerate() {
            let slot = idx + 1;
            for r in 0..REL_D_MODEL {
                let dt = dtokens[slot][r] * (1.0 - c.tokens[slot][r] * c.tokens[slot][r]);
                g.b_mem[r] += dt;
                for col in 0..REL_MEM_IN_DIM {
                    g.w_mem[r * REL_MEM_IN_DIM + col] += dt * m_in[col];
                }
            }
        }

        (loss, g)
    }

    pub fn eval_loss(&self, samples: &[RelationalSchemaSample]) -> f64 {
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
        samples: &[RelationalSchemaSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc = RelGrads::zeros();
        for s in samples {
            let (l, g) = self.loss_and_grads(s);
            total_loss += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                let grad = (gi * inv_n).clamp(-4.0, 4.0);
                *wi = *wi * (1.0 - lr * wd) - lr * grad;
            }
        };
        apply(&mut self.w_mem, &acc.w_mem, weight_decay);
        apply(&mut self.b_mem, &acc.b_mem, 0.0);
        apply(&mut self.q_probes, &acc.q_probes, weight_decay);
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

pub fn bootstrap_relational_schema_dataset() -> Vec<RelationalSchemaSample> {
    let mk_mem = |seed: f64, stab: f64, strength: f64, recalls: f64, recency: f64| {
        let mut v = [0.0_f64; REL_MEM_IN_DIM];
        for i in 0..16 {
            v[i] = ((seed + (i as f64) * 0.7).sin()) * 0.45;
        }
        v[16] = stab;
        v[17] = strength;
        v[18] = recalls;
        v[19] = recency;
        v
    };

    vec![
        // 1. 刚认识的陌生人（0 条记忆、1 次互动）
        RelationalSchemaSample {
            mem_tokens: vec![],
            stats_8: [0.10, 0.0, 0.0, 0.50, 0.0, 0.0, 0.0, 0.05],
            target_familiarity: 0.14,
            target_playfulness: 0.18,
            target_trust: 0.16,
            target_care: 0.35,
        },
        // 2. 聊过几次的初识朋友（2 条记忆、第 2 天）
        RelationalSchemaSample {
            mem_tokens: vec![
                mk_mem(1.0, 0.35, 0.65, 0.20, 0.90),
                mk_mem(2.0, 0.30, 0.60, 0.15, 0.85),
            ],
            stats_8: [0.35, 0.28, 0.25, 0.62, 0.32, 0.18, 0.10, 0.05],
            target_familiarity: 0.38,
            target_playfulness: 0.40,
            target_trust: 0.42,
            target_care: 0.52,
        },
        // 3. 聊了一两周的熟人（6 条记忆、温和互动）
        RelationalSchemaSample {
            mem_tokens: vec![
                mk_mem(3.0, 0.62, 0.80, 0.50, 0.88),
                mk_mem(4.0, 0.58, 0.76, 0.45, 0.82),
                mk_mem(5.0, 0.55, 0.72, 0.40, 0.75),
                mk_mem(6.0, 0.60, 0.82, 0.52, 0.92),
            ],
            stats_8: [0.64, 0.56, 0.58, 0.76, 0.60, 0.48, 0.28, 0.06],
            target_familiarity: 0.66,
            target_playfulness: 0.68,
            target_trust: 0.68,
            target_care: 0.74,
        },
        // 4. 相处数月的老友/铁哥们（丰富高稳定记忆、频繁回访、分享照片语音）
        RelationalSchemaSample {
            mem_tokens: vec![
                mk_mem(7.0, 0.92, 0.94, 0.85, 0.95),
                mk_mem(8.0, 0.88, 0.90, 0.80, 0.90),
                mk_mem(9.0, 0.85, 0.88, 0.76, 0.86),
                mk_mem(10.0, 0.90, 0.92, 0.82, 0.92),
                mk_mem(11.0, 0.86, 0.88, 0.78, 0.88),
            ],
            stats_8: [0.92, 0.84, 0.90, 0.88, 0.88, 0.80, 0.45, 0.04],
            target_familiarity: 0.92,
            target_playfulness: 0.88,
            target_trust: 0.92,
            target_care: 0.90,
        },
        // 5. 聊过不少次但摩擦偏高/经常冷遇的关系 → 熟悉但保持克制、不开过火玩笑
        RelationalSchemaSample {
            mem_tokens: vec![
                mk_mem(12.0, 0.50, 0.68, 0.35, 0.78),
                mk_mem(13.0, 0.48, 0.65, 0.30, 0.72),
            ],
            stats_8: [0.58, 0.40, 0.45, 0.22, 0.48, 0.32, 0.05, 0.78],
            target_familiarity: 0.46,
            target_playfulness: 0.16,
            target_trust: 0.24,
            target_care: 0.38,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::super::hopfield_memory::HopfieldMemoryNet;
    use super::*;

    #[test]
    fn relational_schema_analytical_gradients_match_finite_differences() {
        let net = NeuralRelationalSchemaNet::init_seeded(123);
        assert_eq!(net.param_count(), RELATIONAL_SCHEMA_PARAM_COUNT);
        let sample = bootstrap_relational_schema_dataset().remove(2);
        let (_, g) = net.loss_and_grads(&sample);
        let eps = 1e-5;

        for idx in [0usize, 13, g.q_probes.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.q_probes[idx] += eps;
            m.q_probes[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (g.q_probes[idx] - num).abs() < 1e-5,
                "q_probes[{idx}] analytic={} num={num}",
                g.q_probes[idx]
            );
        }
        for idx in [0usize, 7, g.null_token.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.null_token[idx] += eps;
            m.null_token[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (g.null_token[idx] - num).abs() < 1e-5,
                "null_token[{idx}] analytic={} num={num}",
                g.null_token[idx]
            );
        }
        for idx in [0usize, 29, g.w_mem.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w_mem[idx] += eps;
            m.w_mem[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (g.w_mem[idx] - num).abs() < 1e-5,
                "w_mem[{idx}] analytic={} num={num}",
                g.w_mem[idx]
            );
        }
        for idx in [0usize, 17, g.w2.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (g.w2[idx] - num).abs() < 1e-5,
                "w2[{idx}] analytic={} num={num}",
                g.w2[idx]
            );
        }
    }

    #[test]
    fn relational_schema_evolves_from_stranger_to_close_friend_with_strict_room_isolation() {
        let mut net = NeuralRelationalSchemaNet::bootstrapped(2026_1224);
        let mut hopfield = HopfieldMemoryNet::new(42);
        let ctx = [0.2_f32; 16];
        let now_ms: i64 = 1_797_680_000_000;
        let forty_days_ago = now_ms - 40 * 86_400_000;

        // 房间 A：刚认识的陌生人
        net.record_room_interaction("room:app:dm-new", 0.5, 0.0, false, now_ms);
        let prof_new =
            net.consolidate_room_from_traces("room:app:dm-new", &hopfield.traces, now_ms);

        // 房间 B：相处 40 天的老友，拥有多条高稳定度记忆与共享瞬间
        for i in 0..35 {
            net.record_room_interaction(
                "room:app:dm-old",
                0.88,
                0.02,
                i % 3 == 0,
                forty_days_ago + i * 86_400_000,
            );
        }
        hopfield.store_memory(
            "room:room:app:dm-old:cat",
            "对方养了一只叫糯米团的三花猫",
            &ctx,
            0.9,
            forty_days_ago,
        );
        hopfield.store_memory(
            "room:room:app:dm-old:allergy",
            "对方对芒果严重过敏",
            &ctx,
            0.92,
            forty_days_ago + 86_400_000,
        );
        hopfield.store_memory(
            "room:room:app:dm-old:vision-1",
            "对方分享了一张海边日落的照片",
            &ctx,
            0.85,
            now_ms - 3 * 86_400_000,
        );
        hopfield.store_memory(
            "room:room:app:dm-old:tea",
            "对方喜欢喝乌龙茶不太喝美式",
            &ctx,
            0.86,
            now_ms - 10 * 86_400_000,
        );
        hopfield.store_memory(
            "room:room:app:dm-old:city",
            "对方常在成都高新区附近加班",
            &ctx,
            0.88,
            now_ms - 18 * 86_400_000,
        );
        for t in &mut hopfield.traces {
            t.stability_hours = 480.0;
            t.recall_count = 6;
        }
        let prof_old =
            net.consolidate_room_from_traces("room:app:dm-old", &hopfield.traces, now_ms);
        let prof_new_after =
            net.consolidate_room_from_traces("room:app:dm-new", &hopfield.traces, now_ms);

        assert!(
            prof_new.familiarity_score < 0.35,
            "stranger should stay low familiarity: {prof_new:?}"
        );
        assert!(
            prof_old.familiarity_score > 0.72 && prof_old.playfulness_comfort > 0.65,
            "close friend should evolve high familiarity & playfulness: {prof_old:?}"
        );
        assert!(
            !prof_old.top_stable_traits.is_empty(),
            "old friend should distill stable traits"
        );
        assert!(
            prof_new_after.top_stable_traits.is_empty(),
            "strict room isolation: stranger must NEVER inherit dm-old traits!"
        );
    }
}
