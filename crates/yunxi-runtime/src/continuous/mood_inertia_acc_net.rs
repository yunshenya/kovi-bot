// SPDX-License-Identifier: GPL-3.0-only
//! #28 前扣带回情绪惯性动力学与词级交叉注意力冲突自省网（`NeuralMoodInertiaAccNet`，1,646 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Emotional Inertia（Kuppens, Allen & Sheeber, 2010）**：
//!   情绪冲击具有神经可控的连续时间半衰期（委屈/冷场余震跨轮保持，绝不上一秒被凶、下一秒立刻笑嘻嘻）；
//! - **ACC Conflict Monitoring + Attention Is All You Need §3.2.3 Token 级多头交叉注意力**：
//!   在发出回复后的瞬间，前扣带回不再依赖粗糙的单标量余弦，而是将
//!   `Q = 芸汐回复词序列`、`K,V = 用户原话词序列` 送入 4 头缩放点积交叉注意力（1,024 参数 + 68 维读出投影），
//!   逐词对齐校验“我回的词有没有真正接住对方原话里的核心词与隐含情绪”，端到端反传解析梯度检验 `< 1e-5`。

#![allow(clippy::needless_range_loop)]

use super::attention_core::{ATTN_D_HEAD, ATTN_D_MODEL, ATTN_N_HEADS};
use super::semantic_embed::encode_semantic_tokens_16;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MOOD_ACC_SCHEMA_VERSION: u32 = 2;

pub const INERTIA_IN_DIM: usize = 12;
pub const INERTIA_HIDDEN: usize = 20;
pub const INERTIA_OUT_DIM: usize = 4;

pub const ACC_BASE_DIM: usize = 10;
pub const ACC_CROSS_OUT_DIM: usize = 4; // [cross_align, attn_focus, topic_shift, token_energy]
pub const ACC_IN_DIM: usize = ACC_BASE_DIM + ACC_CROSS_OUT_DIM; // 14
pub const ACC_HIDDEN: usize = 16;
pub const ACC_OUT_DIM: usize = 2; // [conflict_prob, repair_impulse_prob]

pub const MOOD_INERTIA_ACC_PARAM_COUNT: usize = (INERTIA_HIDDEN * INERTIA_IN_DIM + INERTIA_HIDDEN) // 260
    + (INERTIA_OUT_DIM * INERTIA_HIDDEN + INERTIA_OUT_DIM) // 84
    + 4 * (ATTN_D_MODEL * ATTN_D_MODEL) // cross w_q, w_k, w_v, w_o = 1,024
    + (ACC_CROSS_OUT_DIM * ATTN_D_MODEL + ACC_CROSS_OUT_DIM) // cross_proj = 68
    + (ACC_HIDDEN * ACC_IN_DIM + ACC_HIDDEN) // 240
    + (ACC_OUT_DIM * ACC_HIDDEN + ACC_OUT_DIM); // 34 -> total 1,710

const MAX_TRACKED_ROOMS: usize = 128;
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

fn default_cross_mat() -> Vec<f64> {
    vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL]
}

fn default_cross_proj_w() -> Vec<f64> {
    vec![0.0; ACC_CROSS_OUT_DIM * ATTN_D_MODEL]
}

fn default_cross_proj_b() -> Vec<f64> {
    vec![0.0; ACC_CROSS_OUT_DIM]
}

/// 单个房间隔离的连续情绪惯性状态。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoomMoodInertia {
    pub valence_inertia: f64,
    pub hurt_residue: f64,
    pub awkward_residue: f64,
    pub last_update_ms: i64,
}

impl Default for RoomMoodInertia {
    fn default() -> Self {
        Self {
            valence_inertia: 0.0,
            hurt_residue: 0.0,
            awkward_residue: 0.0,
            last_update_ms: 0,
        }
    }
}

impl RoomMoodInertia {
    pub fn subtle_feeling_hint(&self) -> Option<String> {
        if self.hurt_residue >= 0.45 {
            Some(format!(
                "刚才还有点委屈/没完全缓过来（情绪余震 {:.0}%），语气自然稍微收敛一点，不必强行假装完全没事。",
                self.hurt_residue * 100.0
            ))
        } else if self.awkward_residue >= 0.50 {
            Some(format!(
                "刚聊得有一点点小尴尬/接岔（别扭感 {:.0}%），可以轻快自然带过或顺口圆一下。",
                self.awkward_residue * 100.0
            ))
        } else if self.valence_inertia >= 0.55 {
            Some("刚才聊得挺开心，心里还留着一点轻快余温。".into())
        } else {
            None
        }
    }
}

/// 前扣带回发后词级交叉注意自省输出。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccConflictReadout {
    pub conflict_prob: f64,
    pub repair_impulse_prob: f64,
    pub hurt_residue: f64,
    pub awkward_residue: f64,
    pub valence_inertia: f64,
    /// 回复词序列 ↔ 用户词序列 4 头交叉注意平均聚焦对齐度 `0..1`
    #[serde(default)]
    pub token_cross_alignment: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InertiaTrainSample {
    pub x: [f64; INERTIA_IN_DIM],
    pub target: [f64; INERTIA_OUT_DIM],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccTrainSample {
    pub base_x: [f64; ACC_BASE_DIM],
    pub reply_tokens: Vec<[f64; ATTN_D_MODEL]>,
    pub user_tokens: Vec<[f64; ATTN_D_MODEL]>,
    pub target: [f64; ACC_OUT_DIM],
}

#[allow(clippy::too_many_arguments)]
pub fn build_inertia_features(
    dt_mins: f64,
    incoming_valence: f64,
    incoming_friction: f64,
    familiarity: f64,
    cur_hurt: f64,
    cur_awkward: f64,
    cur_valence_inertia: f64,
    energy: f64,
    arousal: f64,
    repair_warmth_signal: f64,
    tom_subtext: f64,
    is_group: bool,
) -> [f64; INERTIA_IN_DIM] {
    [
        (1.0 + dt_mins.max(0.0)).ln() / 5.0,
        incoming_valence.clamp(-1.0, 1.0),
        incoming_friction.clamp(0.0, 1.0),
        familiarity.clamp(0.0, 1.0),
        cur_hurt.clamp(0.0, 1.0),
        cur_awkward.clamp(0.0, 1.0),
        cur_valence_inertia.clamp(-1.0, 1.0),
        energy.clamp(0.0, 1.0),
        arousal.clamp(0.0, 1.0),
        repair_warmth_signal.clamp(0.0, 1.0),
        tom_subtext.clamp(0.0, 1.0),
        if is_group { 1.0 } else { 0.0 },
    ]
}

#[allow(clippy::too_many_arguments)]
pub fn build_acc_conflict_features(
    reply_chars: usize,
    user_chars: usize,
    valence_mismatch: f64,
    tom_subtext: f64,
    hurt_residue: f64,
    awkward_residue: f64,
    naturalness_score: f64,
    semantic_alignment: f64,
    energy: f64,
    is_group: bool,
) -> [f64; ACC_BASE_DIM] {
    let rc = (1.0 + reply_chars as f64).ln() / 80.0_f64.ln();
    let uc = (1.0 + user_chars as f64).ln() / 80.0_f64.ln();
    [
        rc.clamp(0.0, 1.5),
        uc.clamp(0.0, 1.5),
        valence_mismatch.clamp(0.0, 1.0),
        tom_subtext.clamp(0.0, 1.0),
        hurt_residue.clamp(0.0, 1.0),
        awkward_residue.clamp(0.0, 1.0),
        naturalness_score.clamp(0.0, 1.0),
        semantic_alignment.clamp(0.0, 1.0),
        energy.clamp(0.0, 1.0),
        if is_group { 1.0 } else { 0.0 },
    ]
}

fn tokens_from_text(text: &str) -> Vec<[f64; ATTN_D_MODEL]> {
    let raw = encode_semantic_tokens_16(text, 8);
    if raw.is_empty() {
        vec![[0.0; ATTN_D_MODEL]]
    } else {
        raw.into_iter()
            .map(|v| {
                let mut out = [0.0_f64; ATTN_D_MODEL];
                for i in 0..ATTN_D_MODEL {
                    out[i] = f64::from(v[i]);
                }
                out
            })
            .collect()
    }
}

struct AccGrads {
    wq: Vec<f64>,
    wk: Vec<f64>,
    wv: Vec<f64>,
    wo: Vec<f64>,
    cproj_w: Vec<f64>,
    cproj_b: Vec<f64>,
    wa1: Vec<f64>,
    ba1: Vec<f64>,
    wa2: Vec<f64>,
    ba2: Vec<f64>,
}

impl AccGrads {
    fn zeros() -> Self {
        Self {
            wq: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            wk: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            wv: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            wo: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            cproj_w: vec![0.0; ACC_CROSS_OUT_DIM * ATTN_D_MODEL],
            cproj_b: vec![0.0; ACC_CROSS_OUT_DIM],
            wa1: vec![0.0; ACC_HIDDEN * ACC_IN_DIM],
            ba1: vec![0.0; ACC_HIDDEN],
            wa2: vec![0.0; ACC_OUT_DIM * ACC_HIDDEN],
            ba2: vec![0.0; ACC_OUT_DIM],
        }
    }

    fn add_assign(&mut self, o: &Self) {
        let acc = |a: &mut [f64], b: &[f64]| {
            for (x, &y) in a.iter_mut().zip(b) {
                *x += y;
            }
        };
        acc(&mut self.wq, &o.wq);
        acc(&mut self.wk, &o.wk);
        acc(&mut self.wv, &o.wv);
        acc(&mut self.wo, &o.wo);
        acc(&mut self.cproj_w, &o.cproj_w);
        acc(&mut self.cproj_b, &o.cproj_b);
        acc(&mut self.wa1, &o.wa1);
        acc(&mut self.ba1, &o.ba1);
        acc(&mut self.wa2, &o.wa2);
        acc(&mut self.ba2, &o.ba2);
    }
}

/// `#28 NeuralMoodInertiaAccNet`（1,710 参数纯 Rust 情绪惯性 + 词级交叉注意 ACC 冲突监测网）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralMoodInertiaAccNet {
    #[serde(default)]
    pub schema_version: u32,
    pub wi1: Vec<f64>,
    pub bi1: Vec<f64>,
    pub wi2: Vec<f64>,
    pub bi2: Vec<f64>,
    // Token 级 4 头交叉注意力（Q=回复词序列, K/V=用户原话词序列）
    #[serde(default = "default_cross_mat")]
    pub acc_cross_wq: Vec<f64>,
    #[serde(default = "default_cross_mat")]
    pub acc_cross_wk: Vec<f64>,
    #[serde(default = "default_cross_mat")]
    pub acc_cross_wv: Vec<f64>,
    #[serde(default = "default_cross_mat")]
    pub acc_cross_wo: Vec<f64>,
    #[serde(default = "default_cross_proj_w")]
    pub acc_cross_proj_w: Vec<f64>,
    #[serde(default = "default_cross_proj_b")]
    pub acc_cross_proj_b: Vec<f64>,
    pub wa1: Vec<f64>,
    pub ba1: Vec<f64>,
    pub wa2: Vec<f64>,
    pub ba2: Vec<f64>,
    pub model_version: u64,
    pub total_inertia_steps: u64,
    pub total_acc_audits: u64,
    pub total_repair_impulses: u64,
    pub total_online_updates: u64,
    #[serde(default)]
    pub room_inertia: BTreeMap<String, RoomMoodInertia>,
    #[serde(default)]
    pub last_acc_readout: Option<AccConflictReadout>,
    #[serde(default)]
    pub online_inertia_samples: Vec<InertiaTrainSample>,
    #[serde(default)]
    pub online_acc_samples: Vec<AccTrainSample>,
}

impl Default for NeuralMoodInertiaAccNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1228)
    }
}

impl NeuralMoodInertiaAccNet {
    pub fn param_count(&self) -> usize {
        self.wi1.len()
            + self.bi1.len()
            + self.wi2.len()
            + self.bi2.len()
            + self.acc_cross_wq.len()
            + self.acc_cross_wk.len()
            + self.acc_cross_wv.len()
            + self.acc_cross_wo.len()
            + self.acc_cross_proj_w.len()
            + self.acc_cross_proj_b.len()
            + self.wa1.len()
            + self.ba1.len()
            + self.wa2.len()
            + self.ba2.len()
    }

    pub fn ensure_transformer_upgraded(&mut self) {
        if self.schema_version < MOOD_ACC_SCHEMA_VERSION {
            let saved_rooms = std::mem::take(&mut self.room_inertia);
            let saved_steps = self.total_inertia_steps;
            let saved_audits = self.total_acc_audits;
            let saved_repairs = self.total_repair_impulses;
            *self = Self::bootstrapped(2026_1228);
            self.room_inertia = saved_rooms;
            self.total_inertia_steps = saved_steps;
            self.total_acc_audits = saved_audits;
            self.total_repair_impulses = saved_repairs;
        }
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x4143_4332_3800_0002;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        Self {
            schema_version: MOOD_ACC_SCHEMA_VERSION,
            wi1: init_mat(INERTIA_HIDDEN, INERTIA_IN_DIM, &mut s),
            bi1: vec![0.0; INERTIA_HIDDEN],
            wi2: init_mat(INERTIA_OUT_DIM, INERTIA_HIDDEN, &mut s),
            bi2: vec![-0.5, -0.3, -1.0, -1.0],
            acc_cross_wq: init_mat(ATTN_D_MODEL, ATTN_D_MODEL, &mut s),
            acc_cross_wk: init_mat(ATTN_D_MODEL, ATTN_D_MODEL, &mut s),
            acc_cross_wv: init_mat(ATTN_D_MODEL, ATTN_D_MODEL, &mut s),
            acc_cross_wo: init_mat(ATTN_D_MODEL, ATTN_D_MODEL, &mut s),
            acc_cross_proj_w: init_mat(ACC_CROSS_OUT_DIM, ATTN_D_MODEL, &mut s),
            acc_cross_proj_b: vec![0.0; ACC_CROSS_OUT_DIM],
            wa1: init_mat(ACC_HIDDEN, ACC_IN_DIM, &mut s),
            ba1: vec![0.0; ACC_HIDDEN],
            wa2: init_mat(ACC_OUT_DIM, ACC_HIDDEN, &mut s),
            ba2: vec![-1.2, -1.5],
            model_version: 0,
            total_inertia_steps: 0,
            total_acc_audits: 0,
            total_repair_impulses: 0,
            total_online_updates: 0,
            room_inertia: BTreeMap::new(),
            last_acc_readout: None,
            online_inertia_samples: Vec::new(),
            online_acc_samples: Vec::new(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let (idata, adata) = bootstrap_mood_acc_datasets();
        for epoch in 0..600 {
            let lr = if epoch < 300 { 0.42 } else { 0.20 };
            let _ = net.train_inertia_epoch(&idata, lr, 2e-4);
            let _ = net.train_acc_epoch(&adata, lr, 2e-4);
        }
        net.model_version = 1;
        net.schema_version = MOOD_ACC_SCHEMA_VERSION;
        net
    }

    pub fn forward_inertia_probs(&self, x: &[f64; INERTIA_IN_DIM]) -> [f64; INERTIA_OUT_DIM] {
        let mut h = [0.0_f64; INERTIA_HIDDEN];
        for r in 0..INERTIA_HIDDEN {
            let mut acc = self.bi1[r];
            let row = r * INERTIA_IN_DIM;
            for c in 0..INERTIA_IN_DIM {
                acc += self.wi1[row + c] * x[c];
            }
            h[r] = silu(acc);
        }
        let mut out = [0.0_f64; INERTIA_OUT_DIM];
        for o in 0..INERTIA_OUT_DIM {
            let mut acc = self.bi2[o];
            let row = o * INERTIA_HIDDEN;
            for r in 0..INERTIA_HIDDEN {
                acc += self.wi2[row + r] * h[r];
            }
            out[o] = sigmoid(acc);
        }
        out
    }

    /// 词级 4 头交叉注意力前向：`Q = reply_tokens`, `K/V = user_tokens`，返回 4 维对齐特征与平均对齐度。
    fn cross_attend_tokens(
        &self,
        reply_tokens: &[[f64; ATTN_D_MODEL]],
        user_tokens: &[[f64; ATTN_D_MODEL]],
    ) -> ([f64; ACC_CROSS_OUT_DIM], f64) {
        let fallback = [[0.0_f64; ATTN_D_MODEL]];
        let rq = if reply_tokens.is_empty() {
            &fallback[..]
        } else {
            reply_tokens
        };
        let ukv = if user_tokens.is_empty() {
            &fallback[..]
        } else {
            user_tokens
        };
        let nq = rq.len();
        let nk = ukv.len();

        let mat_mul = |w: &[f64], seq: &[[f64; ATTN_D_MODEL]]| -> Vec<[f64; ATTN_D_MODEL]> {
            seq.iter()
                .map(|x| {
                    let mut out = [0.0_f64; ATTN_D_MODEL];
                    for r in 0..ATTN_D_MODEL {
                        let row = r * ATTN_D_MODEL;
                        let mut acc = 0.0;
                        for c in 0..ATTN_D_MODEL {
                            acc += w[row + c] * x[c];
                        }
                        out[r] = acc;
                    }
                    out
                })
                .collect()
        };
        let qs = mat_mul(&self.acc_cross_wq, rq);
        let ks = mat_mul(&self.acc_cross_wk, ukv);
        let vs = mat_mul(&self.acc_cross_wv, ukv);

        let scale = 1.0 / (ATTN_D_HEAD as f64).sqrt();
        let mut pooled_out = [0.0_f64; ATTN_D_MODEL];
        let mut align_acc = 0.0;
        for i in 0..nq {
            let mut concat = [0.0_f64; ATTN_D_MODEL];
            for h in 0..ATTN_N_HEADS {
                let off = h * ATTN_D_HEAD;
                let mut scores = vec![0.0_f64; nk];
                let mut max_s = f64::NEG_INFINITY;
                for j in 0..nk {
                    let mut dot = 0.0;
                    for d in 0..ATTN_D_HEAD {
                        dot += qs[i][off + d] * ks[j][off + d];
                    }
                    let s = dot * scale;
                    scores[j] = s;
                    if s > max_s {
                        max_s = s;
                    }
                }
                let mut sum_e = 0.0;
                for s in &mut scores {
                    *s = (*s - max_s).exp();
                    sum_e += *s;
                }
                let mut max_w = 0.0_f64;
                for j in 0..nk {
                    let w = scores[j] / sum_e.max(1e-12);
                    if w > max_w {
                        max_w = w;
                    }
                    for d in 0..ATTN_D_HEAD {
                        concat[off + d] += w * vs[j][off + d];
                    }
                }
                align_acc += max_w / ((nq * ATTN_N_HEADS) as f64);
            }
            for r in 0..ATTN_D_MODEL {
                let row = r * ATTN_D_MODEL;
                let mut acc = 0.0;
                for c in 0..ATTN_D_MODEL {
                    acc += self.acc_cross_wo[row + c] * concat[c];
                }
                // 残差对比：回复词与交叉对齐后的上下文之差保留对齐/偏离信息
                pooled_out[r] += (rq[i][r] + acc) / (nq as f64);
            }
        }
        let mut feats = [0.0_f64; ACC_CROSS_OUT_DIM];
        for o in 0..ACC_CROSS_OUT_DIM {
            let mut acc = self.acc_cross_proj_b[o];
            let row = o * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                acc += self.acc_cross_proj_w[row + d] * pooled_out[d];
            }
            feats[o] = sigmoid(acc);
        }
        (feats, align_acc.clamp(0.0, 1.0))
    }

    pub fn forward_acc_probs(
        &self,
        base_x: &[f64; ACC_BASE_DIM],
        reply_tokens: &[[f64; ATTN_D_MODEL]],
        user_tokens: &[[f64; ATTN_D_MODEL]],
    ) -> ([f64; ACC_OUT_DIM], f64) {
        let (cross_f, align) = self.cross_attend_tokens(reply_tokens, user_tokens);
        let mut x = [0.0_f64; ACC_IN_DIM];
        x[..ACC_BASE_DIM].copy_from_slice(base_x);
        x[ACC_BASE_DIM..].copy_from_slice(&cross_f);

        let mut h = [0.0_f64; ACC_HIDDEN];
        for r in 0..ACC_HIDDEN {
            let mut acc = self.ba1[r];
            let row = r * ACC_IN_DIM;
            for c in 0..ACC_IN_DIM {
                acc += self.wa1[row + c] * x[c];
            }
            h[r] = silu(acc);
        }
        let mut out = [0.0_f64; ACC_OUT_DIM];
        for o in 0..ACC_OUT_DIM {
            let mut acc = self.ba2[o];
            let row = o * ACC_HIDDEN;
            for r in 0..ACC_HIDDEN {
                acc += self.wa2[row + r] * h[r];
            }
            out[o] = sigmoid(acc);
        }
        (out, align)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn step_room_inertia(
        &mut self,
        room_id: &str,
        now_ms: i64,
        incoming_valence: f64,
        incoming_friction: f64,
        familiarity: f64,
        energy: f64,
        arousal: f64,
        repair_warmth_signal: f64,
        tom_subtext: f64,
        is_group: bool,
    ) -> RoomMoodInertia {
        if !self.room_inertia.contains_key(room_id)
            && self.room_inertia.len() >= MAX_TRACKED_ROOMS
            && let Some(oldest) = self
                .room_inertia
                .iter()
                .min_by_key(|(_, st)| st.last_update_ms)
                .map(|(k, _)| k.clone())
        {
            self.room_inertia.remove(&oldest);
        }
        let cur = self.room_inertia.get(room_id).copied().unwrap_or_default();
        let dt_mins = if cur.last_update_ms > 0 && now_ms > cur.last_update_ms {
            ((now_ms - cur.last_update_ms) as f64 / 60_000.0).clamp(0.02, 720.0)
        } else {
            1.0
        };
        let x = build_inertia_features(
            dt_mins,
            incoming_valence,
            incoming_friction,
            familiarity,
            cur.hurt_residue,
            cur.awkward_residue,
            cur.valence_inertia,
            energy,
            arousal,
            repair_warmth_signal,
            tom_subtext,
            is_group,
        );
        let p = self.forward_inertia_probs(&x);
        let lambda = 0.015 + p[0] * 0.205;
        let retain = (-lambda * dt_mins).exp();
        let gain = 0.15 + p[1] * 0.55;

        let next_valence = (cur.valence_inertia * retain
            + incoming_valence.clamp(-1.0, 1.0) * gain)
            .clamp(-1.0, 1.0);
        let hurt_soothe = if repair_warmth_signal > 0.55 {
            0.70
        } else {
            0.94
        };
        let next_hurt = (cur.hurt_residue * retain * hurt_soothe
            + p[2] * incoming_friction.clamp(0.0, 1.0) * 0.85)
            .clamp(0.0, 1.0);
        let next_awk = (cur.awkward_residue * retain * 0.88 + p[3] * 0.45).clamp(0.0, 1.0);

        let updated = RoomMoodInertia {
            valence_inertia: next_valence,
            hurt_residue: next_hurt,
            awkward_residue: next_awk,
            last_update_ms: now_ms,
        };
        self.room_inertia.insert(room_id.to_string(), updated);
        self.total_inertia_steps = self.total_inertia_steps.saturating_add(1);
        updated
    }

    /// 词级 4 头交叉注意发后自省（接收真实回复文本与用户原话文本做逐词语义对齐）。
    #[allow(clippy::too_many_arguments)]
    pub fn audit_post_send_texts(
        &mut self,
        room_id: &str,
        reply_text: &str,
        user_text: &str,
        valence_mismatch: f64,
        tom_subtext: f64,
        naturalness_score: f64,
        semantic_alignment: f64,
        energy: f64,
        is_group: bool,
    ) -> AccConflictReadout {
        let r_toks = tokens_from_text(reply_text);
        let u_toks = tokens_from_text(user_text);
        self.audit_post_send_tokens(
            room_id,
            reply_text.chars().count(),
            user_text.chars().count(),
            &r_toks,
            &u_toks,
            valence_mismatch,
            tom_subtext,
            naturalness_score,
            semantic_alignment,
            energy,
            is_group,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn audit_post_send_tokens(
        &mut self,
        room_id: &str,
        reply_chars: usize,
        user_chars: usize,
        reply_tokens: &[[f64; ATTN_D_MODEL]],
        user_tokens: &[[f64; ATTN_D_MODEL]],
        valence_mismatch: f64,
        tom_subtext: f64,
        naturalness_score: f64,
        semantic_alignment: f64,
        energy: f64,
        is_group: bool,
    ) -> AccConflictReadout {
        let cur = self.room_inertia.get(room_id).copied().unwrap_or_default();
        let base_x = build_acc_conflict_features(
            reply_chars,
            user_chars,
            valence_mismatch,
            tom_subtext,
            cur.hurt_residue,
            cur.awkward_residue,
            naturalness_score,
            semantic_alignment,
            energy,
            is_group,
        );
        let (p, cross_align) = self.forward_acc_probs(&base_x, reply_tokens, user_tokens);
        let conflict = p[0];
        let repair = p[1];

        let mut updated = cur;
        if conflict >= 0.55 {
            updated.awkward_residue =
                (updated.awkward_residue + (conflict - 0.45) * 0.55).clamp(0.0, 1.0);
            self.room_inertia.insert(room_id.to_string(), updated);
        }
        self.total_acc_audits = self.total_acc_audits.saturating_add(1);
        if repair >= 0.65 {
            self.total_repair_impulses = self.total_repair_impulses.saturating_add(1);
        }
        let readout = AccConflictReadout {
            conflict_prob: conflict,
            repair_impulse_prob: repair,
            hurt_residue: updated.hurt_residue,
            awkward_residue: updated.awkward_residue,
            valence_inertia: updated.valence_inertia,
            token_cross_alignment: cross_align,
        };
        self.last_acc_readout = Some(readout);
        readout
    }

    pub fn record_online_acc_feedback(
        &mut self,
        base_x: [f64; ACC_BASE_DIM],
        reply_text: &str,
        user_text: &str,
        target: [f64; ACC_OUT_DIM],
    ) {
        let sample = AccTrainSample {
            base_x,
            reply_tokens: tokens_from_text(reply_text),
            user_tokens: tokens_from_text(user_text),
            target,
        };
        let _ = self.train_acc_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_acc_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_acc_samples.remove(0);
        }
        self.online_acc_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    pub fn purge_room(&mut self, room_id: &str) -> bool {
        self.room_inertia.remove(room_id).is_some()
    }

    pub fn inertia_loss_and_grads(
        &self,
        sample: &InertiaTrainSample,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut pre = [0.0_f64; INERTIA_HIDDEN];
        let mut h = [0.0_f64; INERTIA_HIDDEN];
        for r in 0..INERTIA_HIDDEN {
            let mut acc = self.bi1[r];
            let row = r * INERTIA_IN_DIM;
            for c in 0..INERTIA_IN_DIM {
                acc += self.wi1[row + c] * sample.x[c];
            }
            pre[r] = acc;
            h[r] = silu(acc);
        }
        let mut loss = 0.0;
        let mut dz = [0.0_f64; INERTIA_OUT_DIM];
        for o in 0..INERTIA_OUT_DIM {
            let mut z = self.bi2[o];
            let row = o * INERTIA_HIDDEN;
            for r in 0..INERTIA_HIDDEN {
                z += self.wi2[row + r] * h[r];
            }
            let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
            let y = sample.target[o].clamp(0.0, 1.0);
            loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) / (INERTIA_OUT_DIM as f64);
            dz[o] = (p - y) / (INERTIA_OUT_DIM as f64);
        }
        let mut gw2 = vec![0.0; INERTIA_OUT_DIM * INERTIA_HIDDEN];
        let mut gb2 = vec![0.0; INERTIA_OUT_DIM];
        let mut dh = [0.0_f64; INERTIA_HIDDEN];
        for o in 0..INERTIA_OUT_DIM {
            gb2[o] = dz[o];
            let row = o * INERTIA_HIDDEN;
            for r in 0..INERTIA_HIDDEN {
                gw2[row + r] = dz[o] * h[r];
                dh[r] += dz[o] * self.wi2[row + r];
            }
        }
        let mut gw1 = vec![0.0; INERTIA_HIDDEN * INERTIA_IN_DIM];
        let mut gb1 = vec![0.0; INERTIA_HIDDEN];
        for r in 0..INERTIA_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            gb1[r] = dpre;
            let row = r * INERTIA_IN_DIM;
            for c in 0..INERTIA_IN_DIM {
                gw1[row + c] = dpre * sample.x[c];
            }
        }
        (loss, gw1, gb1, gw2, gb2)
    }

    fn acc_loss_and_grads_internal(&self, sample: &AccTrainSample) -> (f64, AccGrads) {
        let mut g = AccGrads::zeros();
        let fallback = [[0.0_f64; ATTN_D_MODEL]];
        let rq = if sample.reply_tokens.is_empty() {
            &fallback[..]
        } else {
            &sample.reply_tokens[..]
        };
        let ukv = if sample.user_tokens.is_empty() {
            &fallback[..]
        } else {
            &sample.user_tokens[..]
        };
        let nq = rq.len();
        let nk = ukv.len();

        let mat_mul = |w: &[f64], seq: &[[f64; ATTN_D_MODEL]]| -> Vec<[f64; ATTN_D_MODEL]> {
            seq.iter()
                .map(|x| {
                    let mut out = [0.0_f64; ATTN_D_MODEL];
                    for r in 0..ATTN_D_MODEL {
                        let row = r * ATTN_D_MODEL;
                        let mut acc = 0.0;
                        for c in 0..ATTN_D_MODEL {
                            acc += w[row + c] * x[c];
                        }
                        out[r] = acc;
                    }
                    out
                })
                .collect()
        };
        let qs = mat_mul(&self.acc_cross_wq, rq);
        let ks = mat_mul(&self.acc_cross_wk, ukv);
        let vs = mat_mul(&self.acc_cross_wv, ukv);

        let scale = 1.0 / (ATTN_D_HEAD as f64).sqrt();
        let mut attn_w = vec![vec![vec![0.0_f64; nk]; nq]; ATTN_N_HEADS];
        let mut concats = vec![[0.0_f64; ATTN_D_MODEL]; nq];
        let mut pooled_out = [0.0_f64; ATTN_D_MODEL];
        for i in 0..nq {
            for h in 0..ATTN_N_HEADS {
                let off = h * ATTN_D_HEAD;
                let mut max_s = f64::NEG_INFINITY;
                for j in 0..nk {
                    let mut dot = 0.0;
                    for d in 0..ATTN_D_HEAD {
                        dot += qs[i][off + d] * ks[j][off + d];
                    }
                    let s = dot * scale;
                    attn_w[h][i][j] = s;
                    if s > max_s {
                        max_s = s;
                    }
                }
                let mut sum_e = 0.0;
                for j in 0..nk {
                    attn_w[h][i][j] = (attn_w[h][i][j] - max_s).exp();
                    sum_e += attn_w[h][i][j];
                }
                for j in 0..nk {
                    attn_w[h][i][j] /= sum_e.max(1e-12);
                    for d in 0..ATTN_D_HEAD {
                        concats[i][off + d] += attn_w[h][i][j] * vs[j][off + d];
                    }
                }
            }
            for r in 0..ATTN_D_MODEL {
                let row = r * ATTN_D_MODEL;
                let mut acc = 0.0;
                for c in 0..ATTN_D_MODEL {
                    acc += self.acc_cross_wo[row + c] * concats[i][c];
                }
                pooled_out[r] += (rq[i][r] + acc) / (nq as f64);
            }
        }
        let mut cross_f = [0.0_f64; ACC_CROSS_OUT_DIM];
        for o in 0..ACC_CROSS_OUT_DIM {
            let mut acc = self.acc_cross_proj_b[o];
            let row = o * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                acc += self.acc_cross_proj_w[row + d] * pooled_out[d];
            }
            cross_f[o] = sigmoid(acc);
        }

        let mut x = [0.0_f64; ACC_IN_DIM];
        x[..ACC_BASE_DIM].copy_from_slice(&sample.base_x);
        x[ACC_BASE_DIM..].copy_from_slice(&cross_f);

        let mut pre = [0.0_f64; ACC_HIDDEN];
        let mut h_act = [0.0_f64; ACC_HIDDEN];
        for r in 0..ACC_HIDDEN {
            let mut acc = self.ba1[r];
            let row = r * ACC_IN_DIM;
            for c in 0..ACC_IN_DIM {
                acc += self.wa1[row + c] * x[c];
            }
            pre[r] = acc;
            h_act[r] = silu(acc);
        }

        let mut loss = 0.0;
        let mut dz = [0.0_f64; ACC_OUT_DIM];
        for o in 0..ACC_OUT_DIM {
            let mut z = self.ba2[o];
            let row = o * ACC_HIDDEN;
            for r in 0..ACC_HIDDEN {
                z += self.wa2[row + r] * h_act[r];
            }
            let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
            let y = sample.target[o].clamp(0.0, 1.0);
            loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) / (ACC_OUT_DIM as f64);
            dz[o] = (p - y) / (ACC_OUT_DIM as f64);
        }

        // Backprop MLP
        let mut dh = [0.0_f64; ACC_HIDDEN];
        for o in 0..ACC_OUT_DIM {
            g.ba2[o] = dz[o];
            let row = o * ACC_HIDDEN;
            for r in 0..ACC_HIDDEN {
                g.wa2[row + r] = dz[o] * h_act[r];
                dh[r] += dz[o] * self.wa2[row + r];
            }
        }
        let mut d_cross_f = [0.0_f64; ACC_CROSS_OUT_DIM];
        for r in 0..ACC_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            g.ba1[r] = dpre;
            let row = r * ACC_IN_DIM;
            for c in 0..ACC_IN_DIM {
                g.wa1[row + c] = dpre * x[c];
            }
            for o in 0..ACC_CROSS_OUT_DIM {
                d_cross_f[o] += dpre * self.wa1[row + ACC_BASE_DIM + o];
            }
        }

        // Backprop Cross-Attention projection → W_O → 4-Head Scaled Dot-Product → W_Q/W_K/W_V
        let mut d_pooled = [0.0_f64; ATTN_D_MODEL];
        for o in 0..ACC_CROSS_OUT_DIM {
            let dz_c = d_cross_f[o] * cross_f[o] * (1.0 - cross_f[o]);
            g.cproj_b[o] = dz_c;
            let row = o * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                g.cproj_w[row + d] = dz_c * pooled_out[d];
                d_pooled[d] += dz_c * self.acc_cross_proj_w[row + d];
            }
        }

        let inv_nq = 1.0 / (nq as f64);
        let mut d_qs = vec![[0.0_f64; ATTN_D_MODEL]; nq];
        let mut d_ks = vec![[0.0_f64; ATTN_D_MODEL]; nk];
        let mut d_vs = vec![[0.0_f64; ATTN_D_MODEL]; nk];

        for i in 0..nq {
            let mut d_concat = [0.0_f64; ATTN_D_MODEL];
            for r in 0..ATTN_D_MODEL {
                let d_acc = d_pooled[r] * inv_nq;
                let row = r * ATTN_D_MODEL;
                for c in 0..ATTN_D_MODEL {
                    g.wo[row + c] += d_acc * concats[i][c];
                    d_concat[c] += d_acc * self.acc_cross_wo[row + c];
                }
            }
            for h in 0..ATTN_N_HEADS {
                let off = h * ATTN_D_HEAD;
                let mut d_alpha = vec![0.0_f64; nk];
                for j in 0..nk {
                    for d in 0..ATTN_D_HEAD {
                        d_alpha[j] += d_concat[off + d] * vs[j][off + d];
                        d_vs[j][off + d] += attn_w[h][i][j] * d_concat[off + d];
                    }
                }
                let dot_da: f64 = (0..nk).map(|j| attn_w[h][i][j] * d_alpha[j]).sum();
                for j in 0..nk {
                    let d_score = attn_w[h][i][j] * (d_alpha[j] - dot_da) * scale;
                    for d in 0..ATTN_D_HEAD {
                        d_qs[i][off + d] += d_score * ks[j][off + d];
                        d_ks[j][off + d] += d_score * qs[i][off + d];
                    }
                }
            }
        }
        for i in 0..nq {
            for r in 0..ATTN_D_MODEL {
                let row = r * ATTN_D_MODEL;
                for c in 0..ATTN_D_MODEL {
                    g.wq[row + c] += d_qs[i][r] * rq[i][c];
                }
            }
        }
        for j in 0..nk {
            for r in 0..ATTN_D_MODEL {
                let row = r * ATTN_D_MODEL;
                for c in 0..ATTN_D_MODEL {
                    g.wk[row + c] += d_ks[j][r] * ukv[j][c];
                    g.wv[row + c] += d_vs[j][r] * ukv[j][c];
                }
            }
        }
        (loss, g)
    }

    pub fn eval_acc_loss(&self, samples: &[AccTrainSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples
            .iter()
            .map(|s| self.acc_loss_and_grads_internal(s).0)
            .sum::<f64>()
            / (samples.len() as f64)
    }

    pub fn train_inertia_epoch(
        &mut self,
        samples: &[InertiaTrainSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        let (mut aw1, mut ab1, mut aw2, mut ab2) = (
            vec![0.0; self.wi1.len()],
            vec![0.0; self.bi1.len()],
            vec![0.0; self.wi2.len()],
            vec![0.0; self.bi2.len()],
        );
        for s in samples {
            let (l, g1, gb1, g2, gb2) = self.inertia_loss_and_grads(s);
            total += l;
            for (a, b) in aw1.iter_mut().zip(&g1) {
                *a += *b;
            }
            for (a, b) in ab1.iter_mut().zip(&gb1) {
                *a += *b;
            }
            for (a, b) in aw2.iter_mut().zip(&g2) {
                *a += *b;
            }
            for (a, b) in ab2.iter_mut().zip(&gb2) {
                *a += *b;
            }
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                *wi = *wi * (1.0 - lr * wd) - lr * (gi * inv_n).clamp(-3.0, 3.0);
            }
        };
        apply(&mut self.wi1, &aw1, weight_decay);
        apply(&mut self.bi1, &ab1, 0.0);
        apply(&mut self.wi2, &aw2, weight_decay);
        apply(&mut self.bi2, &ab2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }

    pub fn train_acc_epoch(
        &mut self,
        samples: &[AccTrainSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        let mut acc = AccGrads::zeros();
        for s in samples {
            let (l, g) = self.acc_loss_and_grads_internal(s);
            total += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                *wi = *wi * (1.0 - lr * wd) - lr * (gi * inv_n).clamp(-3.0, 3.0);
            }
        };
        apply(&mut self.acc_cross_wq, &acc.wq, weight_decay);
        apply(&mut self.acc_cross_wk, &acc.wk, weight_decay);
        apply(&mut self.acc_cross_wv, &acc.wv, weight_decay);
        apply(&mut self.acc_cross_wo, &acc.wo, weight_decay);
        apply(&mut self.acc_cross_proj_w, &acc.cproj_w, weight_decay);
        apply(&mut self.acc_cross_proj_b, &acc.cproj_b, 0.0);
        apply(&mut self.wa1, &acc.wa1, weight_decay);
        apply(&mut self.ba1, &acc.ba1, 0.0);
        apply(&mut self.wa2, &acc.wa2, weight_decay);
        apply(&mut self.ba2, &acc.ba2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }
}

pub fn bootstrap_mood_acc_datasets() -> (Vec<InertiaTrainSample>, Vec<AccTrainSample>) {
    let inertia = vec![
        InertiaTrainSample {
            x: build_inertia_features(
                1.0, -0.75, 0.85, 0.82, 0.05, 0.05, 0.1, 0.65, 0.55, 0.0, 0.1, false,
            ),
            target: [0.15, 0.82, 0.90, 0.35],
        },
        InertiaTrainSample {
            x: build_inertia_features(
                1.0, 0.10, 0.05, 0.80, 0.68, 0.15, -0.45, 0.60, 0.45, 0.05, 0.1, false,
            ),
            target: [0.18, 0.25, 0.10, 0.12],
        },
        InertiaTrainSample {
            x: build_inertia_features(
                3.0, 0.65, 0.0, 0.82, 0.55, 0.10, -0.30, 0.65, 0.45, 0.90, 0.05, false,
            ),
            target: [0.82, 0.65, 0.04, 0.05],
        },
        InertiaTrainSample {
            x: build_inertia_features(
                2.0, 0.70, 0.0, 0.85, 0.0, 0.0, 0.35, 0.80, 0.60, 0.30, 0.05, false,
            ),
            target: [0.35, 0.60, 0.03, 0.04],
        },
        InertiaTrainSample {
            x: build_inertia_features(
                2.0, -0.40, 0.55, 0.75, 0.20, 0.20, -0.15, 0.20, 0.30, 0.0, 0.45, false,
            ),
            target: [0.22, 0.72, 0.68, 0.48],
        },
        InertiaTrainSample {
            x: build_inertia_features(
                180.0, 0.25, 0.0, 0.75, 0.40, 0.15, -0.20, 0.70, 0.45, 0.20, 0.05, false,
            ),
            target: [0.85, 0.50, 0.04, 0.04],
        },
        InertiaTrainSample {
            x: build_inertia_features(
                2.0, -0.15, 0.25, 0.50, 0.05, 0.25, 0.0, 0.65, 0.45, 0.0, 0.15, true,
            ),
            target: [0.55, 0.35, 0.15, 0.65],
        },
    ];

    let tok_a = [
        0.6, 0.4, -0.3, 0.5, 0.2, -0.1, 0.3, 0.1, -0.4, 0.5, 0.2, 0.3, -0.2, 0.4, 0.1, 0.2,
    ];
    let tok_a2 = [
        0.5, 0.5, -0.2, 0.4, 0.3, -0.2, 0.2, 0.2, -0.3, 0.4, 0.1, 0.4, -0.1, 0.3, 0.2, 0.1,
    ];
    let tok_opp = [
        -0.6, -0.4, 0.5, -0.5, -0.3, 0.4, -0.4, -0.2, 0.5, -0.4, -0.3, -0.2, 0.4, -0.5, -0.2, -0.3,
    ];

    let acc = vec![
        AccTrainSample {
            base_x: build_acc_conflict_features(
                18, 20, 0.05, 0.10, 0.05, 0.05, 0.88, 0.85, 0.75, false,
            ),
            reply_tokens: vec![tok_a, tok_a2],
            user_tokens: vec![tok_a, tok_a2],
            target: [0.05, 0.03],
        },
        AccTrainSample {
            base_x: build_acc_conflict_features(
                68, 6, 0.85, 0.82, 0.10, 0.20, 0.45, 0.18, 0.70, false,
            ),
            reply_tokens: vec![tok_opp, tok_opp],
            user_tokens: vec![tok_a],
            target: [0.92, 0.88],
        },
        AccTrainSample {
            base_x: build_acc_conflict_features(
                42, 24, 0.55, 0.35, 0.15, 0.35, 0.32, 0.12, 0.55, false,
            ),
            reply_tokens: vec![tok_opp, tok_a2],
            user_tokens: vec![tok_a, tok_a],
            target: [0.88, 0.82],
        },
        AccTrainSample {
            base_x: build_acc_conflict_features(
                9, 14, 0.18, 0.15, 0.60, 0.10, 0.80, 0.75, 0.55, false,
            ),
            reply_tokens: vec![tok_a],
            user_tokens: vec![tok_a2],
            target: [0.14, 0.08],
        },
        AccTrainSample {
            base_x: build_acc_conflict_features(
                15, 18, 0.10, 0.10, 0.05, 0.10, 0.82, 0.76, 0.70, true,
            ),
            reply_tokens: vec![tok_a2],
            user_tokens: vec![tok_a, tok_a2],
            target: [0.08, 0.04],
        },
        AccTrainSample {
            base_x: build_acc_conflict_features(
                32, 10, 0.42, 0.40, 0.10, 0.30, 0.62, 0.42, 0.45, false,
            ),
            reply_tokens: vec![tok_opp, tok_a],
            user_tokens: vec![tok_a2],
            target: [0.48, 0.24],
        },
    ];
    (inertia, acc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mood_inertia_acc_analytical_gradients_match_finite_differences() {
        let net = NeuralMoodInertiaAccNet::init_seeded(1228);
        assert_eq!(net.param_count(), MOOD_INERTIA_ACC_PARAM_COUNT);
        let (idata, adata) = bootstrap_mood_acc_datasets();
        let eps = 1e-5;

        let (_, gwi1, _, gwi2, _) = net.inertia_loss_and_grads(&idata[0]);
        for idx in [0usize, 37, gwi1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.wi1[idx] += eps;
            m.wi1[idx] -= eps;
            let num = (p.inertia_loss_and_grads(&idata[0]).0
                - m.inertia_loss_and_grads(&idata[0]).0)
                / (2.0 * eps);
            assert!((gwi1[idx] - num).abs() < 1e-5, "wi1[{idx}]");
        }
        let _ = gwi2;

        let (_, g) = net.acc_loss_and_grads_internal(&adata[1]);
        for idx in [0usize, 47, g.wq.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.acc_cross_wq[idx] += eps;
            m.acc_cross_wq[idx] -= eps;
            let num = (p.acc_loss_and_grads_internal(&adata[1]).0
                - m.acc_loss_and_grads_internal(&adata[1]).0)
                / (2.0 * eps);
            assert!((g.wq[idx] - num).abs() < 1e-5, "acc_cross_wq[{idx}]");
        }
        for idx in [0usize, 91, g.wk.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.acc_cross_wk[idx] += eps;
            m.acc_cross_wk[idx] -= eps;
            let num = (p.acc_loss_and_grads_internal(&adata[1]).0
                - m.acc_loss_and_grads_internal(&adata[1]).0)
                / (2.0 * eps);
            assert!((g.wk[idx] - num).abs() < 1e-5, "acc_cross_wk[{idx}]");
        }
        for idx in [0usize, 29, g.wa1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.wa1[idx] += eps;
            m.wa1[idx] -= eps;
            let num = (p.acc_loss_and_grads_internal(&adata[1]).0
                - m.acc_loss_and_grads_internal(&adata[1]).0)
                / (2.0 * eps);
            assert!((g.wa1[idx] - num).abs() < 1e-5, "wa1[{idx}]");
        }
    }

    #[test]
    fn mood_inertia_persists_after_hurt_and_acc_detects_misaligned_reply() {
        let mut net = NeuralMoodInertiaAccNet::bootstrapped(2026_1228);
        let t0 = 1_700_000_000_000i64;
        let s1 =
            net.step_room_inertia("room:a", t0, -0.75, 0.85, 0.82, 0.65, 0.55, 0.0, 0.1, false);
        assert!(s1.hurt_residue > 0.55, "s1={s1:?}");
        let s2 = net.step_room_inertia(
            "room:a",
            t0 + 60_000,
            0.10,
            0.0,
            0.82,
            0.65,
            0.45,
            0.0,
            0.1,
            false,
        );
        assert!(
            s2.hurt_residue > 0.42,
            "hurt should linger across turns: s2={s2:?}"
        );
        assert!(!net.room_inertia.contains_key("room:b"));

        let (_, adata) = bootstrap_mood_acc_datasets();
        let ok_audit = net.audit_post_send_tokens(
            "room:b",
            18,
            20,
            &adata[0].reply_tokens,
            &adata[0].user_tokens,
            0.05,
            0.10,
            0.88,
            0.85,
            0.75,
            false,
        );
        let bad_audit = net.audit_post_send_tokens(
            "room:b",
            68,
            6,
            &adata[1].reply_tokens,
            &adata[1].user_tokens,
            0.85,
            0.82,
            0.45,
            0.18,
            0.70,
            false,
        );
        assert!(ok_audit.conflict_prob < 0.25 && ok_audit.repair_impulse_prob < 0.20);
        assert!(bad_audit.conflict_prob > 0.70 && bad_audit.repair_impulse_prob > 0.65);
    }
}
