// SPDX-License-Identifier: GPL-3.0-only
//! *Attention Is All You Need*（Vaswani et al., 2017）纯 Rust 零重依赖通用多头注意力内核。
//!
//! 严格实现论文核心组件并带完整精确解析反向传播（经中心有限差分校验 `< 1e-5`）：
//! 1. **§3.5 正弦位置编码（`sinusoidal_positional_encoding`）与连续时间 Δt 正弦编码（`continuous_time_encoding`）**；
//! 2. **§3.1–§3.3 `TransformerEncoderBlock`（2,176 参数）**：
//!    - 4 头缩放点积自注意力（`d_model=16, h=4, d_k=4`，支持双向自注意力与因果掩码 Masked MHA）；
//!    - Add & LayerNorm 1；
//!    - 逐位置前馈网络 FFN（`16 → 32 SiLU → 16`）+ Add & LayerNorm 2；
//!    - 可学习注意力池化（Attention Pooling `q_pool`）或因果末位置池化（Last-Token Pooling）；
//! 3. **§3.2.3 `CrowdCrossAttentionRouter`（1,885 参数，第 18 个纯 Rust 神经网络）**：
//!    - 4 头多头交叉注意力（`Q = 新群消息`，`K,V = 近期群消息序列`），直接输出动态回复指向矩阵
//!      $\alpha_{i,j} = \text{softmax}(QK^\top/\sqrt{d_k})$ 与问答抢答闭环概率，取代写死加法权重。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};
use std::sync::{OnceLock, RwLock};

pub const ATTN_D_MODEL: usize = 16;
pub const ATTN_N_HEADS: usize = 4;
pub const ATTN_D_HEAD: usize = ATTN_D_MODEL / ATTN_N_HEADS; // 4
pub const ATTN_D_FF: usize = 32;
pub const CROSS_D_FF: usize = 24;

pub const TRANSFORMER_BLOCK_PARAM_COUNT: usize = 4 * ATTN_D_MODEL * ATTN_D_MODEL // W_Q, W_K, W_V, W_O = 1024
    + 2 * ATTN_D_MODEL // LN1 gamma, beta = 32
    + ATTN_D_FF * ATTN_D_MODEL + ATTN_D_FF + ATTN_D_MODEL * ATTN_D_FF + ATTN_D_MODEL // FFN = 1072
    + 2 * ATTN_D_MODEL // LN2 gamma, beta = 32
    + ATTN_D_MODEL; // pool_q = 16 -> total 2176

pub const CROWD_CROSS_ATTN_PARAM_COUNT: usize = 4 * ATTN_D_MODEL * ATTN_D_MODEL // 1024
    + 2 * ATTN_D_MODEL // LN = 32
    + CROSS_D_FF * ATTN_D_MODEL + CROSS_D_FF + ATTN_D_MODEL * CROSS_D_FF + ATTN_D_MODEL // 808
    + ATTN_N_HEADS // head_gate = 4
    + ATTN_D_MODEL + 1; // qa_w, qa_b = 17 -> total 1885

const LN_EPS: f64 = 1e-5;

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

/// *Attention Is All You Need*（§3.5）标准正弦位置编码，支持外推任意序列长度。
pub fn sinusoidal_positional_encoding(pos: usize) -> [f64; ATTN_D_MODEL] {
    let mut pe = [0.0_f64; ATTN_D_MODEL];
    let p = pos as f64;
    for i in 0..(ATTN_D_MODEL / 2) {
        let exponent = (2 * i) as f64 / (ATTN_D_MODEL as f64);
        let angle = p / 10_000.0_f64.powf(exponent);
        pe[2 * i] = angle.sin();
        pe[2 * i + 1] = angle.cos();
    }
    pe
}

/// 连续时间 Δt 正弦编码（将 §3.5 位置编码推广到不规则时间间隔的连发碎句与群聊消息流）。
pub fn continuous_time_encoding(dt_sec: f64) -> [f64; ATTN_D_MODEL] {
    let mut te = [0.0_f64; ATTN_D_MODEL];
    let t = dt_sec.max(0.0).ln_1p();
    for i in 0..(ATTN_D_MODEL / 2) {
        let freq = 1.0 / 50.0_f64.powf((2 * i) as f64 / (ATTN_D_MODEL as f64));
        let angle = t * freq * 3.0;
        te[2 * i] = angle.sin();
        te[2 * i + 1] = angle.cos();
    }
    te
}

fn layer_norm_forward(
    x: &[f64; ATTN_D_MODEL],
    gamma: &[f64],
    beta: &[f64],
) -> ([f64; ATTN_D_MODEL], [f64; ATTN_D_MODEL], f64) {
    let mean = x.iter().sum::<f64>() / (ATTN_D_MODEL as f64);
    let var = x
        .iter()
        .map(|&v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / (ATTN_D_MODEL as f64);
    let inv_std = 1.0 / (var + LN_EPS).sqrt();
    let mut x_hat = [0.0_f64; ATTN_D_MODEL];
    let mut y = [0.0_f64; ATTN_D_MODEL];
    for i in 0..ATTN_D_MODEL {
        x_hat[i] = (x[i] - mean) * inv_std;
        y[i] = gamma[i] * x_hat[i] + beta[i];
    }
    (y, x_hat, inv_std)
}

fn layer_norm_backward(
    dy: &[f64; ATTN_D_MODEL],
    x_hat: &[f64; ATTN_D_MODEL],
    inv_std: f64,
    gamma: &[f64],
    dgamma: &mut [f64],
    dbeta: &mut [f64],
) -> [f64; ATTN_D_MODEL] {
    let n = ATTN_D_MODEL as f64;
    let mut dx_hat = [0.0_f64; ATTN_D_MODEL];
    let mut sum_dxh = 0.0;
    let mut sum_dxh_xh = 0.0;
    for i in 0..ATTN_D_MODEL {
        dgamma[i] += dy[i] * x_hat[i];
        dbeta[i] += dy[i];
        dx_hat[i] = dy[i] * gamma[i];
        sum_dxh += dx_hat[i];
        sum_dxh_xh += dx_hat[i] * x_hat[i];
    }
    let mut dx = [0.0_f64; ATTN_D_MODEL];
    for i in 0..ATTN_D_MODEL {
        dx[i] = (inv_std / n) * (n * dx_hat[i] - sum_dxh - x_hat[i] * sum_dxh_xh);
    }
    dx
}

fn mat_vec_16(w: &[f64], x: &[f64; ATTN_D_MODEL]) -> [f64; ATTN_D_MODEL] {
    let mut out = [0.0_f64; ATTN_D_MODEL];
    for (i, dst) in out.iter_mut().enumerate() {
        let row = i * ATTN_D_MODEL;
        let mut s = 0.0;
        for (j, &xj) in x.iter().enumerate() {
            s += w[row + j] * xj;
        }
        *dst = s;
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

// ============================================================================
// 1. TransformerEncoderBlock (Vaswani et al., 2017 §3.1-§3.5, 2,176 params)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransformerEncoderBlock {
    pub w_q: Vec<f64>,
    pub w_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub ln1_g: Vec<f64>,
    pub ln1_b: Vec<f64>,
    pub ff_w1: Vec<f64>,
    pub ff_b1: Vec<f64>,
    pub ff_w2: Vec<f64>,
    pub ff_b2: Vec<f64>,
    pub ln2_g: Vec<f64>,
    pub ln2_b: Vec<f64>,
    pub pool_q: Vec<f64>,
    pub model_version: u64,
}

#[derive(Clone, Debug)]
pub struct TransformerBlockGrads {
    pub w_q: Vec<f64>,
    pub w_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub ln1_g: Vec<f64>,
    pub ln1_b: Vec<f64>,
    pub ff_w1: Vec<f64>,
    pub ff_b1: Vec<f64>,
    pub ff_w2: Vec<f64>,
    pub ff_b2: Vec<f64>,
    pub ln2_g: Vec<f64>,
    pub ln2_b: Vec<f64>,
    pub pool_q: Vec<f64>,
}

impl TransformerBlockGrads {
    pub fn zeros() -> Self {
        Self {
            w_q: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            w_k: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            w_v: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            w_o: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            ln1_g: vec![0.0; ATTN_D_MODEL],
            ln1_b: vec![0.0; ATTN_D_MODEL],
            ff_w1: vec![0.0; ATTN_D_FF * ATTN_D_MODEL],
            ff_b1: vec![0.0; ATTN_D_FF],
            ff_w2: vec![0.0; ATTN_D_MODEL * ATTN_D_FF],
            ff_b2: vec![0.0; ATTN_D_MODEL],
            ln2_g: vec![0.0; ATTN_D_MODEL],
            ln2_b: vec![0.0; ATTN_D_MODEL],
            pool_q: vec![0.0; ATTN_D_MODEL],
        }
    }

    pub fn add_assign(&mut self, o: &Self) {
        for (a, b) in self.w_q.iter_mut().zip(&o.w_q) {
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
        for (a, b) in self.ln1_g.iter_mut().zip(&o.ln1_g) {
            *a += *b;
        }
        for (a, b) in self.ln1_b.iter_mut().zip(&o.ln1_b) {
            *a += *b;
        }
        for (a, b) in self.ff_w1.iter_mut().zip(&o.ff_w1) {
            *a += *b;
        }
        for (a, b) in self.ff_b1.iter_mut().zip(&o.ff_b1) {
            *a += *b;
        }
        for (a, b) in self.ff_w2.iter_mut().zip(&o.ff_w2) {
            *a += *b;
        }
        for (a, b) in self.ff_b2.iter_mut().zip(&o.ff_b2) {
            *a += *b;
        }
        for (a, b) in self.ln2_g.iter_mut().zip(&o.ln2_g) {
            *a += *b;
        }
        for (a, b) in self.ln2_b.iter_mut().zip(&o.ln2_b) {
            *a += *b;
        }
        for (a, b) in self.pool_q.iter_mut().zip(&o.pool_q) {
            *a += *b;
        }
    }

    pub fn scale(&mut self, factor: f64) {
        for v in &mut self.w_q {
            *v *= factor;
        }
        for v in &mut self.w_k {
            *v *= factor;
        }
        for v in &mut self.w_v {
            *v *= factor;
        }
        for v in &mut self.w_o {
            *v *= factor;
        }
        for v in &mut self.ln1_g {
            *v *= factor;
        }
        for v in &mut self.ln1_b {
            *v *= factor;
        }
        for v in &mut self.ff_w1 {
            *v *= factor;
        }
        for v in &mut self.ff_b1 {
            *v *= factor;
        }
        for v in &mut self.ff_w2 {
            *v *= factor;
        }
        for v in &mut self.ff_b2 {
            *v *= factor;
        }
        for v in &mut self.ln2_g {
            *v *= factor;
        }
        for v in &mut self.ln2_b {
            *v *= factor;
        }
        for v in &mut self.pool_q {
            *v *= factor;
        }
    }
}

#[derive(Clone, Debug)]
pub struct TransformerForwardCache {
    pub causal: bool,
    pub use_last_token_pool: bool,
    pub x_in: Vec<[f64; ATTN_D_MODEL]>,
    pub q: Vec<[f64; ATTN_D_MODEL]>,
    pub k: Vec<[f64; ATTN_D_MODEL]>,
    pub v: Vec<[f64; ATTN_D_MODEL]>,
    /// `attn_weights[head][i][j]`
    pub attn_weights: Vec<Vec<Vec<f64>>>,
    pub concat: Vec<[f64; ATTN_D_MODEL]>,
    pub ln1_xhat: Vec<[f64; ATTN_D_MODEL]>,
    pub ln1_inv_std: Vec<f64>,
    pub h1: Vec<[f64; ATTN_D_MODEL]>,
    pub ff_pre: Vec<[f64; ATTN_D_FF]>,
    pub ff_act: Vec<[f64; ATTN_D_FF]>,
    pub ln2_xhat: Vec<[f64; ATTN_D_MODEL]>,
    pub ln2_inv_std: Vec<f64>,
    pub h2: Vec<[f64; ATTN_D_MODEL]>,
    pub pool_weights: Vec<f64>,
    pub pooled: [f64; ATTN_D_MODEL],
}

impl Default for TransformerEncoderBlock {
    fn default() -> Self {
        Self::init_seeded(2026_1221)
    }
}

impl TransformerEncoderBlock {
    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed.max(1);
        let sc_attn = (1.0 / (ATTN_D_MODEL as f64)).sqrt() * 0.7;
        let sc_ff1 = (2.0 / (ATTN_D_MODEL + ATTN_D_FF) as f64).sqrt();
        let sc_ff2 = (2.0 / (ATTN_D_FF + ATTN_D_MODEL) as f64).sqrt() * 0.7;
        Self {
            w_q: (0..ATTN_D_MODEL * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc_attn)
                .collect(),
            w_k: (0..ATTN_D_MODEL * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc_attn)
                .collect(),
            w_v: (0..ATTN_D_MODEL * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc_attn)
                .collect(),
            w_o: (0..ATTN_D_MODEL * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc_attn)
                .collect(),
            ln1_g: vec![1.0; ATTN_D_MODEL],
            ln1_b: vec![0.0; ATTN_D_MODEL],
            ff_w1: (0..ATTN_D_FF * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc_ff1)
                .collect(),
            ff_b1: vec![0.0; ATTN_D_FF],
            ff_w2: (0..ATTN_D_MODEL * ATTN_D_FF)
                .map(|_| next_rand_signed(&mut s) * sc_ff2)
                .collect(),
            ff_b2: vec![0.0; ATTN_D_MODEL],
            ln2_g: vec![1.0; ATTN_D_MODEL],
            ln2_b: vec![0.0; ATTN_D_MODEL],
            pool_q: (0..ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * 0.25)
                .collect(),
            model_version: 1,
        }
    }

    pub fn param_count(&self) -> usize {
        self.w_q.len()
            + self.w_k.len()
            + self.w_v.len()
            + self.w_o.len()
            + self.ln1_g.len()
            + self.ln1_b.len()
            + self.ff_w1.len()
            + self.ff_b1.len()
            + self.ff_w2.len()
            + self.ff_b2.len()
            + self.ln2_g.len()
            + self.ln2_b.len()
            + self.pool_q.len()
    }

    /// 前向传播：自动加入 §3.5 正弦位置编码，执行 4 头缩放点积自注意力 + Add&LN + FFN + Add&LN + 池化。
    pub fn forward_with_cache(
        &self,
        tokens: &[[f64; ATTN_D_MODEL]],
        add_sinusoidal_pe: bool,
        causal: bool,
        use_last_token_pool: bool,
    ) -> TransformerForwardCache {
        self.forward_pass::<false>(tokens, add_sinusoidal_pe, causal, use_last_token_pool)
    }

    /// 推理只读末位置时，所有位置仍贡献 K、V，但只计算最后的 Q 和前馈层。
    /// 反传和需要中间位置的下游仍调用完整的 forward_with_cache。
    pub(super) fn encode_causal_last(
        &self,
        tokens: &[[f64; ATTN_D_MODEL]],
        add_sinusoidal_pe: bool,
    ) -> [f64; ATTN_D_MODEL] {
        self.forward_pass::<true>(tokens, add_sinusoidal_pe, true, true)
            .pooled
    }

    fn forward_pass<const LAST_ONLY: bool>(
        &self,
        tokens: &[[f64; ATTN_D_MODEL]],
        add_sinusoidal_pe: bool,
        causal: bool,
        use_last_token_pool: bool,
    ) -> TransformerForwardCache {
        let context_len = tokens.len().max(1);
        let mut x_in = Vec::with_capacity(context_len);
        if tokens.is_empty() {
            x_in.push([0.0_f64; ATTN_D_MODEL]);
        } else {
            for (pos, tok) in tokens.iter().enumerate() {
                let mut v = *tok;
                if add_sinusoidal_pe {
                    let pe = sinusoidal_positional_encoding(pos);
                    for d in 0..ATTN_D_MODEL {
                        v[d] += 0.35 * pe[d];
                    }
                }
                x_in.push(v);
            }
        }

        let k: Vec<[f64; ATTN_D_MODEL]> = x_in.iter().map(|x| mat_vec_16(&self.w_k, x)).collect();
        let v: Vec<[f64; ATTN_D_MODEL]> = x_in.iter().map(|x| mat_vec_16(&self.w_v, x)).collect();
        if LAST_ONLY {
            x_in[0] = x_in[context_len - 1];
            x_in.truncate(1);
        }
        let t_len = x_in.len();
        let q: Vec<[f64; ATTN_D_MODEL]> = x_in.iter().map(|x| mat_vec_16(&self.w_q, x)).collect();

        let scale = 1.0 / (ATTN_D_HEAD as f64).sqrt();
        let mut attn_weights = vec![vec![vec![0.0_f64; context_len]; t_len]; ATTN_N_HEADS];
        let mut concat = vec![[0.0_f64; ATTN_D_MODEL]; t_len];

        for h in 0..ATTN_N_HEADS {
            let off = h * ATTN_D_HEAD;
            for i in 0..t_len {
                let j_limit = if causal {
                    context_len - t_len + i + 1
                } else {
                    context_len
                };
                let mut scores = vec![0.0_f64; j_limit];
                let mut max_s = f64::NEG_INFINITY;
                for (j, sc) in scores.iter_mut().enumerate() {
                    let mut dot = 0.0;
                    for d in 0..ATTN_D_HEAD {
                        dot += q[i][off + d] * k[j][off + d];
                    }
                    *sc = dot * scale;
                    if *sc > max_s {
                        max_s = *sc;
                    }
                }
                let mut sum_exp = 0.0;
                for (j, &sc) in scores.iter().enumerate() {
                    let e = (sc - max_s).exp();
                    attn_weights[h][i][j] = e;
                    sum_exp += e;
                }
                let inv = 1.0 / sum_exp.max(1e-12);
                for j in 0..j_limit {
                    attn_weights[h][i][j] *= inv;
                    let w = attn_weights[h][i][j];
                    for d in 0..ATTN_D_HEAD {
                        concat[i][off + d] += w * v[j][off + d];
                    }
                }
            }
        }

        // Output projection W_O + Residual + LayerNorm 1
        let mut ln1_xhat = Vec::with_capacity(t_len);
        let mut ln1_inv_std = Vec::with_capacity(t_len);
        let mut h1 = Vec::with_capacity(t_len);
        for i in 0..t_len {
            let proj = mat_vec_16(&self.w_o, &concat[i]);
            let mut res = [0.0_f64; ATTN_D_MODEL];
            for d in 0..ATTN_D_MODEL {
                res[d] = x_in[i][d] + proj[d];
            }
            let (y, xh, inv) = layer_norm_forward(&res, &self.ln1_g, &self.ln1_b);
            h1.push(y);
            ln1_xhat.push(xh);
            ln1_inv_std.push(inv);
        }

        // Position-wise FFN (16 -> 32 SiLU -> 16) + Residual + LayerNorm 2
        let mut ff_pre = Vec::with_capacity(t_len);
        let mut ff_act = Vec::with_capacity(t_len);
        let mut ln2_xhat = Vec::with_capacity(t_len);
        let mut ln2_inv_std = Vec::with_capacity(t_len);
        let mut h2 = Vec::with_capacity(t_len);
        for i in 0..t_len {
            let mut pre = [0.0_f64; ATTN_D_FF];
            let mut act = [0.0_f64; ATTN_D_FF];
            for m in 0..ATTN_D_FF {
                let mut s = self.ff_b1[m];
                let row = m * ATTN_D_MODEL;
                for d in 0..ATTN_D_MODEL {
                    s += self.ff_w1[row + d] * h1[i][d];
                }
                pre[m] = s;
                act[m] = silu(s);
            }
            let mut res = [0.0_f64; ATTN_D_MODEL];
            for d in 0..ATTN_D_MODEL {
                let mut s = self.ff_b2[d];
                let row = d * ATTN_D_FF;
                for (m, &am) in act.iter().enumerate() {
                    s += self.ff_w2[row + m] * am;
                }
                res[d] = h1[i][d] + s;
            }
            let (y, xh, inv) = layer_norm_forward(&res, &self.ln2_g, &self.ln2_b);
            ff_pre.push(pre);
            ff_act.push(act);
            h2.push(y);
            ln2_xhat.push(xh);
            ln2_inv_std.push(inv);
        }

        // Attention Pooling (or Last-Token Pooling for causal burst trajectories)
        let mut pool_weights = vec![0.0_f64; t_len];
        let mut pooled = [0.0_f64; ATTN_D_MODEL];
        if use_last_token_pool {
            pool_weights[t_len - 1] = 1.0;
            pooled = h2[t_len - 1];
        } else {
            let p_scale = 1.0 / (ATTN_D_MODEL as f64).sqrt();
            let mut scores = vec![0.0_f64; t_len];
            let mut max_s = f64::NEG_INFINITY;
            for (i, sc) in scores.iter_mut().enumerate() {
                let mut dot = 0.0;
                for d in 0..ATTN_D_MODEL {
                    dot += self.pool_q[d] * h2[i][d];
                }
                *sc = dot * p_scale;
                if *sc > max_s {
                    max_s = *sc;
                }
            }
            let mut sum_e = 0.0;
            for (i, &sc) in scores.iter().enumerate() {
                let e = (sc - max_s).exp();
                pool_weights[i] = e;
                sum_e += e;
            }
            let inv = 1.0 / sum_e.max(1e-12);
            for i in 0..t_len {
                pool_weights[i] *= inv;
                let w = pool_weights[i];
                for d in 0..ATTN_D_MODEL {
                    pooled[d] += w * h2[i][d];
                }
            }
        }

        TransformerForwardCache {
            causal,
            use_last_token_pool,
            x_in,
            q,
            k,
            v,
            attn_weights,
            concat,
            ln1_xhat,
            ln1_inv_std,
            h1,
            ff_pre,
            ff_act,
            ln2_xhat,
            ln2_inv_std,
            h2,
            pool_weights,
            pooled,
        }
    }

    pub fn encode_pooled(
        &self,
        tokens: &[[f64; ATTN_D_MODEL]],
        add_sinusoidal_pe: bool,
        causal: bool,
        use_last_token_pool: bool,
    ) -> [f64; ATTN_D_MODEL] {
        self.forward_with_cache(tokens, add_sinusoidal_pe, causal, use_last_token_pool)
            .pooled
    }

    /// 从池化输出梯度 `d_pooled` 精确反向传播到全部 2,176 个 Transformer 参数。
    pub fn backward_from_pooled_grad(
        &self,
        cache: &TransformerForwardCache,
        d_pooled: &[f64; ATTN_D_MODEL],
        grads: &mut TransformerBlockGrads,
    ) {
        let _ = self.backward_from_pooled_grad_with_input(cache, d_pooled, grads);
    }

    /// 从池化输出梯度 `d_pooled` 精确反向传播到全部 2,176 个 Transformer 参数，并返回对输入序列 `x_in` 的精确梯度。
    pub fn backward_from_pooled_grad_with_input(
        &self,
        cache: &TransformerForwardCache,
        d_pooled: &[f64; ATTN_D_MODEL],
        grads: &mut TransformerBlockGrads,
    ) -> Vec<[f64; ATTN_D_MODEL]> {
        let t_len = cache.x_in.len();
        let mut dh2 = vec![[0.0_f64; ATTN_D_MODEL]; t_len];

        if cache.use_last_token_pool {
            dh2[t_len - 1] = *d_pooled;
        } else {
            let p_scale = 1.0 / (ATTN_D_MODEL as f64).sqrt();
            let mut d_pw = vec![0.0_f64; t_len];
            for i in 0..t_len {
                let mut dot = 0.0;
                for d in 0..ATTN_D_MODEL {
                    dh2[i][d] += cache.pool_weights[i] * d_pooled[d];
                    dot += d_pooled[d] * cache.h2[i][d];
                }
                d_pw[i] = dot;
            }
            let sum_wp: f64 = cache
                .pool_weights
                .iter()
                .zip(&d_pw)
                .map(|(&w, &dp)| w * dp)
                .sum();
            for i in 0..t_len {
                let d_score = cache.pool_weights[i] * (d_pw[i] - sum_wp) * p_scale;
                for d in 0..ATTN_D_MODEL {
                    grads.pool_q[d] += d_score * cache.h2[i][d];
                    dh2[i][d] += d_score * self.pool_q[d];
                }
            }
        }
        self.backward_from_sequence_grad(cache, &dh2, grads)
    }

    /// 从每个位置的隐藏输出梯度 `dh2` 精确反向传播到全部 Transformer 参数，并返回对输入序列 `x_in` 的精确梯度。
    pub fn backward_from_sequence_grad(
        &self,
        cache: &TransformerForwardCache,
        dh2: &[[f64; ATTN_D_MODEL]],
        grads: &mut TransformerBlockGrads,
    ) -> Vec<[f64; ATTN_D_MODEL]> {
        let t_len = cache.x_in.len();

        // Backward through LayerNorm 2 + Residual + FFN
        let mut dh1 = vec![[0.0_f64; ATTN_D_MODEL]; t_len];
        for i in 0..t_len {
            let d_res2 = layer_norm_backward(
                &dh2[i],
                &cache.ln2_xhat[i],
                cache.ln2_inv_std[i],
                &self.ln2_g,
                &mut grads.ln2_g,
                &mut grads.ln2_b,
            );
            // Residual path
            for d in 0..ATTN_D_MODEL {
                dh1[i][d] += d_res2[d];
            }
            // FFN W2, b2
            let mut d_act = [0.0_f64; ATTN_D_FF];
            for d in 0..ATTN_D_MODEL {
                let dy = d_res2[d];
                grads.ff_b2[d] += dy;
                let row = d * ATTN_D_FF;
                for (m, da) in d_act.iter_mut().enumerate() {
                    grads.ff_w2[row + m] += dy * cache.ff_act[i][m];
                    *da += dy * self.ff_w2[row + m];
                }
            }
            // SiLU + FFN W1, b1
            for (m, &da) in d_act.iter().enumerate() {
                let d_pre = da * silu_deriv(cache.ff_pre[i][m]);
                grads.ff_b1[m] += d_pre;
                let row = m * ATTN_D_MODEL;
                for d in 0..ATTN_D_MODEL {
                    grads.ff_w1[row + d] += d_pre * cache.h1[i][d];
                    dh1[i][d] += d_pre * self.ff_w1[row + d];
                }
            }
        }

        // Backward through LayerNorm 1 + Residual + W_O
        let mut d_concat = vec![[0.0_f64; ATTN_D_MODEL]; t_len];
        let mut dx_in = vec![[0.0_f64; ATTN_D_MODEL]; t_len];
        for i in 0..t_len {
            let d_res1 = layer_norm_backward(
                &dh1[i],
                &cache.ln1_xhat[i],
                cache.ln1_inv_std[i],
                &self.ln1_g,
                &mut grads.ln1_g,
                &mut grads.ln1_b,
            );
            for d in 0..ATTN_D_MODEL {
                dx_in[i][d] += d_res1[d];
            }
            d_concat[i] = mat_vec_16_backward(&self.w_o, &cache.concat[i], &d_res1, &mut grads.w_o);
        }

        // Backward through Multi-Head Scaled Dot-Product Self-Attention (§3.2.1 & §3.2.2)
        let scale = 1.0 / (ATTN_D_HEAD as f64).sqrt();
        let mut dq = vec![[0.0_f64; ATTN_D_MODEL]; t_len];
        let mut dk = vec![[0.0_f64; ATTN_D_MODEL]; t_len];
        let mut dv = vec![[0.0_f64; ATTN_D_MODEL]; t_len];

        for h in 0..ATTN_N_HEADS {
            let off = h * ATTN_D_HEAD;
            for i in 0..t_len {
                let j_limit = if cache.causal { i + 1 } else { t_len };
                let mut d_attn = vec![0.0_f64; j_limit];
                for j in 0..j_limit {
                    let w = cache.attn_weights[h][i][j];
                    let mut dot = 0.0;
                    for d in 0..ATTN_D_HEAD {
                        dv[j][off + d] += w * d_concat[i][off + d];
                        dot += d_concat[i][off + d] * cache.v[j][off + d];
                    }
                    d_attn[j] = dot;
                }
                let mut sum_wa = 0.0;
                for j in 0..j_limit {
                    sum_wa += cache.attn_weights[h][i][j] * d_attn[j];
                }
                for j in 0..j_limit {
                    let d_score = cache.attn_weights[h][i][j] * (d_attn[j] - sum_wa) * scale;
                    for d in 0..ATTN_D_HEAD {
                        dq[i][off + d] += d_score * cache.k[j][off + d];
                        dk[j][off + d] += d_score * cache.q[i][off + d];
                    }
                }
            }
        }

        for i in 0..t_len {
            let dx_q = mat_vec_16_backward(&self.w_q, &cache.x_in[i], &dq[i], &mut grads.w_q);
            let dx_k = mat_vec_16_backward(&self.w_k, &cache.x_in[i], &dk[i], &mut grads.w_k);
            let dx_v = mat_vec_16_backward(&self.w_v, &cache.x_in[i], &dv[i], &mut grads.w_v);
            for d in 0..ATTN_D_MODEL {
                dx_in[i][d] += dx_q[d] + dx_k[d] + dx_v[d];
            }
        }
        dx_in
    }

    pub fn apply_grads(&mut self, grads: &TransformerBlockGrads, lr: f64, wd: f64) {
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
        step_mat(&mut self.w_q, &grads.w_q);
        step_mat(&mut self.w_k, &grads.w_k);
        step_mat(&mut self.w_v, &grads.w_v);
        step_mat(&mut self.w_o, &grads.w_o);
        step_vec(&mut self.ln1_g, &grads.ln1_g);
        step_vec(&mut self.ln1_b, &grads.ln1_b);
        step_mat(&mut self.ff_w1, &grads.ff_w1);
        step_vec(&mut self.ff_b1, &grads.ff_b1);
        step_mat(&mut self.ff_w2, &grads.ff_w2);
        step_vec(&mut self.ff_b2, &grads.ff_b2);
        step_vec(&mut self.ln2_g, &grads.ln2_g);
        step_vec(&mut self.ln2_b, &grads.ln2_b);
        step_vec(&mut self.pool_q, &grads.pool_q);
    }
}

// ============================================================================
// 2. CrowdCrossAttentionRouter (Vaswani et al., 2017 §3.2.3, 1,885 params, #18)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrossAttentionRoutingOutput {
    /// 对每条历史候选消息的 4 头融合注意力分布（严格归一 `sum == 1.0`）。
    pub attention_weights: Vec<f64>,
    /// 4 个专用注意力头（语义/人物/直呼/问答）各自的融合门控权重。
    pub head_gates: [f64; ATTN_N_HEADS],
    /// 注意力得分最高的历史消息索引与峰值置信度。
    pub best_idx: Option<usize>,
    pub best_weight: f64,
    /// Cross-Attention 融合上下文向量（供下游或诊断观察）。
    pub context_16: [f64; ATTN_D_MODEL],
    /// 交叉注意力问答闭环头预测的「该新消息正在实质性回答历史未答提问」概率。
    pub qa_resolution_prob: f64,
}

/// 第 18 个纯 Rust 神经网络：群聊多头交叉注意力回复图路由网（1,885 参数）。
///
/// 对齐 *Attention Is All You Need* §3.2.3 Multi-Head Cross-Attention：
/// - `Q = 新入站群消息表征`（16 维语义 + 角色/提问/回答/提及特征）
/// - `K, V = 近期群聊历史消息序列`（各带 Δt 连续时间编码 + 同人/问答状态）
/// - 4 个独立注意力头分别聚焦语义话题、同发言人/互聊交替、直呼关联、问答闭环，
///   输出平滑注意力分布 $\alpha_{i,j}$ 直接决定回复线程归属。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrowdCrossAttentionRouter {
    pub w_q: Vec<f64>,
    pub w_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub ln_g: Vec<f64>,
    pub ln_b: Vec<f64>,
    pub ff_w1: Vec<f64>,
    pub ff_b1: Vec<f64>,
    pub ff_w2: Vec<f64>,
    pub ff_b2: Vec<f64>,
    pub head_gate: Vec<f64>,
    pub qa_w: Vec<f64>,
    pub qa_b: f64,
    pub model_version: u64,
    #[serde(default)]
    pub total_routes: u64,
}

#[derive(Clone, Debug)]
pub struct CrossRouterGrads {
    pub w_q: Vec<f64>,
    pub w_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub ln_g: Vec<f64>,
    pub ln_b: Vec<f64>,
    pub ff_w1: Vec<f64>,
    pub ff_b1: Vec<f64>,
    pub ff_w2: Vec<f64>,
    pub ff_b2: Vec<f64>,
    pub head_gate: Vec<f64>,
    pub qa_w: Vec<f64>,
    pub qa_b: f64,
}

impl CrossRouterGrads {
    pub fn zeros() -> Self {
        Self {
            w_q: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            w_k: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            w_v: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            w_o: vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL],
            ln_g: vec![0.0; ATTN_D_MODEL],
            ln_b: vec![0.0; ATTN_D_MODEL],
            ff_w1: vec![0.0; CROSS_D_FF * ATTN_D_MODEL],
            ff_b1: vec![0.0; CROSS_D_FF],
            ff_w2: vec![0.0; ATTN_D_MODEL * CROSS_D_FF],
            ff_b2: vec![0.0; ATTN_D_MODEL],
            head_gate: vec![0.0; ATTN_N_HEADS],
            qa_w: vec![0.0; ATTN_D_MODEL],
            qa_b: 0.0,
        }
    }
}

impl Default for CrowdCrossAttentionRouter {
    fn default() -> Self {
        Self::bootstrapped(2026_1222)
    }
}

impl CrowdCrossAttentionRouter {
    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed.max(1);
        let sc = (1.0 / (ATTN_D_MODEL as f64)).sqrt() * 0.7;
        // 用近单位初始化使 4 个头从冷启动即对同维语义/结构对齐具备良好几何初值
        let mut init_near_eye = |scale: f64| -> Vec<f64> {
            let mut m = vec![0.0; ATTN_D_MODEL * ATTN_D_MODEL];
            for i in 0..ATTN_D_MODEL {
                for j in 0..ATTN_D_MODEL {
                    let eye = if i == j { 0.85 } else { 0.0 };
                    m[i * ATTN_D_MODEL + j] = eye + next_rand_signed(&mut s) * scale;
                }
            }
            m
        };
        let sc_ff1 = (2.0 / (ATTN_D_MODEL + CROSS_D_FF) as f64).sqrt();
        let sc_ff2 = (2.0 / (CROSS_D_FF + ATTN_D_MODEL) as f64).sqrt() * 0.7;
        Self {
            w_q: init_near_eye(0.18),
            w_k: init_near_eye(0.18),
            w_v: (0..ATTN_D_MODEL * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc)
                .collect(),
            w_o: (0..ATTN_D_MODEL * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc)
                .collect(),
            ln_g: vec![1.0; ATTN_D_MODEL],
            ln_b: vec![0.0; ATTN_D_MODEL],
            ff_w1: (0..CROSS_D_FF * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc_ff1)
                .collect(),
            ff_b1: vec![0.0; CROSS_D_FF],
            ff_w2: (0..ATTN_D_MODEL * CROSS_D_FF)
                .map(|_| next_rand_signed(&mut s) * sc_ff2)
                .collect(),
            ff_b2: vec![0.0; ATTN_D_MODEL],
            head_gate: vec![0.35, 0.20, 0.15, 0.30],
            qa_w: (0..ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * 0.25)
                .collect(),
            qa_b: -0.2,
            model_version: 1,
            total_routes: 0,
        }
    }

    pub fn param_count(&self) -> usize {
        self.w_q.len()
            + self.w_k.len()
            + self.w_v.len()
            + self.w_o.len()
            + self.ln_g.len()
            + self.ln_b.len()
            + self.ff_w1.len()
            + self.ff_b1.len()
            + self.ff_w2.len()
            + self.ff_b2.len()
            + self.head_gate.len()
            + self.qa_w.len()
            + 1
    }

    /// 用合成穿插群聊回复图样本（含 `∅` 新开线程空槽）预训练 4 头交叉注意力：
    /// 学会把语义匹配 / 同参与者 / 点名 / 问答配对精准指向正确父线程，把无关新话题精准路由到 `∅` 空槽。
    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let mut s = seed.wrapping_add(991).max(1);
        let mut dataset = Vec::new();
        for case_idx in 0..48 {
            // 3 个候选：0, 1 为历史线程，2 为 `∅` 新开线程空槽
            let mut cands = [[0.0_f64; ATTN_D_MODEL]; 3];
            for cand in cands.iter_mut().take(2) {
                for v in cand.iter_mut().take(12) {
                    *v = next_rand_signed(&mut s) * 0.55;
                }
            }
            // 空槽 ∅（无语义、无结构匹配，固定在 dim 15 携带新话题基线门槛 0.42）
            cands[2][15] = 0.42;

            let mode = case_idx % 4;
            let mut q = [0.0_f64; ATTN_D_MODEL];
            q[13] = 1.0;
            q[15] = 1.0;

            let (target, y_qa) = match mode {
                // 模式 0：语义 + 问答闭环指向线程 0
                0 => {
                    for d in 0..12 {
                        q[d] = cands[0][d] + next_rand_signed(&mut s) * 0.10;
                    }
                    cands[0][12] = 1.0;
                    cands[0][15] = 0.85;
                    q[12] = 1.0;
                    (0usize, 1.0)
                }
                // 模式 1：双人互聊 / 显式点名指向线程 1
                1 => {
                    for d in 0..12 {
                        q[d] = cands[1][d] * 0.6 + next_rand_signed(&mut s) * 0.15;
                    }
                    cands[1][13] = 1.0;
                    cands[1][15] = 0.60;
                    (1usize, 0.0)
                }
                // 模式 2：直呼芸汐指向含芸汐线程 0
                2 => {
                    for d in 0..12 {
                        q[d] = cands[0][d] * 0.5 + next_rand_signed(&mut s) * 0.15;
                    }
                    cands[0][14] = 1.0;
                    cands[0][15] = 0.55;
                    q[14] = 1.0;
                    (0usize, 0.0)
                }
                // 模式 3：全新无关话题 → 路由至空槽 ∅（index 2）
                _ => {
                    for v in q.iter_mut().take(12) {
                        *v = next_rand_signed(&mut s) * 0.50;
                    }
                    // 确保与线程 0/1 语义正交且结构通道为 0
                    for cand in cands.iter_mut().take(2) {
                        for d in 0..12 {
                            cand[d] = -0.35 * q[d];
                        }
                    }
                    (2usize, 0.0)
                }
            };
            dataset.push((q, cands.to_vec(), target, y_qa));
        }
        for epoch in 0..40 {
            let lr = 0.08 * (1.0 - (epoch as f64) / 56.0);
            for (q, cands, target, y_qa) in &dataset {
                let _ = net.train_step(q, cands, *target, *y_qa, lr, 2e-4);
            }
        }
        net
    }

    pub fn route(
        &self,
        query: &[f64; ATTN_D_MODEL],
        candidates: &[[f64; ATTN_D_MODEL]],
    ) -> CrossAttentionRoutingOutput {
        if candidates.is_empty() {
            return CrossAttentionRoutingOutput {
                attention_weights: Vec::new(),
                head_gates: [0.25; ATTN_N_HEADS],
                best_idx: None,
                best_weight: 0.0,
                context_16: *query,
                qa_resolution_prob: 0.0,
            };
        }
        let m = candidates.len();
        let q = mat_vec_16(&self.w_q, query);
        let ks: Vec<[f64; ATTN_D_MODEL]> = candidates
            .iter()
            .map(|c| mat_vec_16(&self.w_k, c))
            .collect();
        let vs: Vec<[f64; ATTN_D_MODEL]> = candidates
            .iter()
            .map(|c| mat_vec_16(&self.w_v, c))
            .collect();

        // Head gates softmax
        let max_g = self
            .head_gate
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let mut head_gates = [0.0_f64; ATTN_N_HEADS];
        let mut sum_g = 0.0;
        for h in 0..ATTN_N_HEADS {
            let e = (self.head_gate[h] - max_g).exp();
            head_gates[h] = e;
            sum_g += e;
        }
        for g in &mut head_gates {
            *g /= sum_g.max(1e-12);
        }

        let scale = 1.0 / (ATTN_D_HEAD as f64).sqrt();
        let mut attn_weights = vec![0.0_f64; m];
        let mut concat = [0.0_f64; ATTN_D_MODEL];

        for h in 0..ATTN_N_HEADS {
            let off = h * ATTN_D_HEAD;
            let mut scores = vec![0.0_f64; m];
            let mut max_s = f64::NEG_INFINITY;
            for (j, sc) in scores.iter_mut().enumerate() {
                let mut dot = 0.0;
                for d in 0..ATTN_D_HEAD {
                    dot += q[off + d] * ks[j][off + d];
                }
                *sc = dot * scale;
                if *sc > max_s {
                    max_s = *sc;
                }
            }
            let mut sum_e = 0.0;
            let mut probs = vec![0.0_f64; m];
            for j in 0..m {
                let e = (scores[j] - max_s).exp();
                probs[j] = e;
                sum_e += e;
            }
            let inv = 1.0 / sum_e.max(1e-12);
            for j in 0..m {
                probs[j] *= inv;
                attn_weights[j] += head_gates[h] * probs[j];
                for d in 0..ATTN_D_HEAD {
                    concat[off + d] += probs[j] * vs[j][off + d];
                }
            }
        }

        let proj = mat_vec_16(&self.w_o, &concat);
        let mut res = [0.0_f64; ATTN_D_MODEL];
        for d in 0..ATTN_D_MODEL {
            res[d] = query[d] + proj[d];
        }
        let (h1, _, _) = layer_norm_forward(&res, &self.ln_g, &self.ln_b);

        let mut ff_act = [0.0_f64; CROSS_D_FF];
        for (i, act) in ff_act.iter_mut().enumerate() {
            let mut s = self.ff_b1[i];
            let row = i * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                s += self.ff_w1[row + d] * h1[d];
            }
            *act = silu(s);
        }
        let mut ctx = [0.0_f64; ATTN_D_MODEL];
        for d in 0..ATTN_D_MODEL {
            let mut s = self.ff_b2[d];
            let row = d * CROSS_D_FF;
            for (i, &ai) in ff_act.iter().enumerate() {
                s += self.ff_w2[row + i] * ai;
            }
            ctx[d] = h1[d] + s;
        }
        let qa_logit = self.qa_b
            + self
                .qa_w
                .iter()
                .zip(&ctx)
                .map(|(&w, &c)| w * c)
                .sum::<f64>();
        let qa_resolution_prob = sigmoid(qa_logit);

        let mut best_idx = None;
        let mut best_weight = -1.0;
        for (j, &w) in attn_weights.iter().enumerate() {
            if w > best_weight {
                best_weight = w;
                best_idx = Some(j);
            }
        }

        CrossAttentionRoutingOutput {
            attention_weights: attn_weights,
            head_gates,
            best_idx,
            best_weight: best_weight.max(0.0),
            context_16: ctx,
            qa_resolution_prob,
        }
    }

    /// 精确解析交叉熵（父线程指向）+ BCE（问答闭环）反向传播梯度。
    pub fn loss_and_grads(
        &self,
        query: &[f64; ATTN_D_MODEL],
        candidates: &[[f64; ATTN_D_MODEL]],
        target_idx: usize,
        y_qa: f64,
    ) -> (f64, CrossRouterGrads) {
        let mut grads = CrossRouterGrads::zeros();
        let m = candidates.len();
        if m == 0 || target_idx >= m {
            return (0.0, grads);
        }

        let q = mat_vec_16(&self.w_q, query);
        let ks: Vec<[f64; ATTN_D_MODEL]> = candidates
            .iter()
            .map(|c| mat_vec_16(&self.w_k, c))
            .collect();
        let vs: Vec<[f64; ATTN_D_MODEL]> = candidates
            .iter()
            .map(|c| mat_vec_16(&self.w_v, c))
            .collect();

        let max_g = self
            .head_gate
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let mut head_gates = [0.0_f64; ATTN_N_HEADS];
        let mut sum_g = 0.0;
        for h in 0..ATTN_N_HEADS {
            let e = (self.head_gate[h] - max_g).exp();
            head_gates[h] = e;
            sum_g += e;
        }
        for g in &mut head_gates {
            *g /= sum_g.max(1e-12);
        }

        let scale = 1.0 / (ATTN_D_HEAD as f64).sqrt();
        let mut head_probs = vec![vec![0.0_f64; m]; ATTN_N_HEADS];
        let mut attn_weights = vec![0.0_f64; m];
        let mut concat = [0.0_f64; ATTN_D_MODEL];

        for h in 0..ATTN_N_HEADS {
            let off = h * ATTN_D_HEAD;
            let mut scores = vec![0.0_f64; m];
            let mut max_s = f64::NEG_INFINITY;
            for (j, sc) in scores.iter_mut().enumerate() {
                let mut dot = 0.0;
                for d in 0..ATTN_D_HEAD {
                    dot += q[off + d] * ks[j][off + d];
                }
                *sc = dot * scale;
                if *sc > max_s {
                    max_s = *sc;
                }
            }
            let mut sum_e = 0.0;
            for j in 0..m {
                let e = (scores[j] - max_s).exp();
                head_probs[h][j] = e;
                sum_e += e;
            }
            let inv = 1.0 / sum_e.max(1e-12);
            for j in 0..m {
                head_probs[h][j] *= inv;
                attn_weights[j] += head_gates[h] * head_probs[h][j];
                for d in 0..ATTN_D_HEAD {
                    concat[off + d] += head_probs[h][j] * vs[j][off + d];
                }
            }
        }

        let proj = mat_vec_16(&self.w_o, &concat);
        let mut res = [0.0_f64; ATTN_D_MODEL];
        for d in 0..ATTN_D_MODEL {
            res[d] = query[d] + proj[d];
        }
        let (h1, ln_xhat, ln_inv_std) = layer_norm_forward(&res, &self.ln_g, &self.ln_b);

        let mut ff_pre = [0.0_f64; CROSS_D_FF];
        let mut ff_act = [0.0_f64; CROSS_D_FF];
        for i in 0..CROSS_D_FF {
            let mut s = self.ff_b1[i];
            let row = i * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                s += self.ff_w1[row + d] * h1[d];
            }
            ff_pre[i] = s;
            ff_act[i] = silu(s);
        }
        let mut ctx = [0.0_f64; ATTN_D_MODEL];
        for d in 0..ATTN_D_MODEL {
            let mut s = self.ff_b2[d];
            let row = d * CROSS_D_FF;
            for (i, &ai) in ff_act.iter().enumerate() {
                s += self.ff_w2[row + i] * ai;
            }
            ctx[d] = h1[d] + s;
        }

        let qa_logit = self.qa_b
            + self
                .qa_w
                .iter()
                .zip(&ctx)
                .map(|(&w, &c)| w * c)
                .sum::<f64>();
        let p_qa = sigmoid(qa_logit);
        let yqa = y_qa.clamp(0.0, 1.0);
        let p_target = attn_weights[target_idx].clamp(1e-9, 1.0);
        let p_qa_c = p_qa.clamp(1e-9, 1.0 - 1e-9);
        let loss_route = -p_target.ln();
        let loss_qa = 0.5 * -(yqa * p_qa_c.ln() + (1.0 - yqa) * (1.0 - p_qa_c).ln());
        let loss = loss_route + loss_qa;

        // 1. Backprop QA head -> ctx -> FFN -> LN -> W_O -> concat
        let d_qa_logit = 0.5 * (p_qa - yqa);
        grads.qa_b = d_qa_logit;
        let mut d_ctx = [0.0_f64; ATTN_D_MODEL];
        for d in 0..ATTN_D_MODEL {
            grads.qa_w[d] = d_qa_logit * ctx[d];
            d_ctx[d] = d_qa_logit * self.qa_w[d];
        }

        let mut d_h1 = d_ctx;
        let mut d_ff_act = [0.0_f64; CROSS_D_FF];
        for d in 0..ATTN_D_MODEL {
            let dy = d_ctx[d];
            grads.ff_b2[d] += dy;
            let row = d * CROSS_D_FF;
            for (i, da) in d_ff_act.iter_mut().enumerate() {
                grads.ff_w2[row + i] += dy * ff_act[i];
                *da += dy * self.ff_w2[row + i];
            }
        }
        for (i, &da) in d_ff_act.iter().enumerate() {
            let d_pre = da * silu_deriv(ff_pre[i]);
            grads.ff_b1[i] += d_pre;
            let row = i * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                grads.ff_w1[row + d] += d_pre * h1[d];
                d_h1[d] += d_pre * self.ff_w1[row + d];
            }
        }
        let d_res = layer_norm_backward(
            &d_h1,
            &ln_xhat,
            ln_inv_std,
            &self.ln_g,
            &mut grads.ln_g,
            &mut grads.ln_b,
        );
        let d_concat = mat_vec_16_backward(&self.w_o, &concat, &d_res, &mut grads.w_o);

        // 2. Backprop routing loss + concat path -> head_gates, Q, K, V
        let d_attn_target = -1.0 / p_target;
        let mut d_head_gates = [0.0_f64; ATTN_N_HEADS];
        let mut dq = [0.0_f64; ATTN_D_MODEL];
        let mut dks = vec![[0.0_f64; ATTN_D_MODEL]; m];
        let mut dvs = vec![[0.0_f64; ATTN_D_MODEL]; m];

        for h in 0..ATTN_N_HEADS {
            let off = h * ATTN_D_HEAD;
            d_head_gates[h] = d_attn_target * head_probs[h][target_idx];
            let mut d_hp = vec![0.0_f64; m];
            d_hp[target_idx] += d_attn_target * head_gates[h];
            for j in 0..m {
                let mut dot = 0.0;
                for d in 0..ATTN_D_HEAD {
                    dvs[j][off + d] += head_probs[h][j] * d_concat[off + d];
                    dot += d_concat[off + d] * vs[j][off + d];
                }
                d_hp[j] += dot;
            }
            let sum_ph: f64 = (0..m).map(|j| head_probs[h][j] * d_hp[j]).sum();
            for j in 0..m {
                let d_score = head_probs[h][j] * (d_hp[j] - sum_ph) * scale;
                for d in 0..ATTN_D_HEAD {
                    dq[off + d] += d_score * ks[j][off + d];
                    dks[j][off + d] += d_score * q[off + d];
                }
            }
        }

        let sum_gd: f64 = (0..ATTN_N_HEADS)
            .map(|h| head_gates[h] * d_head_gates[h])
            .sum();
        for h in 0..ATTN_N_HEADS {
            grads.head_gate[h] = head_gates[h] * (d_head_gates[h] - sum_gd);
        }

        let _ = mat_vec_16_backward(&self.w_q, query, &dq, &mut grads.w_q);
        for j in 0..m {
            let _ = mat_vec_16_backward(&self.w_k, &candidates[j], &dks[j], &mut grads.w_k);
            let _ = mat_vec_16_backward(&self.w_v, &candidates[j], &dvs[j], &mut grads.w_v);
        }

        (loss, grads)
    }

    pub fn train_step(
        &mut self,
        query: &[f64; ATTN_D_MODEL],
        candidates: &[[f64; ATTN_D_MODEL]],
        target_idx: usize,
        y_qa: f64,
        lr: f64,
        wd: f64,
    ) -> f64 {
        let (loss, g) = self.loss_and_grads(query, candidates, target_idx, y_qa);
        let step_mat = |w: &mut [f64], gr: &[f64]| {
            for (wi, &gi) in w.iter_mut().zip(gr) {
                *wi -= lr * (gi.clamp(-4.0, 4.0) + wd * *wi);
            }
        };
        let step_vec = |b: &mut [f64], gr: &[f64]| {
            for (bi, &gi) in b.iter_mut().zip(gr) {
                *bi -= lr * gi.clamp(-4.0, 4.0);
            }
        };
        step_mat(&mut self.w_q, &g.w_q);
        step_mat(&mut self.w_k, &g.w_k);
        step_mat(&mut self.w_v, &g.w_v);
        step_mat(&mut self.w_o, &g.w_o);
        step_vec(&mut self.ln_g, &g.ln_g);
        step_vec(&mut self.ln_b, &g.ln_b);
        step_mat(&mut self.ff_w1, &g.ff_w1);
        step_vec(&mut self.ff_b1, &g.ff_b1);
        step_mat(&mut self.ff_w2, &g.ff_w2);
        step_vec(&mut self.ff_b2, &g.ff_b2);
        step_vec(&mut self.head_gate, &g.head_gate);
        step_vec(&mut self.qa_w, &g.qa_w);
        self.qa_b -= lr * g.qa_b.clamp(-4.0, 4.0);
        loss
    }
}

static GLOBAL_CROWD_CROSS_ATTN: OnceLock<RwLock<CrowdCrossAttentionRouter>> = OnceLock::new();

pub fn shared_crowd_cross_attention() -> &'static RwLock<CrowdCrossAttentionRouter> {
    GLOBAL_CROWD_CROSS_ATTN.get_or_init(|| RwLock::new(CrowdCrossAttentionRouter::default()))
}

pub fn sync_global_crowd_cross_attention(router: &CrowdCrossAttentionRouter) {
    if let Ok(mut guard) = shared_crowd_cross_attention().write() {
        *guard = router.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scalar_obj(
        block: &TransformerEncoderBlock,
        seq: &[[f64; ATTN_D_MODEL]],
        causal: bool,
        last: bool,
    ) -> f64 {
        let p = block.encode_pooled(seq, true, causal, last);
        p.iter()
            .enumerate()
            .map(|(i, &v)| v * ((i as f64 + 1.0) * 0.17 - 0.8))
            .sum()
    }

    #[test]
    fn transformer_encoder_analytical_gradients_match_finite_differences() {
        let block = TransformerEncoderBlock::init_seeded(77);
        assert_eq!(block.param_count(), TRANSFORMER_BLOCK_PARAM_COUNT);
        let seq = vec![
            [
                0.2, -0.3, 0.5, 0.1, -0.4, 0.6, -0.1, 0.2, 0.3, -0.2, 0.4, -0.5, 0.1, 0.2, -0.3,
                0.4,
            ],
            [
                -0.4, 0.5, -0.2, 0.3, 0.6, -0.1, 0.4, -0.3, -0.2, 0.5, -0.1, 0.3, 0.2, -0.4, 0.5,
                -0.2,
            ],
            [
                0.3, 0.1, -0.4, -0.2, 0.2, 0.5, -0.3, 0.4, 0.1, -0.5, 0.2, 0.4, -0.3, 0.1, 0.2,
                -0.4,
            ],
        ];
        let mut d_pooled = [0.0_f64; ATTN_D_MODEL];
        for (i, d) in d_pooled.iter_mut().enumerate() {
            *d = (i as f64 + 1.0) * 0.17 - 0.8;
        }

        for &(causal, last) in &[(false, false), (true, true)] {
            let cache = block.forward_with_cache(&seq, true, causal, last);
            let mut g = TransformerBlockGrads::zeros();
            block.backward_from_pooled_grad(&cache, &d_pooled, &mut g);
            let eps = 1e-5;

            macro_rules! check_param {
                ($field:ident, $idxs:expr) => {
                    for idx in $idxs {
                        let mut p = block.clone();
                        let mut m = block.clone();
                        p.$field[idx] += eps;
                        m.$field[idx] -= eps;
                        let num = (scalar_obj(&p, &seq, causal, last)
                            - scalar_obj(&m, &seq, causal, last))
                            / (2.0 * eps);
                        assert!(
                            (g.$field[idx] - num).abs() < 1e-5,
                            "mismatch in {}[{}] (causal={}, last={}): ana={} num={}",
                            stringify!($field),
                            idx,
                            causal,
                            last,
                            g.$field[idx],
                            num
                        );
                    }
                };
            }

            check_param!(w_q, [0usize, 37, 145, 255]);
            check_param!(w_k, [1usize, 48, 160, 254]);
            check_param!(w_v, [2usize, 63, 180, 250]);
            check_param!(w_o, [3usize, 80, 200, 255]);
            check_param!(ln1_g, [0usize, 7, 15]);
            check_param!(ln1_b, [0usize, 8, 15]);
            check_param!(ff_w1, [0usize, 120, 350, 511]);
            check_param!(ff_b1, [0usize, 15, 31]);
            check_param!(ff_w2, [0usize, 100, 400, 511]);
            check_param!(ff_b2, [0usize, 9, 15]);
            check_param!(ln2_g, [0usize, 6, 15]);
            check_param!(ln2_b, [0usize, 11, 15]);
            check_param!(pool_q, [0usize, 5, 15]);
        }
    }

    #[test]
    fn last_query_preserves_the_entire_causal_prefix() {
        let block = TransformerEncoderBlock::init_seeded(571);
        let mut seed = 143;
        let tokens: Vec<_> = (0..32)
            .map(|_| std::array::from_fn(|_| next_rand_signed(&mut seed)))
            .collect();
        for n in [0, 1, 2, 8, 17, 32] {
            for position in [false, true] {
                let prefix = &tokens[..n];
                let expected = block
                    .forward_with_cache(prefix, position, true, true)
                    .pooled;
                assert_eq!(block.encode_causal_last(prefix, position), expected);
            }
        }
    }

    #[test]
    fn causal_attention_mask_strictly_blocks_future_token_leakage() {
        let block = TransformerEncoderBlock::init_seeded(123);
        let seq_a = vec![
            [0.3; ATTN_D_MODEL],
            [-0.4; ATTN_D_MODEL],
            [0.1; ATTN_D_MODEL],
        ];
        let mut seq_b = seq_a.clone();
        seq_b[2] = [9.0; ATTN_D_MODEL]; // 剧烈篡改未来第 3 个 token

        let ca = block.forward_with_cache(&seq_a, true, true, true);
        let cb = block.forward_with_cache(&seq_b, true, true, true);
        for t in 0..2 {
            for d in 0..ATTN_D_MODEL {
                assert!(
                    (ca.h2[t][d] - cb.h2[t][d]).abs() < 1e-12,
                    "causal leakage at pos {t} dim {d}"
                );
            }
        }
    }

    #[test]
    fn cross_attention_router_analytical_gradients_match_finite_differences() {
        let router = CrowdCrossAttentionRouter::init_seeded(88);
        assert_eq!(router.param_count(), CROWD_CROSS_ATTN_PARAM_COUNT);
        let q = [
            0.2, -0.1, 0.4, 0.3, -0.5, 0.2, 0.1, -0.3, 0.6, -0.2, 0.3, -0.1, 0.8, 0.0, 0.2, 0.9,
        ];
        let cands = vec![
            [
                -0.3, 0.4, -0.2, 0.1, 0.5, -0.3, 0.2, 0.4, -0.1, 0.3, -0.4, 0.2, 0.0, 0.0, 0.0, 0.5,
            ],
            [
                0.25, -0.15, 0.38, 0.28, -0.48, 0.22, 0.12, -0.28, 0.55, -0.18, 0.28, -0.08, 0.9,
                0.0, 0.2, 0.85,
            ],
            [
                0.1, 0.2, 0.1, -0.5, 0.1, 0.4, -0.6, 0.1, -0.2, 0.5, 0.1, -0.3, 0.0, 0.8, 0.0, 0.3,
            ],
        ];
        let (_, g) = router.loss_and_grads(&q, &cands, 1, 1.0);
        let eps = 1e-5;

        macro_rules! check_c {
            ($field:ident, $idxs:expr) => {
                for idx in $idxs {
                    let mut p = router.clone();
                    let mut m = router.clone();
                    p.$field[idx] += eps;
                    m.$field[idx] -= eps;
                    let num = (p.loss_and_grads(&q, &cands, 1, 1.0).0
                        - m.loss_and_grads(&q, &cands, 1, 1.0).0)
                        / (2.0 * eps);
                    assert!(
                        (g.$field[idx] - num).abs() < 1e-5,
                        "mismatch in {}[{}]: ana={} num={}",
                        stringify!($field),
                        idx,
                        g.$field[idx],
                        num
                    );
                }
            };
        }

        check_c!(w_q, [0usize, 50, 177, 255]);
        check_c!(w_k, [1usize, 66, 188, 254]);
        check_c!(w_v, [2usize, 77, 199, 250]);
        check_c!(w_o, [3usize, 88, 211, 255]);
        check_c!(ln_g, [0usize, 7, 15]);
        check_c!(ln_b, [0usize, 8, 15]);
        check_c!(ff_w1, [0usize, 100, 300, 383]);
        check_c!(ff_b1, [0usize, 11, 23]);
        check_c!(ff_w2, [0usize, 120, 310, 383]);
        check_c!(ff_b2, [0usize, 7, 15]);
        check_c!(head_gate, [0usize, 1, 2, 3]);
        check_c!(qa_w, [0usize, 8, 15]);

        let mut p = router.clone();
        let mut m = router.clone();
        p.qa_b += eps;
        m.qa_b -= eps;
        let num = (p.loss_and_grads(&q, &cands, 1, 1.0).0 - m.loss_and_grads(&q, &cands, 1, 1.0).0)
            / (2.0 * eps);
        assert!((g.qa_b - num).abs() < 1e-5);
    }
}
