// SPDX-License-Identifier: GPL-3.0-only
//! Layer 1 基底节习惯网本体：参考 *Attention Is All You Need*（Vaswani et al., 2017）的
//! 纯 Rust 零重依赖 **2,630 参数因果多头自注意力 Micro-Transformer**。
//!
//! 架构忠实对齐论文核心机制并压缩到 CPU 微秒级预算：
//! - **脱敏逐轮序列输入**（最近 `T <= 8` 条消息，每条 `TURN_TOKEN_DIM = 12` 维结构特征，绝不含原文与 QQ 号）；
//! - **正弦位置编码（Sinusoidal Positional Encoding，§3.5）**：零额外参数，外推任意 `1..=8` 步长；
//! - **因果多头缩放点积自注意力（Causal Multi-Head Scaled Dot-Product Attention，§3.2）**：
//!   `d_model = 16`，`H = 4` 头，`d_k = d_v = 4`，$\text{softmax}(QK^\top / \sqrt{d_k} + M_{\text{causal}})V$；
//! - **残差连接 + 层归一化（Add & LayerNorm，§3.1）**；
//! - **逐位置前馈网络（Position-wise FFN，`16 -> 32 -> 16`，SiLU，§3.3）+ Add & LayerNorm**；
//! - **全局情境融合头（`[z_{T-1}(16) || global_dense(16)] -> 6`）**；
//! - **训练与安全**：完整解析反向传播（带有限差分梯度核验）、Warmup + Cosine 学习率调度（§5.3）、
//!   Label Smoothing（§5.4）、AdamW、负反馈目标纠偏、训练集 OOD 半径 + 独立校准集温度校准、
//!   FNV-1a 校验和与 NaN/Inf fail-closed，以及「赢过规则才接管」热插拔门禁。

use serde::{Deserialize, Serialize};
use yunxi_contracts::identity::RelationshipStore;

use super::action::ReactKind;
use super::habit::{
    AuditSampler, CalibratedRuleHabit, ConsequenceLevel, DistillationFeedback, DistillationSource,
    HABIT_ACTION_COUNT, HABIT_FEATURE_DIM, HabitAction, HabitFeatures, HabitOutput, HabitPolicy,
    MAX_TURN_SEQ, SelfDistillationSample, TURN_TOKEN_DIM,
};
use super::scheduler::SpaceRuntimeState;
use super::self_state::GlobalSelfState;

pub const HABIT_NET_SCHEMA_VERSION: u32 = 2;
pub const D_MODEL: usize = 16;
pub const NUM_HEADS: usize = 4;
pub const D_HEAD: usize = D_MODEL / NUM_HEADS; // 4
pub const D_FF: usize = 32;
pub const FUSION_DIM: usize = D_MODEL + HABIT_FEATURE_DIM; // 32
const LN_EPS: f64 = 1e-5;

/// 208 (in_proj) + 816 (q/k/v) + 272 (o) + 32 (ln1) + 1072 (ffn) + 32 (ln2) + 198 (head) = 2,630
pub const HABIT_NET_PARAM_COUNT: usize = (D_MODEL * TURN_TOKEN_DIM + D_MODEL)
    + 3 * (D_MODEL * D_MODEL + D_MODEL)
    + (D_MODEL * D_MODEL + D_MODEL)
    + (2 * D_MODEL)
    + (D_FF * D_MODEL + D_FF + D_MODEL * D_FF + D_MODEL)
    + (2 * D_MODEL)
    + (HABIT_ACTION_COUNT * FUSION_DIM + HABIT_ACTION_COUNT);

/// 可序列化的 2,630 参数因果多头自注意力习惯网权重包。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitNetWeights {
    pub schema_version: u32,
    pub model_version: u64,
    pub feature_mean: [f64; HABIT_FEATURE_DIM],
    pub feature_std: [f64; HABIT_FEATURE_DIM],
    pub in_dist_radius_sq: f64,
    pub temperature: f64,
    // Input projection: TURN_TOKEN_DIM (12) -> D_MODEL (16)
    pub w_in: Vec<f64>,
    pub b_in: Vec<f64>,
    // Multi-Head Self-Attention projections: D_MODEL -> D_MODEL
    pub w_q: Vec<f64>,
    pub b_q: Vec<f64>,
    pub w_k: Vec<f64>,
    pub b_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub b_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub b_o: Vec<f64>,
    // Add & LayerNorm 1
    pub ln1_gamma: Vec<f64>,
    pub ln1_beta: Vec<f64>,
    // Position-wise FFN: D_MODEL (16) -> D_FF (32) -> D_MODEL (16)
    pub w_ff1: Vec<f64>,
    pub b_ff1: Vec<f64>,
    pub w_ff2: Vec<f64>,
    pub b_ff2: Vec<f64>,
    // Add & LayerNorm 2
    pub ln2_gamma: Vec<f64>,
    pub ln2_beta: Vec<f64>,
    // Action classification head: FUSION_DIM (32) -> HABIT_ACTION_COUNT (6)
    pub w_head: Vec<f64>,
    pub b_head: Vec<f64>,
    pub checksum: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HabitNetError {
    UnsupportedSchema { found: u32, expected: u32 },
    InvalidDimensions,
    NonFiniteWeightOrStat,
    ChecksumMismatch { expected: u64, found: u64 },
}

impl std::fmt::Display for HabitNetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchema { found, expected } => {
                write!(f, "不支持的习惯网 schema 版本 {found}（期望 {expected}）")
            }
            Self::InvalidDimensions => write!(f, "习惯网权重维度不匹配"),
            Self::NonFiniteWeightOrStat => write!(f, "习惯网存在 NaN/Inf 或非法统计参数"),
            Self::ChecksumMismatch { expected, found } => {
                write!(
                    f,
                    "习惯网权重校验和不匹配（期望 {expected:#x}，实际 {found:#x}）"
                )
            }
        }
    }
}

impl std::error::Error for HabitNetError {}

impl HabitNetWeights {
    pub fn param_count(&self) -> usize {
        self.all_param_slices().iter().map(|s| s.len()).sum()
    }

    fn all_param_slices(&self) -> [&[f64]; 20] {
        [
            &self.w_in,
            &self.b_in,
            &self.w_q,
            &self.b_q,
            &self.w_k,
            &self.b_k,
            &self.w_v,
            &self.b_v,
            &self.w_o,
            &self.b_o,
            &self.ln1_gamma,
            &self.ln1_beta,
            &self.w_ff1,
            &self.b_ff1,
            &self.w_ff2,
            &self.b_ff2,
            &self.ln2_gamma,
            &self.ln2_beta,
            &self.w_head,
            &self.b_head,
        ]
    }

    pub fn compute_checksum(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed(&self.schema_version.to_le_bytes());
        feed(&self.model_version.to_le_bytes());
        feed(&self.in_dist_radius_sq.to_bits().to_le_bytes());
        feed(&self.temperature.to_bits().to_le_bytes());
        for &v in &self.feature_mean {
            feed(&v.to_bits().to_le_bytes());
        }
        for &v in &self.feature_std {
            feed(&v.to_bits().to_le_bytes());
        }
        for slice in self.all_param_slices() {
            for &v in slice {
                feed(&v.to_bits().to_le_bytes());
            }
        }
        h
    }

    pub fn seal_checksum(&mut self) {
        self.checksum = self.compute_checksum();
    }

    pub fn validate(&self) -> Result<(), HabitNetError> {
        if self.schema_version != HABIT_NET_SCHEMA_VERSION {
            return Err(HabitNetError::UnsupportedSchema {
                found: self.schema_version,
                expected: HABIT_NET_SCHEMA_VERSION,
            });
        }
        let dims_ok = self.w_in.len() == D_MODEL * TURN_TOKEN_DIM
            && self.b_in.len() == D_MODEL
            && self.w_q.len() == D_MODEL * D_MODEL
            && self.b_q.len() == D_MODEL
            && self.w_k.len() == D_MODEL * D_MODEL
            && self.b_k.len() == D_MODEL
            && self.w_v.len() == D_MODEL * D_MODEL
            && self.b_v.len() == D_MODEL
            && self.w_o.len() == D_MODEL * D_MODEL
            && self.b_o.len() == D_MODEL
            && self.ln1_gamma.len() == D_MODEL
            && self.ln1_beta.len() == D_MODEL
            && self.w_ff1.len() == D_FF * D_MODEL
            && self.b_ff1.len() == D_FF
            && self.w_ff2.len() == D_MODEL * D_FF
            && self.b_ff2.len() == D_MODEL
            && self.ln2_gamma.len() == D_MODEL
            && self.ln2_beta.len() == D_MODEL
            && self.w_head.len() == HABIT_ACTION_COUNT * FUSION_DIM
            && self.b_head.len() == HABIT_ACTION_COUNT;
        if !dims_ok {
            return Err(HabitNetError::InvalidDimensions);
        }
        let stats_ok = self.in_dist_radius_sq.is_finite()
            && self.in_dist_radius_sq > 0.0
            && self.temperature.is_finite()
            && self.temperature > 0.0
            && self.feature_mean.iter().all(|v| v.is_finite())
            && self.feature_std.iter().all(|v| v.is_finite() && *v > 0.0);
        let weights_ok = self
            .all_param_slices()
            .iter()
            .all(|s| s.iter().all(|v| v.is_finite()));
        if !stats_ok || !weights_ok {
            return Err(HabitNetError::NonFiniteWeightOrStat);
        }
        let expected = self.compute_checksum();
        if self.checksum != expected {
            return Err(HabitNetError::ChecksumMismatch {
                expected,
                found: self.checksum,
            });
        }
        Ok(())
    }
}

/// *Attention Is All You Need*（§3.5）正弦位置编码。
pub fn sinusoidal_pe(pos: usize) -> [f64; D_MODEL] {
    let mut pe = [0.0f64; D_MODEL];
    for i in 0..(D_MODEL / 2) {
        let exponent = (2 * i) as f64 / (D_MODEL as f64);
        let angle = (pos as f64) / 10_000.0_f64.powf(exponent);
        pe[2 * i] = angle.sin();
        pe[2 * i + 1] = angle.cos();
    }
    pe
}

/// 当调用方只传入 16 维全局向量而未附带逐轮序列时，兼容构造单步序列 token。
pub fn fallback_sequence_from_dense(d: &[f32; HABIT_FEATURE_DIM]) -> Vec<[f32; TURN_TOKEN_DIM]> {
    vec![[
        0.0,   // is_self
        1.0,   // is_unread
        0.0,   // same_speaker_as_prev
        1.0,   // speaker_is_last_actor
        d[15], // char scale proxy
        d[4],  // has_question
        d[6],  // has_affinity
        d[7],  // is_filler
        d[8],  // is_cheer
        d[9],  // is_dangling
        0.1,   // recent
        1.0,   // position_ratio
    ]]
}

/// 单次前向推理缓存（同时服务于精确解析反向传播与可解释注意力权重输出）。
struct ForwardCache {
    seq_len: usize,
    tokens: Vec<[f64; TURN_TOKEN_DIM]>,
    x_in: Vec<[f64; D_MODEL]>,
    q: Vec<[f64; D_MODEL]>,
    k: Vec<[f64; D_MODEL]>,
    v: Vec<[f64; D_MODEL]>,
    /// `[head][t][s]`（因果遮罩：`s > t` 恒为 0）。
    attn_probs: Vec<Vec<Vec<f64>>>,
    attn_concat: Vec<[f64; D_MODEL]>,
    ln1_xhat: Vec<[f64; D_MODEL]>,
    ln1_inv_std: Vec<f64>,
    y: Vec<[f64; D_MODEL]>,
    ff_pre: Vec<[f64; D_FF]>,
    ff_act: Vec<[f64; D_FF]>,
    ln2_xhat: Vec<[f64; D_MODEL]>,
    ln2_inv_std: Vec<f64>,
    fusion: [f64; FUSION_DIM],
    raw_logits: [f64; HABIT_ACTION_COUNT],
}

fn forward_with_cache(
    w: &HabitNetWeights,
    tokens: &[[f64; TURN_TOKEN_DIM]],
    global_z: &[f64; HABIT_FEATURE_DIM],
) -> ForwardCache {
    let seq_len = tokens.len().clamp(1, MAX_TURN_SEQ);
    let tokens_slice = &tokens[tokens.len().saturating_sub(seq_len)..];

    // 1. Input Projection + Sinusoidal Positional Encoding (§3.5)
    let mut x_in = vec![[0.0f64; D_MODEL]; seq_len];
    for (t, tok) in tokens_slice.iter().enumerate() {
        let pe = sinusoidal_pe(t);
        for (i, out_v) in x_in[t].iter_mut().enumerate() {
            let mut acc = w.b_in[i];
            let row = i * TURN_TOKEN_DIM;
            for (j, &tv) in tok.iter().enumerate() {
                acc += w.w_in[row + j] * tv;
            }
            *out_v = acc + pe[i];
        }
    }

    // 2. Q, K, V linear projections (§3.2.2)
    let mut q = vec![[0.0f64; D_MODEL]; seq_len];
    let mut k = vec![[0.0f64; D_MODEL]; seq_len];
    let mut v = vec![[0.0f64; D_MODEL]; seq_len];
    for t in 0..seq_len {
        q[t] = linear_16(&x_in[t], &w.w_q, &w.b_q);
        k[t] = linear_16(&x_in[t], &w.w_k, &w.b_k);
        v[t] = linear_16(&x_in[t], &w.w_v, &w.b_v);
    }

    // 3. Causal Multi-Head Scaled Dot-Product Attention (§3.2.1 & §3.2.2)
    let scale = 1.0 / (D_HEAD as f64).sqrt();
    let mut attn_probs = vec![vec![vec![0.0f64; seq_len]; seq_len]; NUM_HEADS];
    let mut attn_concat = vec![[0.0f64; D_MODEL]; seq_len];
    for (h, head_probs) in attn_probs.iter_mut().enumerate() {
        let off = h * D_HEAD;
        for (t, row_probs) in head_probs.iter_mut().enumerate() {
            let attend_end = t + 1; // 严格因果遮罩：步 t 只能看 0..=t
            let mut max_score = f64::NEG_INFINITY;
            let mut scores = [0.0f64; MAX_TURN_SEQ];
            for (s, sc_out) in scores.iter_mut().enumerate().take(attend_end) {
                let mut dot = 0.0;
                for d in 0..D_HEAD {
                    dot += q[t][off + d] * k[s][off + d];
                }
                let sc = dot * scale;
                *sc_out = sc;
                if sc > max_score {
                    max_score = sc;
                }
            }
            let mut sum_e = 0.0;
            for (s, &sc) in scores.iter().enumerate().take(attend_end) {
                let e = (sc - max_score).exp();
                row_probs[s] = e;
                sum_e += e;
            }
            let inv_sum = 1.0 / sum_e.max(1e-12);
            for (s, p) in row_probs.iter_mut().enumerate().take(attend_end) {
                *p *= inv_sum;
                let a = *p;
                for d in 0..D_HEAD {
                    attn_concat[t][off + d] += a * v[s][off + d];
                }
            }
        }
    }

    // 4. Output projection W_O + Residual + LayerNorm 1 (§3.1)
    let mut ln1_xhat = vec![[0.0f64; D_MODEL]; seq_len];
    let mut ln1_inv_std = vec![0.0f64; seq_len];
    let mut y = vec![[0.0f64; D_MODEL]; seq_len];
    for t in 0..seq_len {
        let proj = linear_16(&attn_concat[t], &w.w_o, &w.b_o);
        let mut res = [0.0f64; D_MODEL];
        for i in 0..D_MODEL {
            res[i] = x_in[t][i] + proj[i];
        }
        let (out, xhat, inv_std) = layer_norm_16(&res, &w.ln1_gamma, &w.ln1_beta);
        y[t] = out;
        ln1_xhat[t] = xhat;
        ln1_inv_std[t] = inv_std;
    }

    // 5. Position-wise FFN (16 -> 32 -> 16, SiLU) + Residual + LayerNorm 2 (§3.3)
    let mut ff_pre = vec![[0.0f64; D_FF]; seq_len];
    let mut ff_act = vec![[0.0f64; D_FF]; seq_len];
    let mut ln2_xhat = vec![[0.0f64; D_MODEL]; seq_len];
    let mut ln2_inv_std = vec![0.0f64; seq_len];
    let mut z_last = [0.0f64; D_MODEL];
    for t in 0..seq_len {
        for i in 0..D_FF {
            let mut acc = w.b_ff1[i];
            let row = i * D_MODEL;
            for (j, &yv) in y[t].iter().enumerate() {
                acc += w.w_ff1[row + j] * yv;
            }
            ff_pre[t][i] = acc;
            ff_act[t][i] = silu(acc);
        }
        let mut ff_out = [0.0f64; D_MODEL];
        for (i, out_v) in ff_out.iter_mut().enumerate() {
            let mut acc = w.b_ff2[i];
            let row = i * D_FF;
            for (j, &av) in ff_act[t].iter().enumerate() {
                acc += w.w_ff2[row + j] * av;
            }
            *out_v = acc + y[t][i];
        }
        let (out, xhat, inv_std) = layer_norm_16(&ff_out, &w.ln2_gamma, &w.ln2_beta);
        ln2_xhat[t] = xhat;
        ln2_inv_std[t] = inv_std;
        if t == seq_len - 1 {
            z_last = out;
        }
    }

    // 6. Fuse attended final turn representation z_{T-1} (16) with global context (16) -> 6 logits
    let mut fusion = [0.0f64; FUSION_DIM];
    fusion[..D_MODEL].copy_from_slice(&z_last);
    fusion[D_MODEL..].copy_from_slice(global_z);
    let mut raw_logits = [0.0f64; HABIT_ACTION_COUNT];
    for (i, out_v) in raw_logits.iter_mut().enumerate() {
        let mut acc = w.b_head[i];
        let row = i * FUSION_DIM;
        for (j, &fv) in fusion.iter().enumerate() {
            acc += w.w_head[row + j] * fv;
        }
        *out_v = acc;
    }

    ForwardCache {
        seq_len,
        tokens: tokens_slice.to_vec(),
        x_in,
        q,
        k,
        v,
        attn_probs,
        attn_concat,
        ln1_xhat,
        ln1_inv_std,
        y,
        ff_pre,
        ff_act,
        ln2_xhat,
        ln2_inv_std,
        fusion,
        raw_logits,
    }
}

/// 纯 Rust 2,630 参数因果多头自注意力基底节习惯网（CPU 亚毫秒级推理）。
#[derive(Clone, Debug)]
pub struct NeuralHabitNet {
    weights: HabitNetWeights,
    affinity_cues: Vec<String>,
}

impl NeuralHabitNet {
    pub fn from_weights(weights: HabitNetWeights) -> Result<Self, HabitNetError> {
        weights.validate()?;
        Ok(Self {
            weights,
            affinity_cues: CalibratedRuleHabit::default().affinity_cues,
        })
    }

    pub fn weights(&self) -> &HabitNetWeights {
        &self.weights
    }

    pub fn param_count(&self) -> usize {
        self.weights.param_count()
    }

    /// 完整序列因果多头自注意力推理，返回 `(校准后 logits, OOD 熟悉度, 最后一步在各历史轮上的平均注意力权重)`。
    pub fn infer_sequence(
        &self,
        turn_sequence: &[[f32; TURN_TOKEN_DIM]],
        dense: &[f32; HABIT_FEATURE_DIM],
    ) -> Option<([f64; HABIT_ACTION_COUNT], f64, Vec<f64>)> {
        let mut global_z = [0.0f64; HABIT_FEATURE_DIM];
        let mut dist_sq = 0.0f64;
        for j in 0..HABIT_FEATURE_DIM {
            let raw = f64::from(dense[j]);
            if !raw.is_finite() {
                return None;
            }
            let z = (raw - self.weights.feature_mean[j]) / self.weights.feature_std[j];
            global_z[j] = z.clamp(-8.0, 8.0);
            dist_sq += z * z;
        }
        let mean_dist_sq = dist_sq / (HABIT_FEATURE_DIM as f64);
        let ratio = (mean_dist_sq / self.weights.in_dist_radius_sq).max(0.0);
        let excess = (ratio - 1.0).max(0.0);
        let ood_familiarity = (-0.65 * excess).exp().clamp(0.0, 1.0);

        let fallback;
        let seq_f32 = if turn_sequence.is_empty() {
            fallback = fallback_sequence_from_dense(dense);
            fallback.as_slice()
        } else {
            turn_sequence
        };
        let keep = seq_f32.len().min(MAX_TURN_SEQ);
        let mut tokens = Vec::with_capacity(keep);
        for row in &seq_f32[seq_f32.len() - keep..] {
            let mut arr = [0.0f64; TURN_TOKEN_DIM];
            for (j, &rv) in row.iter().enumerate() {
                let fv = f64::from(rv);
                if !fv.is_finite() {
                    return None;
                }
                arr[j] = fv.clamp(-8.0, 8.0);
            }
            tokens.push(arr);
        }

        let cache = forward_with_cache(&self.weights, &tokens, &global_z);
        let mut logits = [0.0f64; HABIT_ACTION_COUNT];
        for (i, out_v) in logits.iter_mut().enumerate() {
            let scaled = cache.raw_logits[i] / self.weights.temperature;
            if !scaled.is_finite() {
                return None;
            }
            *out_v = scaled;
        }

        // 最后一步对 0..seq_len 的 4 头平均注意力权重，可用于可解释审计。
        let last_t = cache.seq_len - 1;
        let mut avg_attn = vec![0.0f64; cache.seq_len];
        for head_probs in &cache.attn_probs {
            for (dst, &p) in avg_attn.iter_mut().zip(&head_probs[last_t]) {
                *dst += p / (NUM_HEADS as f64);
            }
        }
        Some((logits, ood_familiarity, avg_attn))
    }

    /// 兼容旧接口：基于 16 维稠密向量做单步推理。
    pub fn infer_dense(
        &self,
        dense: &[f32; HABIT_FEATURE_DIM],
    ) -> Option<([f64; HABIT_ACTION_COUNT], f64)> {
        let (logits, fam, _) = self.infer_sequence(&[], dense)?;
        Some((logits, fam))
    }
}

impl HabitPolicy for NeuralHabitNet {
    fn affinity_cues(&self) -> &[String] {
        &self.affinity_cues
    }

    fn evaluate(
        &self,
        f: &HabitFeatures,
        _space_state: &SpaceRuntimeState,
        _self_state: &GlobalSelfState,
        _relationships: &RelationshipStore,
        _now_ms: i64,
    ) -> HabitOutput {
        if f.unread_count == 0 {
            return HabitOutput::from_logits(
                [5.0, -2.0, -3.0, -3.0, -4.0, -3.0],
                1.0,
                Some(ConsequenceLevel::None),
                "神经习惯网：无未读消息，保持沉默",
            );
        }
        let Some((logits, ood_fam, _attn)) = self.infer_sequence(&f.turn_sequence, &f.dense_vector)
        else {
            return HabitOutput::from_logits(
                [0.0; HABIT_ACTION_COUNT],
                0.0,
                Some(ConsequenceLevel::Medium),
                "神经习惯网输入异常，fail-closed 交深思",
            );
        };
        let familiarity = ood_fam.min(f.estimate_familiarity());
        let mut out = HabitOutput::from_logits(
            logits,
            familiarity,
            None,
            format!(
                "因果自注意力习惯网 v{} 推理（seq={}, 熟悉度={familiarity:.2}）",
                self.weights.model_version,
                f.turn_sequence.len().max(1)
            ),
        );
        let (top, _) = out.top_action();
        if top == HabitAction::WaitMore {
            out.wait_ms = 8_000;
        }
        if top == HabitAction::React && f.window_has_reactable_cheer {
            out.react_detail = Some((ReactKind::Sticker, "鼓掌开心".into()));
            out.cue_tag = Some("cheer".into());
        }
        out
    }
}

// ============================================================================
// 自蒸馏训练器（解析反向传播 + Warmup/Cosine LR + AdamW + 门禁）
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitTrainConfig {
    pub seed: u64,
    pub model_version: u64,
    pub epochs: usize,
    pub batch_size: usize,
    pub learning_rate: f64,
    pub weight_decay: f64,
    pub train_split_ratio: f64,
}

impl Default for HabitTrainConfig {
    fn default() -> Self {
        Self {
            seed: 2026_1218,
            model_version: 1,
            epochs: 110,
            batch_size: 32,
            learning_rate: 0.012,
            weight_decay: 1e-3,
            train_split_ratio: 0.75,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromotionGateConfig {
    pub min_validation_samples: usize,
    pub min_relative_brier_gain: f64,
    pub max_critical_miss_regression: f64,
}

impl Default for PromotionGateConfig {
    fn default() -> Self {
        Self {
            min_validation_samples: 20,
            min_relative_brier_gain: 0.05,
            max_critical_miss_regression: 0.01,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalMetrics {
    pub sample_count: usize,
    pub accuracy: f64,
    pub brier_score: f64,
    pub nll: f64,
    pub critical_miss_rate: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromotionVerdict {
    Promoted,
    ComparisonOnly,
    Rejected { reasons: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitTrainOutcome {
    pub param_count: usize,
    pub train_samples: usize,
    pub calibration_samples: usize,
    pub val_samples: usize,
    pub baseline_val: EvalMetrics,
    pub candidate_val: EvalMetrics,
    pub relative_brier_gain: f64,
    pub verdict: PromotionVerdict,
    pub weights: Option<HabitNetWeights>,
}

struct WeightedExample {
    tokens: Vec<[f64; TURN_TOKEN_DIM]>,
    global_z: [f64; HABIT_FEATURE_DIM],
    target_action: HabitAction,
    target_probs: [f64; HABIT_ACTION_COUNT],
    weight: f64,
    rule_probs: [f64; HABIT_ACTION_COUNT],
}

/// 将脱敏自蒸馏样本转换为带负反馈纠偏的监督目标（Label Smoothing §5.4 + 负反馈纠偏）。
pub fn target_from_sample(sample: &SelfDistillationSample) -> (HabitAction, f64, f64) {
    match sample.feedback {
        DistillationFeedback::PositiveReciprocal => (sample.layer2_action, 1.5, 0.03),
        DistillationFeedback::Pending => (sample.layer2_action, 1.0, 0.05),
        DistillationFeedback::ToldTooNoisy => {
            let corrected = match sample.layer2_action {
                HabitAction::NeedSpeakOrUnderstand
                | HabitAction::React
                | HabitAction::DomainTool => HabitAction::Silent,
                other => other,
            };
            (corrected, 2.2, 0.02)
        }
        DistillationFeedback::OwnerCorrected => {
            let corrected = match sample.layer2_action {
                HabitAction::NeedSpeakOrUnderstand => HabitAction::Silent,
                HabitAction::React | HabitAction::WaitMore | HabitAction::DomainTool => {
                    HabitAction::NeedSpeakOrUnderstand
                }
                other => other,
            };
            (corrected, 2.2, 0.02)
        }
        DistillationFeedback::ReceiptFailed => (HabitAction::Silent, 1.6, 0.04),
    }
}

/// 按时间冻结后核对完整分组。缺失来源、跨分组重复或越界反馈都不能用于验收。
fn separated(earlier: &[&SelfDistillationSample], later: &[&SelfDistillationSample]) -> bool {
    use std::collections::HashSet;
    let Some(start) = later.first().map(|s| s.at_ms) else {
        return false;
    };
    let mut scenes = HashSet::new();
    let mut actors = HashSet::new();
    let mut rooms = HashSet::new();
    let mut ids = HashSet::new();
    let mut sequences = HashSet::new();
    let key = |s: &SelfDistillationSample| {
        s.turn_sequence
            .iter()
            .map(|row| row.map(|v| if v == 0. { 0 } else { v.to_bits() }))
            .collect::<Vec<_>>()
    };
    for sample in earlier {
        if sample.at_ms >= start || sample.feedback_at_ms.is_some_and(|t| t >= start) {
            return false;
        }
        scenes.insert(sample.scene_group);
        actors.insert(sample.participant_group);
        rooms.insert(sample.space_tag_hash);
        ids.insert(sample.sample_id);
        sequences.insert(key(sample));
    }
    later.iter().all(|sample| {
        !scenes.contains(&sample.scene_group)
            && !actors.contains(&sample.participant_group)
            && !rooms.contains(&sample.space_tag_hash)
            && !ids.contains(&sample.sample_id)
            && !sequences.contains(&key(sample))
    })
}

fn valid_group(samples: &[&SelfDistillationSample]) -> bool {
    let mut scenes: [std::collections::HashSet<u64>; HABIT_ACTION_COUNT] = Default::default();
    for s in samples {
        if s.scene_group.is_none()
            || s.participant_group.is_none()
            || s.turn_sequence.is_empty()
            || s.turn_sequence.len() > MAX_TURN_SEQ
            || !s
                .feature_vector
                .iter()
                .chain(s.turn_sequence.iter().flatten())
                .all(|x| x.is_finite())
            || s.feedback == DistillationFeedback::ReceiptFailed
            || s.feedback_at_ms.is_some_and(|at| at < s.at_ms)
        {
            return false;
        }
        scenes[target_from_sample(s).0.index()].insert(s.scene_group.unwrap());
    }
    scenes.into_iter().all(|group| group.len() >= 2)
}

pub struct HabitDistillTrainer;

impl HabitDistillTrainer {
    pub fn train_and_evaluate(
        samples: &[SelfDistillationSample],
        baseline_rule: &CalibratedRuleHabit,
        train_cfg: &HabitTrainConfig,
        gate_cfg: &PromotionGateConfig,
    ) -> HabitTrainOutcome {
        let mut ordered: Vec<&SelfDistillationSample> = samples.iter().collect();
        ordered.sort_by_key(|s| (s.at_ms, s.sample_id));

        let n = ordered.len();
        let split = ((n as f64) * train_cfg.train_split_ratio.clamp(0.5, 0.9)).floor() as usize;
        let split = split.clamp(1.min(n), n);
        let (development, val_raw) = ordered.split_at(split);
        let (train_raw, calibration_raw) = development.split_at(development.len() * 4 / 5);
        let isolated = valid_group(train_raw)
            && valid_group(calibration_raw)
            && valid_group(val_raw)
            && separated(train_raw, calibration_raw)
            && separated(development, val_raw);

        if !isolated || train_raw.len() < 8 || val_raw.len() < gate_cfg.min_validation_samples {
            let empty_metrics = EvalMetrics {
                sample_count: val_raw.len(),
                accuracy: 0.0,
                brier_score: 1.0,
                nll: 2.0,
                critical_miss_rate: 0.0,
            };
            return HabitTrainOutcome {
                param_count: HABIT_NET_PARAM_COUNT,
                train_samples: train_raw.len(),
                calibration_samples: calibration_raw.len(),
                val_samples: val_raw.len(),
                baseline_val: empty_metrics.clone(),
                candidate_val: empty_metrics,
                relative_brier_gain: 0.0,
                verdict: PromotionVerdict::Rejected {
                    reasons: vec![format!(
                        "分组隔离或样本覆盖不足（终测 {}，至少 {}），保留现有版本",
                        val_raw.len(),
                        gate_cfg.min_validation_samples
                    )],
                },
                weights: None,
            };
        }

        let (feature_mean, feature_std, in_dist_radius_sq) = fit_standardizer(train_raw);
        let train_examples: Vec<WeightedExample> = train_raw
            .iter()
            .map(|s| build_example(s, &feature_mean, &feature_std, baseline_rule))
            .collect();
        let calibration_examples: Vec<_> = calibration_raw
            .iter()
            .map(|s| build_example(s, &feature_mean, &feature_std, baseline_rule))
            .collect();
        let val_examples: Vec<WeightedExample> = val_raw
            .iter()
            .map(|s| build_example(s, &feature_mean, &feature_std, baseline_rule))
            .collect();

        let mut sampler = AuditSampler::new(train_cfg.seed);
        let mut weights = init_weights(
            train_cfg.model_version,
            feature_mean,
            feature_std,
            in_dist_radius_sq,
            &mut sampler,
        );
        train_adamw(&mut weights, &train_examples, train_cfg, &mut sampler);
        calibrate_temperature(&mut weights, &calibration_examples);
        weights.seal_checksum();

        let baseline_val = evaluate_baseline(&val_examples);
        let candidate_net = match NeuralHabitNet::from_weights(weights.clone()) {
            Ok(net) => net,
            Err(err) => {
                return HabitTrainOutcome {
                    param_count: HABIT_NET_PARAM_COUNT,
                    train_samples: train_examples.len(),
                    calibration_samples: calibration_raw.len(),
                    val_samples: val_examples.len(),
                    baseline_val: baseline_val.clone(),
                    candidate_val: baseline_val,
                    relative_brier_gain: 0.0,
                    verdict: PromotionVerdict::Rejected {
                        reasons: vec![format!("权重完整性核验失败：{err}")],
                    },
                    weights: None,
                };
            }
        };
        let candidate_val = evaluate_candidate(&candidate_net, val_raw, &val_examples);

        let relative_brier_gain = if baseline_val.brier_score > 1e-12 {
            (baseline_val.brier_score - candidate_val.brier_score) / baseline_val.brier_score
        } else {
            0.0
        };

        let mut reasons = Vec::new();
        if val_examples.len() < gate_cfg.min_validation_samples {
            reasons.push(format!(
                "留出样本 {} < {}",
                val_examples.len(),
                gate_cfg.min_validation_samples
            ));
        }
        if relative_brier_gain < gate_cfg.min_relative_brier_gain {
            reasons.push(format!(
                "Brier 相对改善 {:.2}% < 门槛 {:.2}%（base={:.4}, cand={:.4}）",
                relative_brier_gain * 100.0,
                gate_cfg.min_relative_brier_gain * 100.0,
                baseline_val.brier_score,
                candidate_val.brier_score
            ));
        }
        if candidate_val.nll >= baseline_val.nll {
            reasons.push(format!(
                "留出 NLL 未优于基线（base={:.4}, cand={:.4}）",
                baseline_val.nll, candidate_val.nll
            ));
        }
        if candidate_val.critical_miss_rate
            > baseline_val.critical_miss_rate + gate_cfg.max_critical_miss_regression
        {
            reasons.push(format!(
                "关键漏答率恶化（base={:.3}, cand={:.3}）",
                baseline_val.critical_miss_rate, candidate_val.critical_miss_rate
            ));
        }

        // 离线得分没有真实执行结果的独立验收，不能授权替换当前版本。
        let verdict = if reasons.is_empty() {
            PromotionVerdict::ComparisonOnly
        } else {
            PromotionVerdict::Rejected { reasons }
        };

        HabitTrainOutcome {
            param_count: HABIT_NET_PARAM_COUNT,
            train_samples: train_examples.len(),
            calibration_samples: calibration_raw.len(),
            val_samples: val_examples.len(),
            baseline_val,
            candidate_val,
            relative_brier_gain,
            verdict,
            weights: Some(weights),
        }
    }
}

// ============================================================================
// 规则 / 神经热插拔混合策略（HybridHabitPolicy）
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HabitRolloutMode {
    RuleOnly,
    AssistUncertainOnly,
    NeuralPrimary,
}

#[derive(Clone, Debug)]
pub struct HybridHabitPolicy {
    pub rule: CalibratedRuleHabit,
    pub active_net: Option<NeuralHabitNet>,
    pub mode: HabitRolloutMode,
    pub rule_uncertainty_handoff_entropy: f64,
}

impl Default for HybridHabitPolicy {
    fn default() -> Self {
        Self {
            rule: CalibratedRuleHabit::default(),
            active_net: None,
            mode: HabitRolloutMode::RuleOnly,
            rule_uncertainty_handoff_entropy: 0.55,
        }
    }
}

impl HybridHabitPolicy {
    pub fn promote_if_passed(
        &mut self,
        outcome: &HabitTrainOutcome,
        target_mode: HabitRolloutMode,
    ) -> Result<bool, HabitNetError> {
        if outcome.verdict != PromotionVerdict::Promoted {
            return Ok(false);
        }
        let Some(weights) = &outcome.weights else {
            return Ok(false);
        };
        let net = NeuralHabitNet::from_weights(weights.clone())?;
        self.active_net = Some(net);
        self.mode = target_mode;
        Ok(true)
    }

    pub fn rollback_to_rules(&mut self) {
        self.active_net = None;
        self.mode = HabitRolloutMode::RuleOnly;
    }

    pub fn is_neural_active(&self) -> bool {
        self.active_net.is_some() && self.mode != HabitRolloutMode::RuleOnly
    }
}

impl HabitPolicy for HybridHabitPolicy {
    fn affinity_cues(&self) -> &[String] {
        self.rule.affinity_cues()
    }

    fn evaluate(
        &self,
        features: &HabitFeatures,
        space_state: &SpaceRuntimeState,
        self_state: &GlobalSelfState,
        relationships: &RelationshipStore,
        now_ms: i64,
    ) -> HabitOutput {
        match (self.mode, &self.active_net) {
            (HabitRolloutMode::NeuralPrimary, Some(net)) => {
                net.evaluate(features, space_state, self_state, relationships, now_ms)
            }
            (HabitRolloutMode::AssistUncertainOnly, Some(net)) => {
                let rule_out =
                    self.rule
                        .evaluate(features, space_state, self_state, relationships, now_ms);
                if rule_out.normalized_entropy() >= self.rule_uncertainty_handoff_entropy {
                    net.evaluate(features, space_state, self_state, relationships, now_ms)
                } else {
                    rule_out
                }
            }
            _ => self
                .rule
                .evaluate(features, space_state, self_state, relationships, now_ms),
        }
    }
}

// ============================================================================
// 解析反向传播 + AdamW + Warmup/Cosine 调度 + 校准评估
// ============================================================================

struct TransformerGrads {
    w_in: Vec<f64>,
    b_in: Vec<f64>,
    w_q: Vec<f64>,
    b_q: Vec<f64>,
    w_k: Vec<f64>,
    b_k: Vec<f64>,
    w_v: Vec<f64>,
    b_v: Vec<f64>,
    w_o: Vec<f64>,
    b_o: Vec<f64>,
    ln1_gamma: Vec<f64>,
    ln1_beta: Vec<f64>,
    w_ff1: Vec<f64>,
    b_ff1: Vec<f64>,
    w_ff2: Vec<f64>,
    b_ff2: Vec<f64>,
    ln2_gamma: Vec<f64>,
    ln2_beta: Vec<f64>,
    w_head: Vec<f64>,
    b_head: Vec<f64>,
}

impl TransformerGrads {
    fn zeros() -> Self {
        Self {
            w_in: vec![0.0; D_MODEL * TURN_TOKEN_DIM],
            b_in: vec![0.0; D_MODEL],
            w_q: vec![0.0; D_MODEL * D_MODEL],
            b_q: vec![0.0; D_MODEL],
            w_k: vec![0.0; D_MODEL * D_MODEL],
            b_k: vec![0.0; D_MODEL],
            w_v: vec![0.0; D_MODEL * D_MODEL],
            b_v: vec![0.0; D_MODEL],
            w_o: vec![0.0; D_MODEL * D_MODEL],
            b_o: vec![0.0; D_MODEL],
            ln1_gamma: vec![0.0; D_MODEL],
            ln1_beta: vec![0.0; D_MODEL],
            w_ff1: vec![0.0; D_FF * D_MODEL],
            b_ff1: vec![0.0; D_FF],
            w_ff2: vec![0.0; D_MODEL * D_FF],
            b_ff2: vec![0.0; D_MODEL],
            ln2_gamma: vec![0.0; D_MODEL],
            ln2_beta: vec![0.0; D_MODEL],
            w_head: vec![0.0; HABIT_ACTION_COUNT * FUSION_DIM],
            b_head: vec![0.0; HABIT_ACTION_COUNT],
        }
    }

    fn all_mut(&mut self) -> [&mut [f64]; 20] {
        [
            &mut self.w_in,
            &mut self.b_in,
            &mut self.w_q,
            &mut self.b_q,
            &mut self.w_k,
            &mut self.b_k,
            &mut self.w_v,
            &mut self.b_v,
            &mut self.w_o,
            &mut self.b_o,
            &mut self.ln1_gamma,
            &mut self.ln1_beta,
            &mut self.w_ff1,
            &mut self.b_ff1,
            &mut self.w_ff2,
            &mut self.b_ff2,
            &mut self.ln2_gamma,
            &mut self.ln2_beta,
            &mut self.w_head,
            &mut self.b_head,
        ]
    }
}

/// 单样本精确解析反向传播（覆盖 Head、LN2、FFN、LN1、W_O、因果多头注意力、Q/K/V、输入投影）。
fn backward_example(w: &HabitNetWeights, ex: &WeightedExample, g: &mut TransformerGrads) {
    let cache = forward_with_cache(w, &ex.tokens, &ex.global_z);
    let probs = softmax_arr(cache.raw_logits);
    let seq_len = cache.seq_len;
    let last_t = seq_len - 1;

    // 1. Head gradient
    let mut d_logits = [0.0f64; HABIT_ACTION_COUNT];
    for i in 0..HABIT_ACTION_COUNT {
        d_logits[i] = ex.weight * (probs[i] - ex.target_probs[i]);
        g.b_head[i] += d_logits[i];
    }
    let mut d_z_last = [0.0f64; D_MODEL];
    for (i, &dl) in d_logits.iter().enumerate() {
        let row = i * FUSION_DIM;
        for (j, &fv) in cache.fusion.iter().enumerate() {
            g.w_head[row + j] += dl * fv;
        }
        for (j, dz) in d_z_last.iter_mut().enumerate() {
            *dz += dl * w.w_head[row + j];
        }
    }

    // 2. LN2 + Residual + FFN（仅最后一步 z_{T-1} 进入分类头，故只有 t = last_t 有非零 d_z）
    let mut d_y = vec![[0.0f64; D_MODEL]; seq_len];
    {
        let d_ff_res = layer_norm_16_backward(
            &d_z_last,
            &cache.ln2_xhat[last_t],
            cache.ln2_inv_std[last_t],
            &w.ln2_gamma,
            &mut g.ln2_gamma,
            &mut g.ln2_beta,
        );
        // Residual branch: ff_out_res = y[last_t] + ff2(act)
        for i in 0..D_MODEL {
            d_y[last_t][i] += d_ff_res[i];
            g.b_ff2[i] += d_ff_res[i];
        }
        let mut d_ff_act = [0.0f64; D_FF];
        for (i, &df) in d_ff_res.iter().enumerate() {
            let row = i * D_FF;
            for (j, d_act) in d_ff_act.iter_mut().enumerate() {
                g.w_ff2[row + j] += df * cache.ff_act[last_t][j];
                *d_act += df * w.w_ff2[row + j];
            }
        }
        for (j, &d_act) in d_ff_act.iter().enumerate() {
            let pre = cache.ff_pre[last_t][j];
            let s = sigmoid(pre);
            let dsilu = s * (1.0 + pre * (1.0 - s));
            let d_pre = d_act * dsilu;
            g.b_ff1[j] += d_pre;
            let row = j * D_MODEL;
            for (k, &yv) in cache.y[last_t].iter().enumerate() {
                g.w_ff1[row + k] += d_pre * yv;
                d_y[last_t][k] += d_pre * w.w_ff1[row + k];
            }
        }
    }

    // 3. LN1 + Residual + W_O（同理仅 t = last_t 的 d_y 非零，但注意力把梯度反传到全部历史步 s <= last_t！）
    let mut d_x_in = vec![[0.0f64; D_MODEL]; seq_len];
    let mut d_attn_concat = vec![[0.0f64; D_MODEL]; seq_len];
    for t in 0..seq_len {
        if d_y[t].iter().all(|&v| v == 0.0) {
            continue;
        }
        let d_res1 = layer_norm_16_backward(
            &d_y[t],
            &cache.ln1_xhat[t],
            cache.ln1_inv_std[t],
            &w.ln1_gamma,
            &mut g.ln1_gamma,
            &mut g.ln1_beta,
        );
        for i in 0..D_MODEL {
            d_x_in[t][i] += d_res1[i];
            g.b_o[i] += d_res1[i];
        }
        for (i, &dr) in d_res1.iter().enumerate() {
            let row = i * D_MODEL;
            for (j, d_ac) in d_attn_concat[t].iter_mut().enumerate() {
                g.w_o[row + j] += dr * cache.attn_concat[t][j];
                *d_ac += dr * w.w_o[row + j];
            }
        }
    }

    // 4. Causal Multi-Head Scaled Dot-Product Attention backward (§3.2.1 & §3.2.2)
    let scale = 1.0 / (D_HEAD as f64).sqrt();
    let mut d_q = vec![[0.0f64; D_MODEL]; seq_len];
    let mut d_k = vec![[0.0f64; D_MODEL]; seq_len];
    let mut d_v = vec![[0.0f64; D_MODEL]; seq_len];
    for h in 0..NUM_HEADS {
        let off = h * D_HEAD;
        for t in 0..seq_len {
            let da_slice = &d_attn_concat[t][off..off + D_HEAD];
            if da_slice.iter().all(|&v| v == 0.0) {
                continue;
            }
            let mut d_alpha = [0.0f64; MAX_TURN_SEQ];
            let mut dot_alpha_dalpha = 0.0;
            for s in 0..=t {
                let a = cache.attn_probs[h][t][s];
                let mut da_s = 0.0;
                for d in 0..D_HEAD {
                    da_s += da_slice[d] * cache.v[s][off + d];
                    d_v[s][off + d] += a * da_slice[d];
                }
                d_alpha[s] = da_s;
                dot_alpha_dalpha += a * da_s;
            }
            // Softmax Jacobian: d_score[s] = a[s] * (d_alpha[s] - sum_j a[j] d_alpha[j])
            for s in 0..=t {
                let a = cache.attn_probs[h][t][s];
                let d_score = a * (d_alpha[s] - dot_alpha_dalpha) * scale;
                for d in 0..D_HEAD {
                    d_q[t][off + d] += d_score * cache.k[s][off + d];
                    d_k[s][off + d] += d_score * cache.q[t][off + d];
                }
            }
        }
    }

    // 5. Q, K, V projections backward -> d_x_in (now non-zero across ALL historical turns 0..seq_len!)
    for t in 0..seq_len {
        linear_16_backward(
            &d_q[t],
            &cache.x_in[t],
            &w.w_q,
            &mut g.w_q,
            &mut g.b_q,
            &mut d_x_in[t],
        );
        linear_16_backward(
            &d_k[t],
            &cache.x_in[t],
            &w.w_k,
            &mut g.w_k,
            &mut g.b_k,
            &mut d_x_in[t],
        );
        linear_16_backward(
            &d_v[t],
            &cache.x_in[t],
            &w.w_v,
            &mut g.w_v,
            &mut g.b_v,
            &mut d_x_in[t],
        );
    }

    // 6. Input projection backward
    for (dx_row, tok_row) in d_x_in.iter().zip(&cache.tokens) {
        for (i, &dx) in dx_row.iter().enumerate() {
            g.b_in[i] += dx;
            let row = i * TURN_TOKEN_DIM;
            for (j, &tv) in tok_row.iter().enumerate() {
                g.w_in[row + j] += dx * tv;
            }
        }
    }
}

fn linear_16(x: &[f64; D_MODEL], w: &[f64], b: &[f64]) -> [f64; D_MODEL] {
    let mut out = [0.0f64; D_MODEL];
    for (i, out_v) in out.iter_mut().enumerate() {
        let mut acc = b[i];
        let row = i * D_MODEL;
        for (j, &xv) in x.iter().enumerate() {
            acc += w[row + j] * xv;
        }
        *out_v = acc;
    }
    out
}

fn linear_16_backward(
    d_out: &[f64; D_MODEL],
    x: &[f64; D_MODEL],
    w: &[f64],
    gw: &mut [f64],
    gb: &mut [f64],
    d_x: &mut [f64; D_MODEL],
) {
    for (i, &do_i) in d_out.iter().enumerate() {
        if do_i == 0.0 {
            continue;
        }
        gb[i] += do_i;
        let row = i * D_MODEL;
        for j in 0..D_MODEL {
            gw[row + j] += do_i * x[j];
            d_x[j] += do_i * w[row + j];
        }
    }
}

fn layer_norm_16(
    x: &[f64; D_MODEL],
    gamma: &[f64],
    beta: &[f64],
) -> ([f64; D_MODEL], [f64; D_MODEL], f64) {
    let mean = x.iter().sum::<f64>() / (D_MODEL as f64);
    let var = x.iter().map(|&v| (v - mean) * (v - mean)).sum::<f64>() / (D_MODEL as f64);
    let inv_std = 1.0 / (var + LN_EPS).sqrt();
    let mut xhat = [0.0f64; D_MODEL];
    let mut out = [0.0f64; D_MODEL];
    for i in 0..D_MODEL {
        xhat[i] = (x[i] - mean) * inv_std;
        out[i] = xhat[i] * gamma[i] + beta[i];
    }
    (out, xhat, inv_std)
}

fn layer_norm_16_backward(
    d_out: &[f64; D_MODEL],
    xhat: &[f64; D_MODEL],
    inv_std: f64,
    gamma: &[f64],
    g_gamma: &mut [f64],
    g_beta: &mut [f64],
) -> [f64; D_MODEL] {
    let mut d_xhat = [0.0f64; D_MODEL];
    let mut sum_dxhat = 0.0;
    let mut sum_dxhat_xhat = 0.0;
    for i in 0..D_MODEL {
        g_gamma[i] += d_out[i] * xhat[i];
        g_beta[i] += d_out[i];
        d_xhat[i] = d_out[i] * gamma[i];
        sum_dxhat += d_xhat[i];
        sum_dxhat_xhat += d_xhat[i] * xhat[i];
    }
    let inv_d = 1.0 / (D_MODEL as f64);
    let mut d_x = [0.0f64; D_MODEL];
    for i in 0..D_MODEL {
        d_x[i] = inv_std * (d_xhat[i] - inv_d * sum_dxhat - inv_d * xhat[i] * sum_dxhat_xhat);
    }
    d_x
}

fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

fn softmax_arr(logits: [f64; HABIT_ACTION_COUNT]) -> [f64; HABIT_ACTION_COUNT] {
    let max_v = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut exps = [0.0f64; HABIT_ACTION_COUNT];
    let mut sum = 0.0;
    for (i, &v) in logits.iter().enumerate() {
        let e = (v - max_v).exp();
        exps[i] = e;
        sum += e;
    }
    if sum <= 0.0 || !sum.is_finite() {
        return [1.0 / HABIT_ACTION_COUNT as f64; HABIT_ACTION_COUNT];
    }
    for e in &mut exps {
        *e /= sum;
    }
    exps
}

fn argmax_idx(probs: &[f64; HABIT_ACTION_COUNT]) -> usize {
    let mut best = 0;
    let mut best_p = probs[0];
    for (i, &p) in probs.iter().enumerate().skip(1) {
        if p > best_p {
            best_p = p;
            best = i;
        }
    }
    best
}

fn fit_standardizer(
    train_raw: &[&SelfDistillationSample],
) -> ([f64; HABIT_FEATURE_DIM], [f64; HABIT_FEATURE_DIM], f64) {
    let n = train_raw.len().max(1) as f64;
    let mut mean = [0.0f64; HABIT_FEATURE_DIM];
    for s in train_raw {
        for (j, m) in mean.iter_mut().enumerate() {
            *m += f64::from(s.feature_vector[j]);
        }
    }
    for m in &mut mean {
        *m /= n;
    }

    let mut var = [0.0f64; HABIT_FEATURE_DIM];
    for s in train_raw {
        for j in 0..HABIT_FEATURE_DIM {
            let d = f64::from(s.feature_vector[j]) - mean[j];
            var[j] += d * d;
        }
    }
    let mut std = [1.0f64; HABIT_FEATURE_DIM];
    for j in 0..HABIT_FEATURE_DIM {
        let s = (var[j] / n).sqrt();
        std[j] = if s > 1e-3 { s } else { 1.0 };
    }

    let mut dists: Vec<f64> = train_raw
        .iter()
        .map(|s| {
            let mut sum_sq = 0.0;
            for j in 0..HABIT_FEATURE_DIM {
                let z = (f64::from(s.feature_vector[j]) - mean[j]) / std[j];
                sum_sq += z * z;
            }
            sum_sq / (HABIT_FEATURE_DIM as f64)
        })
        .collect();
    dists.sort_by(f64::total_cmp);
    let p90_idx = ((dists.len() * 90).div_ceil(100)).saturating_sub(1);
    let radius_sq = dists.get(p90_idx).copied().unwrap_or(1.5).max(1.0);
    (mean, std, radius_sq)
}

fn build_example(
    sample: &SelfDistillationSample,
    mean: &[f64; HABIT_FEATURE_DIM],
    std: &[f64; HABIT_FEATURE_DIM],
    baseline_rule: &CalibratedRuleHabit,
) -> WeightedExample {
    let mut global_z = [0.0f64; HABIT_FEATURE_DIM];
    for j in 0..HABIT_FEATURE_DIM {
        global_z[j] = ((f64::from(sample.feature_vector[j]) - mean[j]) / std[j]).clamp(-8.0, 8.0);
    }
    let fallback;
    let seq = if sample.turn_sequence.is_empty() {
        fallback = fallback_sequence_from_dense(&sample.feature_vector);
        fallback.as_slice()
    } else {
        sample.turn_sequence.as_slice()
    };
    let keep = seq.len().min(MAX_TURN_SEQ);
    let tokens: Vec<[f64; TURN_TOKEN_DIM]> = seq[seq.len() - keep..]
        .iter()
        .map(|row| row.map(|v| f64::from(v).clamp(-8.0, 8.0)))
        .collect();

    let (target_action, weight, eps) = target_from_sample(sample);
    let mut target_probs = [eps / (HABIT_ACTION_COUNT as f64 - 1.0); HABIT_ACTION_COUNT];
    target_probs[target_action.index()] = 1.0 - eps;

    let rule_probs = sample
        .layer1_probs
        .unwrap_or_else(|| rule_probs_from_dense(&sample.feature_vector, baseline_rule));
    WeightedExample {
        tokens,
        global_z,
        target_action,
        target_probs,
        weight,
        rule_probs,
    }
}

fn rule_probs_from_dense(
    d: &[f32; HABIT_FEATURE_DIM],
    rule: &CalibratedRuleHabit,
) -> [f64; HABIT_ACTION_COUNT] {
    let has_q = d[4] > 0.5;
    let has_sub = d[5] > 0.5;
    let has_aff = d[6] > 0.5;
    let all_filler = d[7] > 0.5;
    let cheer = d[8] > 0.5;
    let dangling = d[9] > 0.5;
    let recent_self = d[10] > 0.5;
    let fam = f64::from(d[11]);
    let energy = f64::from(d[12]);
    let mood_shift = f64::from(d[13]);
    let focus_shift = f64::from(d[14]);

    let logits = if dangling {
        [-1.5, 4.6, -3.0, -2.5, -4.0, -1.8]
    } else if all_filler {
        [4.8, -2.0, -2.5, -3.0, -4.0, -2.8]
    } else if cheer && !has_q && !has_sub && fam >= 0.60 && energy >= 0.35 {
        [-1.2, -3.0, 4.2, -2.5, -4.0, -1.0]
    } else {
        let mut score = 0.20;
        if has_q {
            score += 0.25;
        }
        if has_sub {
            score += 0.12;
        }
        if has_aff {
            score += 0.25;
        }
        if recent_self {
            score += 0.22;
        }
        score += match fam {
            x if x >= 0.95 => 0.22,
            x if x >= 0.80 => 0.20,
            x if x >= 0.60 => 0.10,
            x if x >= 0.35 => 0.03,
            _ => -0.08,
        };
        let threshold = (rule.base_threshold + mood_shift + focus_shift).clamp(0.40, 0.92);
        let margin = score - threshold;
        if margin >= rule.uncertainty_half_band {
            [-1.0, -2.5, -1.8, -1.2, -3.5, 4.0]
        } else if margin <= -rule.uncertainty_half_band {
            [4.2, -2.2, -2.2, -2.4, -4.0, -1.4]
        } else {
            [0.45, -0.35, -0.25, -0.30, -1.20, 0.40]
        }
    };
    softmax_arr(logits)
}

fn init_weights(
    model_version: u64,
    feature_mean: [f64; HABIT_FEATURE_DIM],
    feature_std: [f64; HABIT_FEATURE_DIM],
    in_dist_radius_sq: f64,
    sampler: &mut AuditSampler,
) -> HabitNetWeights {
    let mut xavier = |len: usize, fan_in: usize, fan_out: usize| -> Vec<f64> {
        let limit = (6.0 / ((fan_in + fan_out) as f64)).sqrt() * 0.75;
        (0..len)
            .map(|_| (sampler.next_unit_f64() * 2.0 - 1.0) * limit)
            .collect()
    };
    let mut w = HabitNetWeights {
        schema_version: HABIT_NET_SCHEMA_VERSION,
        model_version,
        feature_mean,
        feature_std,
        in_dist_radius_sq,
        temperature: 1.0,
        w_in: xavier(D_MODEL * TURN_TOKEN_DIM, TURN_TOKEN_DIM, D_MODEL),
        b_in: vec![0.0; D_MODEL],
        w_q: xavier(D_MODEL * D_MODEL, D_MODEL, D_MODEL),
        b_q: vec![0.0; D_MODEL],
        w_k: xavier(D_MODEL * D_MODEL, D_MODEL, D_MODEL),
        b_k: vec![0.0; D_MODEL],
        w_v: xavier(D_MODEL * D_MODEL, D_MODEL, D_MODEL),
        b_v: vec![0.0; D_MODEL],
        w_o: xavier(D_MODEL * D_MODEL, D_MODEL, D_MODEL),
        b_o: vec![0.0; D_MODEL],
        ln1_gamma: vec![1.0; D_MODEL],
        ln1_beta: vec![0.0; D_MODEL],
        w_ff1: xavier(D_FF * D_MODEL, D_MODEL, D_FF),
        b_ff1: vec![0.0; D_FF],
        w_ff2: xavier(D_MODEL * D_FF, D_FF, D_MODEL),
        b_ff2: vec![0.0; D_MODEL],
        ln2_gamma: vec![1.0; D_MODEL],
        ln2_beta: vec![0.0; D_MODEL],
        w_head: xavier(
            HABIT_ACTION_COUNT * FUSION_DIM,
            FUSION_DIM,
            HABIT_ACTION_COUNT,
        ),
        b_head: vec![0.0; HABIT_ACTION_COUNT],
        checksum: 0,
    };
    w.seal_checksum();
    w
}

struct AdamState {
    m: Vec<f64>,
    v: Vec<f64>,
}

impl AdamState {
    fn zeros(len: usize) -> Self {
        Self {
            m: vec![0.0; len],
            v: vec![0.0; len],
        }
    }

    fn step(
        &mut self,
        params: &mut [f64],
        grads: &[f64],
        lr: f64,
        weight_decay: f64,
        step_idx: usize,
    ) {
        let b1: f64 = 0.9;
        let b2: f64 = 0.98; // 对齐 Vaswani (2017) §5.3 β2=0.98
        let eps: f64 = 1e-8;
        let bc1 = 1.0 - b1.powi(step_idx as i32);
        let bc2 = 1.0 - b2.powi(step_idx as i32);
        for i in 0..params.len() {
            let g = grads[i];
            self.m[i] = b1 * self.m[i] + (1.0 - b1) * g;
            self.v[i] = b2 * self.v[i] + (1.0 - b2) * g * g;
            let m_hat = self.m[i] / bc1;
            let v_hat = self.v[i] / bc2;
            params[i] -= lr * (m_hat / (v_hat.sqrt() + eps) + weight_decay * params[i]);
        }
    }
}

fn train_adamw(
    w: &mut HabitNetWeights,
    train: &[WeightedExample],
    cfg: &HabitTrainConfig,
    sampler: &mut AuditSampler,
) {
    let mut opts = [
        AdamState::zeros(w.w_in.len()),
        AdamState::zeros(w.b_in.len()),
        AdamState::zeros(w.w_q.len()),
        AdamState::zeros(w.b_q.len()),
        AdamState::zeros(w.w_k.len()),
        AdamState::zeros(w.b_k.len()),
        AdamState::zeros(w.w_v.len()),
        AdamState::zeros(w.b_v.len()),
        AdamState::zeros(w.w_o.len()),
        AdamState::zeros(w.b_o.len()),
        AdamState::zeros(w.ln1_gamma.len()),
        AdamState::zeros(w.ln1_beta.len()),
        AdamState::zeros(w.w_ff1.len()),
        AdamState::zeros(w.b_ff1.len()),
        AdamState::zeros(w.w_ff2.len()),
        AdamState::zeros(w.b_ff2.len()),
        AdamState::zeros(w.ln2_gamma.len()),
        AdamState::zeros(w.ln2_beta.len()),
        AdamState::zeros(w.w_head.len()),
        AdamState::zeros(w.b_head.len()),
    ];
    // 权重衰减仅施加在投影矩阵上，偏置与 LayerNorm 参数不做衰减。
    let decays = [
        cfg.weight_decay,
        0.0,
        cfg.weight_decay,
        0.0,
        cfg.weight_decay,
        0.0,
        cfg.weight_decay,
        0.0,
        cfg.weight_decay,
        0.0,
        0.0,
        0.0,
        cfg.weight_decay,
        0.0,
        cfg.weight_decay,
        0.0,
        0.0,
        0.0,
        cfg.weight_decay,
        0.0,
    ];

    let batch_size = cfg.batch_size.max(1);
    let steps_per_epoch = train.len().div_ceil(batch_size).max(1);
    let total_steps = (cfg.epochs * steps_per_epoch).max(1);
    let warmup_steps = (total_steps / 10).max(1);
    let mut indices: Vec<usize> = (0..train.len()).collect();
    let mut step_idx = 0usize;

    for _epoch in 0..cfg.epochs {
        for i in (1..indices.len()).rev() {
            let j = (sampler.next_unit_f64() * ((i + 1) as f64)) as usize;
            indices.swap(i, j.min(i));
        }

        for chunk in indices.chunks(batch_size) {
            step_idx += 1;
            // Warmup + Cosine 学习率调度（参考 Vaswani 2017 §5.3）。
            let lr = if step_idx <= warmup_steps {
                cfg.learning_rate * (step_idx as f64 / warmup_steps as f64)
            } else {
                let progress = (step_idx - warmup_steps) as f64
                    / (total_steps.saturating_sub(warmup_steps).max(1) as f64);
                cfg.learning_rate
                    * (0.1 + 0.9 * 0.5 * (1.0 + (std::f64::consts::PI * progress).cos()))
            };

            let mut grads = TransformerGrads::zeros();
            let mut weight_sum = 0.0;
            for &idx in chunk {
                let ex = &train[idx];
                weight_sum += ex.weight;
                backward_example(w, ex, &mut grads);
            }

            let inv_w = 1.0 / weight_sum.max(1e-9);
            let mut norm_sq = 0.0;
            for slice in grads.all_mut() {
                for gv in slice.iter_mut() {
                    *gv *= inv_w;
                    norm_sq += *gv * *gv;
                }
            }
            let grad_norm = norm_sq.sqrt();
            if grad_norm > 5.0 {
                let scale = 5.0 / grad_norm;
                for slice in grads.all_mut() {
                    for gv in slice.iter_mut() {
                        *gv *= scale;
                    }
                }
            }

            opts[0].step(&mut w.w_in, &grads.w_in, lr, decays[0], step_idx);
            opts[1].step(&mut w.b_in, &grads.b_in, lr, decays[1], step_idx);
            opts[2].step(&mut w.w_q, &grads.w_q, lr, decays[2], step_idx);
            opts[3].step(&mut w.b_q, &grads.b_q, lr, decays[3], step_idx);
            opts[4].step(&mut w.w_k, &grads.w_k, lr, decays[4], step_idx);
            opts[5].step(&mut w.b_k, &grads.b_k, lr, decays[5], step_idx);
            opts[6].step(&mut w.w_v, &grads.w_v, lr, decays[6], step_idx);
            opts[7].step(&mut w.b_v, &grads.b_v, lr, decays[7], step_idx);
            opts[8].step(&mut w.w_o, &grads.w_o, lr, decays[8], step_idx);
            opts[9].step(&mut w.b_o, &grads.b_o, lr, decays[9], step_idx);
            opts[10].step(&mut w.ln1_gamma, &grads.ln1_gamma, lr, decays[10], step_idx);
            opts[11].step(&mut w.ln1_beta, &grads.ln1_beta, lr, decays[11], step_idx);
            opts[12].step(&mut w.w_ff1, &grads.w_ff1, lr, decays[12], step_idx);
            opts[13].step(&mut w.b_ff1, &grads.b_ff1, lr, decays[13], step_idx);
            opts[14].step(&mut w.w_ff2, &grads.w_ff2, lr, decays[14], step_idx);
            opts[15].step(&mut w.b_ff2, &grads.b_ff2, lr, decays[15], step_idx);
            opts[16].step(&mut w.ln2_gamma, &grads.ln2_gamma, lr, decays[16], step_idx);
            opts[17].step(&mut w.ln2_beta, &grads.ln2_beta, lr, decays[17], step_idx);
            opts[18].step(&mut w.w_head, &grads.w_head, lr, decays[18], step_idx);
            opts[19].step(&mut w.b_head, &grads.b_head, lr, decays[19], step_idx);
        }
    }
}

fn calibrate_temperature(w: &mut HabitNetWeights, val: &[WeightedExample]) {
    let candidates = [0.55, 0.70, 0.85, 1.0, 1.20, 1.45, 1.75, 2.10];
    let raw_logits: Vec<[f64; HABIT_ACTION_COUNT]> = val
        .iter()
        .map(|ex| forward_with_cache(w, &ex.tokens, &ex.global_z).raw_logits)
        .collect();
    let mut best_t = 1.0;
    let mut best_nll = f64::INFINITY;
    for &t in &candidates {
        let mut nll = 0.0;
        let mut wsum = 0.0;
        for (ex, &raw) in val.iter().zip(&raw_logits) {
            let probs = softmax_arr(raw.map(|v| v / t));
            let p_true = probs[ex.target_action.index()].clamp(1e-12, 1.0);
            nll -= ex.weight * p_true.ln();
            wsum += ex.weight;
        }
        let avg = nll / wsum.max(1e-9);
        if avg < best_nll {
            best_nll = avg;
            best_t = t;
        }
    }
    w.temperature = best_t;
}

fn evaluate_probs(
    probs_iter: impl Iterator<Item = [f64; HABIT_ACTION_COUNT]>,
    val: &[WeightedExample],
) -> EvalMetrics {
    let mut correct = 0usize;
    let mut brier_sum = 0.0;
    let mut nll_sum = 0.0;
    let mut need_speak_total = 0usize;
    let mut critical_misses = 0usize;

    for (probs, ex) in probs_iter.zip(val) {
        let target_idx = ex.target_action.index();
        let pred_idx = argmax_idx(&probs);
        if pred_idx == target_idx {
            correct += 1;
        }
        let mut sq = 0.0;
        for (k, &p) in probs.iter().enumerate() {
            let y = if k == target_idx { 1.0 } else { 0.0 };
            let d = p - y;
            sq += d * d;
        }
        brier_sum += sq;
        nll_sum -= probs[target_idx].clamp(1e-12, 1.0).ln();

        if ex.target_action == HabitAction::NeedSpeakOrUnderstand {
            need_speak_total += 1;
            if pred_idx == HabitAction::Silent.index() && probs[pred_idx] >= 0.60 {
                critical_misses += 1;
            }
        }
    }

    let n = val.len().max(1) as f64;
    EvalMetrics {
        sample_count: val.len(),
        accuracy: correct as f64 / n,
        brier_score: brier_sum / n,
        nll: nll_sum / n,
        critical_miss_rate: if need_speak_total == 0 {
            0.0
        } else {
            critical_misses as f64 / need_speak_total as f64
        },
    }
}

fn evaluate_baseline(val: &[WeightedExample]) -> EvalMetrics {
    evaluate_probs(val.iter().map(|ex| ex.rule_probs), val)
}

fn evaluate_candidate(
    net: &NeuralHabitNet,
    val_raw: &[&SelfDistillationSample],
    val: &[WeightedExample],
) -> EvalMetrics {
    evaluate_probs(
        val_raw.iter().map(|s| {
            net.infer_sequence(&s.turn_sequence, &s.feature_vector)
                .map_or(
                    [1.0 / HABIT_ACTION_COUNT as f64; HABIT_ACTION_COUNT],
                    |(l, _, _)| softmax_arr(l),
                )
        }),
        val,
    )
}

mod scenarios;
pub use scenarios::generate_habit_distillation_dataset;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitTrainingCliReport {
    pub architecture: String,
    pub num_heads: usize,
    pub d_model: usize,
    pub param_count: usize,
    pub train_samples: usize,
    pub calibration_samples: usize,
    pub val_samples: usize,
    pub baseline_val: EvalMetrics,
    pub candidate_val: EvalMetrics,
    pub relative_brier_gain: f64,
    pub verdict: PromotionVerdict,
    pub inference_p99_us: u64,
    pub neural_promoted: bool,
    pub evaluation_scope: String,
    pub group_counts: [usize; 3],
    pub weights_checksum: Option<u64>,
}

/// 离线训练、独立校准和终测，仅报告候选，不安装到线上（供 `yunxi-agent loop --train-habit` 调用）。
pub fn run_habit_training_pipeline() -> HabitTrainingCliReport {
    let dataset = generate_habit_distillation_dataset(240, 2026_1218);
    let baseline = CalibratedRuleHabit::default();
    let outcome = HabitDistillTrainer::train_and_evaluate(
        &dataset,
        &baseline,
        &HabitTrainConfig::default(),
        &PromotionGateConfig::default(),
    );

    let candidate = outcome
        .weights
        .clone()
        .and_then(|w| NeuralHabitNet::from_weights(w).ok());
    let checksum = outcome.weights.as_ref().map(|w| w.checksum);

    let mut latencies_us = Vec::with_capacity(200);
    if let Some(net) = &candidate {
        for s in dataset.iter().take(200) {
            let t0 = std::time::Instant::now();
            let _ = net.infer_sequence(&s.turn_sequence, &s.feature_vector);
            latencies_us.push(t0.elapsed().as_micros() as u64);
        }
    }
    latencies_us.sort_unstable();
    let p99_us = if latencies_us.is_empty() {
        0
    } else {
        let idx = ((latencies_us.len() * 99).div_ceil(100)).saturating_sub(1);
        latencies_us[idx]
    };

    HabitTrainingCliReport {
        architecture: "causal-multi-head-self-attention-v2".into(),
        num_heads: NUM_HEADS,
        d_model: D_MODEL,
        param_count: outcome.param_count,
        train_samples: outcome.train_samples,
        calibration_samples: outcome.calibration_samples,
        val_samples: outcome.val_samples,
        baseline_val: outcome.baseline_val,
        candidate_val: outcome.candidate_val,
        relative_brier_gain: outcome.relative_brier_gain,
        verdict: outcome.verdict,
        inference_p99_us: p99_us,
        neural_promoted: false,
        evaluation_scope: "synthetic_grouped_temporal_comparison".into(),
        group_counts: {
            let (training, other) = dataset.split_at(outcome.train_samples);
            let (calibration, test) = other.split_at(outcome.calibration_samples);
            [training, calibration, test].map(|rows| {
                rows.iter()
                    .filter_map(|r| r.scene_group)
                    .collect::<std::collections::HashSet<_>>()
                    .len()
            })
        },
        weights_checksum: checksum,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fit(rows: &[SelfDistillationSample]) -> HabitTrainOutcome {
        HabitDistillTrainer::train_and_evaluate(
            rows,
            &CalibratedRuleHabit::default(),
            &HabitTrainConfig::default(),
            &PromotionGateConfig::default(),
        )
    }

    #[test]
    fn synthetic_actions_do_not_have_a_fixed_turn_shape() {
        let rows = generate_habit_distillation_dataset(240, 2026_1218);
        for part in [&rows[..144], &rows[144..180], &rows[180..]] {
            let mut shapes: [std::collections::HashSet<Vec<[u8; 4]>>; HABIT_ACTION_COUNT] =
                Default::default();
            for row in part {
                shapes[target_from_sample(row).0.index()].insert(
                    row.turn_sequence
                        .iter()
                        .map(|x| [x[0] as u8, x[1] as u8, x[2] as u8, x[3] as u8])
                        .collect(),
                );
            }
            assert!(shapes.iter().all(|s| s.len() >= 2));
            // 时长、词长、数值抖动不能冒充结构差异。工具与回忆共享角色和读写结构。
            assert_eq!(
                shapes[HabitAction::DomainTool.index()],
                shapes[HabitAction::RecallMemory.index()]
            );
        }
    }

    #[test]
    fn holdout_never_changes_temperature_weights_or_active_policy() {
        let mut rows = generate_habit_distillation_dataset(240, 2026_1218);
        let base = fit(&rows);
        assert_eq!(
            (
                base.train_samples,
                base.calibration_samples,
                base.val_samples
            ),
            (144, 36, 60)
        );
        assert_eq!(base.verdict, PromotionVerdict::ComparisonOnly);
        for row in &mut rows[180..] {
            row.feedback = DistillationFeedback::Pending;
            row.layer2_action =
                HabitAction::ALL[(row.layer2_action.index() + 1) % HABIT_ACTION_COUNT];
        }
        let shuffled = fit(&rows);
        assert_eq!(shuffled.weights, base.weights, "终测标签影响了拟合或校准");
        assert!(shuffled.candidate_val.brier_score > base.candidate_val.brier_score);
        let mut policy = HybridHabitPolicy::default();
        assert!(
            !policy
                .promote_if_passed(&base, HabitRolloutMode::NeuralPrimary)
                .unwrap()
        );
        assert!(!policy.is_neural_active());
    }

    #[test]
    fn rejects_leaks_across_scenes_actors_room_sequences_and_time() {
        let rows = generate_habit_distillation_dataset(240, 2026_1218);
        assert!(fit(&rows).weights.is_some());
        for attack in 0..7 {
            let mut overlap = rows.clone();
            match attack {
                // 选沉默动作的一条，避免减少任何集合的类别覆盖。
                0 => overlap[187].scene_group = rows[0].scene_group,
                1 => overlap[151].participant_group = rows[1].participant_group,
                2 => overlap[187].space_tag_hash = rows[151].space_tag_hash,
                3 => overlap[187].turn_sequence = rows[0].turn_sequence.clone(),
                4 => overlap[143].feedback_at_ms = Some(rows[144].at_ms),
                5 => overlap[187].participant_group = None,
                _ => overlap[187].sample_id = rows[0].sample_id,
            }
            assert!(fit(&overlap).weights.is_none(), "未拒绝泄漏类型 {attack}");
        }
    }

    fn ce_loss(w: &HabitNetWeights, ex: &WeightedExample) -> f64 {
        let cache = forward_with_cache(w, &ex.tokens, &ex.global_z);
        let probs = softmax_arr(cache.raw_logits);
        let mut loss = 0.0;
        for (&tp, &p) in ex.target_probs.iter().zip(&probs) {
            loss -= ex.weight * tp * p.clamp(1e-15, 1.0).ln();
        }
        loss
    }

    /// 用中心有限差分逐层核验解析反向传播（覆盖 Q/K/V/O、LN1/LN2、FFN、Input Proj、Head）。
    #[test]
    fn analytical_gradients_match_finite_differences_across_all_transformer_layers() {
        let mut sampler = AuditSampler::new(12345);
        let mut w = init_weights(
            1,
            [0.0; HABIT_FEATURE_DIM],
            [1.0; HABIT_FEATURE_DIM],
            1.5,
            &mut sampler,
        );
        let ex = WeightedExample {
            tokens: vec![
                [1.0, 0.0, 0.0, 0.0, 0.5, 0.0, 1.0, 0.0, 0.0, 0.0, 0.3, 0.0],
                [0.0, 1.0, 0.0, 0.0, 0.6, 1.0, 0.0, 0.0, 0.0, 0.0, 0.15, 0.5],
                [0.0, 1.0, 0.0, 1.0, 0.2, 0.0, 0.0, 1.0, 0.0, 0.0, 0.05, 1.0],
            ],
            global_z: [
                1.0, 0.5, -0.3, 0.2, 1.0, 0.4, -0.1, 0.0, 0.0, 0.0, 0.8, -0.5, 0.6, 0.1, -0.2, 0.3,
            ],
            target_action: HabitAction::NeedSpeakOrUnderstand,
            target_probs: [0.01, 0.01, 0.01, 0.01, 0.01, 0.95],
            weight: 1.5,
            rule_probs: [1.0 / 6.0; HABIT_ACTION_COUNT],
        };

        let mut grads = TransformerGrads::zeros();
        backward_example(&w, &ex, &mut grads);

        let eps = 1e-6;
        let check = |name: &str,
                     analytic: f64,
                     get_mut: &mut dyn FnMut(&mut HabitNetWeights) -> &mut f64,
                     w: &mut HabitNetWeights| {
            let orig = *get_mut(w);
            *get_mut(w) = orig + eps;
            let l_plus = ce_loss(w, &ex);
            *get_mut(w) = orig - eps;
            let l_minus = ce_loss(w, &ex);
            *get_mut(w) = orig;
            let numeric = (l_plus - l_minus) / (2.0 * eps);
            let denom = analytic.abs().max(numeric.abs()).max(1e-7);
            let rel_err = (analytic - numeric).abs() / denom;
            assert!(
                rel_err < 1e-5,
                "{name}: analytic={analytic:.8}, numeric={numeric:.8}, rel_err={rel_err:.2e}"
            );
        };

        check("w_in[3]", grads.w_in[3], &mut |w| &mut w.w_in[3], &mut w);
        check("b_in[5]", grads.b_in[5], &mut |w| &mut w.b_in[5], &mut w);
        check("w_q[17]", grads.w_q[17], &mut |w| &mut w.w_q[17], &mut w);
        check("w_k[41]", grads.w_k[41], &mut |w| &mut w.w_k[41], &mut w);
        check("w_v[89]", grads.w_v[89], &mut |w| &mut w.w_v[89], &mut w);
        check("w_o[13]", grads.w_o[13], &mut |w| &mut w.w_o[13], &mut w);
        check(
            "ln1_gamma[4]",
            grads.ln1_gamma[4],
            &mut |w| &mut w.ln1_gamma[4],
            &mut w,
        );
        check(
            "ln1_beta[9]",
            grads.ln1_beta[9],
            &mut |w| &mut w.ln1_beta[9],
            &mut w,
        );
        check(
            "w_ff1[29]",
            grads.w_ff1[29],
            &mut |w| &mut w.w_ff1[29],
            &mut w,
        );
        check(
            "w_ff2[53]",
            grads.w_ff2[53],
            &mut |w| &mut w.w_ff2[53],
            &mut w,
        );
        check(
            "ln2_gamma[7]",
            grads.ln2_gamma[7],
            &mut |w| &mut w.ln2_gamma[7],
            &mut w,
        );
        check(
            "w_head[11]",
            grads.w_head[11],
            &mut |w| &mut w.w_head[11],
            &mut w,
        );
        check(
            "b_head[5]",
            grads.b_head[5],
            &mut |w| &mut w.b_head[5],
            &mut w,
        );
    }

    /// 验证因果遮罩严格成立：修改未来步 token 绝不改变较早步的注意力输出。
    #[test]
    fn causal_mask_strictly_prevents_future_token_leakage() {
        let mut sampler = AuditSampler::new(77);
        let w = init_weights(
            1,
            [0.0; HABIT_FEATURE_DIM],
            [1.0; HABIT_FEATURE_DIM],
            1.5,
            &mut sampler,
        );
        let g = [0.0; HABIT_FEATURE_DIM];
        let t0 = [1.0, 0.0, 0.0, 0.0, 0.4, 0.0, 1.0, 0.0, 0.0, 0.0, 0.2, 0.0];
        let t1_a = [0.0, 1.0, 0.0, 1.0, 0.8, 1.0, 0.0, 0.0, 0.0, 0.0, 0.1, 1.0];
        let t1_b = [0.0, 0.0, 1.0, 0.0, 0.1, 0.0, 0.0, 1.0, 1.0, 1.0, 0.9, 1.0];

        let ca = forward_with_cache(&w, &[t0, t1_a], &g);
        let cb = forward_with_cache(&w, &[t0, t1_b], &g);

        // 步 0 的注意力权重在未来步 s=1 上必须严格等于 0，且步 0 的输出 y[0] 逐位完全一致。
        for h in 0..NUM_HEADS {
            assert_eq!(ca.attn_probs[h][0][1], 0.0);
            assert_eq!(cb.attn_probs[h][0][1], 0.0);
        }
        for i in 0..D_MODEL {
            assert!(
                (ca.y[0][i] - cb.y[0][i]).abs() < 1e-12,
                "future token leaked into earlier position 0!"
            );
        }
    }
}
