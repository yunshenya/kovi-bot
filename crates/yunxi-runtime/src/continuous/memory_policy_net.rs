// SPDX-License-Identifier: GPL-3.0-only
//! #25 行为记忆交叉注意力 FiLM 调制网（`NeuralMemoryPolicyModulator`，3,095 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐（让记忆不再只是给大模型看的 RAG 文本，而是直接改写她的情绪、韵律、习惯与动作决策）：
//! 1. **Attention Is All You Need（Vaswani et al., 2017）§3.2 多头交叉注意力**：
//!    以当前实时情境与关系态作 Query，在 4 头交叉注意力（含可学习 `null_token` 零偏置逃生槽）下
//!    扫描海马体 `#5` 隔离作用域内 Top-K 记忆痕（语义 16 维 + 躯体效价/唤醒 + 动作类别 + 真实奖惩回执 + 相关性），
//!    让「发不发语音 / 开不开口 / 查不查工具 / 主不主动找人」各自聚焦对应的历史记忆；
//! 2. **Damasio 躯体标记假说（Somatic Marker Hypothesis, 1994）**：
//!    召回带情绪印记的往事时，直接输出连续躯体效价/唤醒偏移 $(\Delta v_{\text{mem}}, \Delta a_{\text{mem}})$
//!    注入 `#6` 多巴胺 Critic 与 `#22` 生物节律 ODE，让回忆本身真实牵动情绪而非文字硬演；
//! 3. **Neural Episodic Control（Pritzel et al., DeepMind ICML 2017）**：
//!    把 4 头注意力权重加权读出的历史动作-后果 $\Delta Q_{\text{ep}}(s, a)$ 与神经策略头融合，
//!    实现**单次体验立刻改行为（One-Shot Behavioral Adaptation）**——说一遍“凌晨别发语音”或一次被嫌吵，
//!    下一次相似场景立即压低对应动作偏好，无需等几十轮梯度下降；
//! 4. **FiLM 条件化神经调制（Perez et al., AAAI 2018）**：
//!    输出 16 维仿射调制门控 $(\boldsymbol{\gamma}, \boldsymbol{\beta})$，以
//!    $\mathbf{h}' = (1 + \boldsymbol{\gamma}) \odot \mathbf{h} + \boldsymbol{\beta}$
//!    直接调制 `#10 NeuralProsodyNet` 隐藏层，让同一套权重随记忆与关系自然涌现千人千面的语气与节奏。

#![allow(clippy::needless_range_loop)]

use super::hopfield_memory::{EpisodicActionKind, HOPFIELD_LATENT, MemoryTrace};
use super::neural_expression::PROSODY_HIDDEN;
use super::relational_schema_net::RelationalSchemaProfile;
use serde::{Deserialize, Serialize};

pub const MP_D_MODEL: usize = 16;
pub const MP_N_HEADS: usize = 4;
pub const MP_D_HEAD: usize = MP_D_MODEL / MP_N_HEADS; // 4
pub const MP_QUERY_IN: usize = 16; // [state_10, rel_traits_4, has_memories, avg_relevance]
pub const MP_MEM_IN: usize = HOPFIELD_LATENT + 10; // 26 = [key_16, val, aro, action_onehot_5, reward, observed, relevance]
pub const MP_MLP_IN: usize = MP_D_MODEL + 4 + 4; // 24 = [attn_ln_16, rel_traits_4, nec_somatic_4]
pub const MP_MLP_HIDDEN: usize = 24;
pub const MP_ACTION_SLOTS: usize = 5; // [Speak, StayQuiet, SendVoice, UseTool, ProactiveOutreach]
pub const MP_OUT_DIM: usize = PROSODY_HIDDEN * 2 + MP_ACTION_SLOTS + 2; // 16 + 16 + 5 + 2 = 39

pub const MEMORY_POLICY_PARAM_COUNT: usize = (MP_D_MODEL * MP_QUERY_IN + MP_D_MODEL) // w_q_in, b_q_in = 272
    + (MP_D_MODEL * MP_MEM_IN + MP_D_MODEL) // w_mem_in, b_mem_in = 432
    + MP_D_MODEL // null_token = 16
    + 3 * (MP_D_MODEL * MP_D_MODEL) // w_k, w_v, w_o = 768
    + 2 * MP_D_MODEL // ln_gamma, ln_beta = 32
    + (MP_MLP_HIDDEN * MP_MLP_IN + MP_MLP_HIDDEN) // w1, b1 = 600
    + (MP_OUT_DIM * MP_MLP_HIDDEN + MP_OUT_DIM); // w2, b2 = 975 -> total 3,095

const LN_EPS: f64 = 1e-5;
const MAX_POLICY_TRACES: usize = 12;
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

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

fn layer_norm_forward(
    x: &[f64; MP_D_MODEL],
    gamma: &[f64],
    beta: &[f64],
) -> ([f64; MP_D_MODEL], [f64; MP_D_MODEL], f64) {
    let mean = x.iter().sum::<f64>() / (MP_D_MODEL as f64);
    let var = x
        .iter()
        .map(|&v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / (MP_D_MODEL as f64);
    let inv_std = 1.0 / (var + LN_EPS).sqrt();
    let mut x_hat = [0.0_f64; MP_D_MODEL];
    let mut y = [0.0_f64; MP_D_MODEL];
    for i in 0..MP_D_MODEL {
        x_hat[i] = (x[i] - mean) * inv_std;
        y[i] = gamma[i] * x_hat[i] + beta[i];
    }
    (y, x_hat, inv_std)
}

fn layer_norm_backward(
    dy: &[f64; MP_D_MODEL],
    x_hat: &[f64; MP_D_MODEL],
    inv_std: f64,
    gamma: &[f64],
    dgamma: &mut [f64],
    dbeta: &mut [f64],
) -> [f64; MP_D_MODEL] {
    let n = MP_D_MODEL as f64;
    let mut dx_hat = [0.0_f64; MP_D_MODEL];
    let mut sum_dx_hat = 0.0;
    let mut sum_dx_hat_xhat = 0.0;
    for i in 0..MP_D_MODEL {
        dgamma[i] += dy[i] * x_hat[i];
        dbeta[i] += dy[i];
        dx_hat[i] = dy[i] * gamma[i];
        sum_dx_hat += dx_hat[i];
        sum_dx_hat_xhat += dx_hat[i] * x_hat[i];
    }
    let mut dx = [0.0_f64; MP_D_MODEL];
    for i in 0..MP_D_MODEL {
        dx[i] = (inv_std / n) * (n * dx_hat[i] - sum_dx_hat - x_hat[i] * sum_dx_hat_xhat);
    }
    dx
}

/// 将单条海马体记忆痕编码为 26 维神经行为记忆 Token。
pub fn encode_policy_memory_token(trace: &MemoryTrace, relevance: f64) -> [f64; MP_MEM_IN] {
    let mut v = [0.0_f64; MP_MEM_IN];
    for d in 0..HOPFIELD_LATENT {
        v[d] = f64::from(trace.stored_key_16[d]);
    }
    v[16] = trace.emotional_valence.clamp(-1.0, 1.0);
    v[17] = trace.emotional_arousal.clamp(0.0, 1.0);
    if let Some(slot) = trace.action_kind.policy_slot() {
        v[18 + slot] = 1.0;
    }
    v[23] = trace.outcome_reward.clamp(-1.0, 1.0);
    v[24] = if trace.outcome_observed { 1.0 } else { 0.0 };
    v[25] = relevance.clamp(0.0, 1.5);
    v
}

/// 组装 16 维行为记忆查询向量。
pub fn build_policy_query_16(
    state_10: &[f64; 10],
    rel_traits: [f64; 4],
    memory_count: usize,
    avg_relevance: f64,
) -> [f64; MP_QUERY_IN] {
    let mut q = [0.0_f64; MP_QUERY_IN];
    q[..10].copy_from_slice(state_10);
    q[10..14].copy_from_slice(&rel_traits);
    q[14] = if memory_count > 0 { 1.0 } else { 0.0 };
    q[15] = avg_relevance.clamp(0.0, 1.5);
    q
}

/// 从关系图式提取 4 维连续关系特征 `[familiarity, playfulness, trust, care]`。
pub fn rel_traits_from_profile(
    profile: Option<&RelationalSchemaProfile>,
    fallback_fam: f64,
) -> [f64; 4] {
    match profile {
        Some(p) => [
            p.familiarity_score.clamp(0.0, 1.0),
            p.playfulness_comfort.clamp(0.0, 1.0),
            p.trust_depth.clamp(0.0, 1.0),
            p.care_sensitivity.clamp(0.0, 1.0),
        ],
        None => [fallback_fam.clamp(0.0, 1.0), 0.35, 0.40, 0.45],
    }
}

/// `#25` 行为记忆交叉注意力 FiLM 调制输出：直接驱动情绪、韵律隐藏层与动作偏置。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryPolicyModulation {
    /// FiLM 乘性增益调制 $\boldsymbol{\gamma} \in [-0.55, 0.55]^{16}$，作用于 `#10 NeuralProsodyNet` 隐藏层
    pub film_gamma: [f64; PROSODY_HIDDEN],
    /// FiLM 加性偏置调制 $\boldsymbol{\beta} \in [-0.45, 0.45]^{16}$，作用于 `#10 NeuralProsodyNet` 隐藏层
    pub film_beta: [f64; PROSODY_HIDDEN],
    /// 最终 5 维动作偏好偏置 `[Speak, StayQuiet, SendVoice, UseTool, ProactiveOutreach]` ∈ `[-1, 1]`
    /// （融合神经网络输出与 One-Shot 神经情景控制 $\Delta Q_{\text{ep}}$）
    pub action_biases: [f64; MP_ACTION_SLOTS],
    /// 直接 One-Shot 神经情景控制动作收益读出 $\Delta Q_{\text{ep}}$
    pub episodic_q_deltas: [f64; MP_ACTION_SLOTS],
    /// Damasio 躯体标记：回忆触发的情绪效价牵引 `[-0.45, 0.45]`
    pub somatic_valence_delta: f64,
    /// Damasio 躯体标记：回忆触发的情绪唤醒牵引 `[-0.35, 0.35]`
    pub somatic_arousal_delta: f64,
    /// 记忆参与置信度 `1 - alpha_null`（无相关记忆时趋近 0，绝不臆造偏置）
    pub memory_confidence: f64,
    /// 本轮被交叉注意力聚焦的记忆条数
    pub attended_memories: usize,
    /// 注意力权重最高的记忆摘要（仅供可观测性日志，绝不拼入提示词）
    pub top_memory_summary: Option<String>,
}

impl Default for MemoryPolicyModulation {
    fn default() -> Self {
        Self {
            film_gamma: [0.0; PROSODY_HIDDEN],
            film_beta: [0.0; PROSODY_HIDDEN],
            action_biases: [0.0; MP_ACTION_SLOTS],
            episodic_q_deltas: [0.0; MP_ACTION_SLOTS],
            somatic_valence_delta: 0.0,
            somatic_arousal_delta: 0.0,
            memory_confidence: 0.0,
            attended_memories: 0,
            top_memory_summary: None,
        }
    }
}

impl MemoryPolicyModulation {
    pub fn speak_bias(&self) -> f64 {
        self.action_biases[0]
    }
    pub fn stay_quiet_bias(&self) -> f64 {
        self.action_biases[1]
    }
    pub fn send_voice_bias(&self) -> f64 {
        self.action_biases[2]
    }
    pub fn use_tool_bias(&self) -> f64 {
        self.action_biases[3]
    }
    pub fn proactive_outreach_bias(&self) -> f64 {
        self.action_biases[4]
    }
}

/// 供引导预热、在线反馈与睡眠重放使用的端到端监督样本。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryPolicySample {
    pub query_16: [f64; MP_QUERY_IN],
    pub rel_traits: [f64; 4],
    pub mem_tokens: Vec<[f64; MP_MEM_IN]>,
    pub target_film_gamma: [f64; PROSODY_HIDDEN],
    pub target_film_beta: [f64; PROSODY_HIDDEN],
    pub target_action_biases: [f64; MP_ACTION_SLOTS],
    pub target_somatic_valence: f64,
    pub target_somatic_arousal: f64,
}

/// 全参数解析梯度包（覆盖 MLP、LayerNorm、4 头交叉注意力与输入投影层）。
#[derive(Clone, Debug)]
pub struct MemoryPolicyGrads {
    pub w_q_in: Vec<f64>,
    pub b_q_in: Vec<f64>,
    pub w_mem_in: Vec<f64>,
    pub b_mem_in: Vec<f64>,
    pub null_token: [f64; MP_D_MODEL],
    pub w_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub ln_gamma: Vec<f64>,
    pub ln_beta: Vec<f64>,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
}

impl MemoryPolicyGrads {
    pub fn zeros() -> Self {
        Self {
            w_q_in: vec![0.0; MP_D_MODEL * MP_QUERY_IN],
            b_q_in: vec![0.0; MP_D_MODEL],
            w_mem_in: vec![0.0; MP_D_MODEL * MP_MEM_IN],
            b_mem_in: vec![0.0; MP_D_MODEL],
            null_token: [0.0; MP_D_MODEL],
            w_k: vec![0.0; MP_D_MODEL * MP_D_MODEL],
            w_v: vec![0.0; MP_D_MODEL * MP_D_MODEL],
            w_o: vec![0.0; MP_D_MODEL * MP_D_MODEL],
            ln_gamma: vec![0.0; MP_D_MODEL],
            ln_beta: vec![0.0; MP_D_MODEL],
            w1: vec![0.0; MP_MLP_HIDDEN * MP_MLP_IN],
            b1: vec![0.0; MP_MLP_HIDDEN],
            w2: vec![0.0; MP_OUT_DIM * MP_MLP_HIDDEN],
            b2: vec![0.0; MP_OUT_DIM],
        }
    }

    pub fn add_assign(&mut self, other: &Self) {
        let add = |dst: &mut [f64], src: &[f64]| {
            for (a, &b) in dst.iter_mut().zip(src) {
                *a += b;
            }
        };
        add(&mut self.w_q_in, &other.w_q_in);
        add(&mut self.b_q_in, &other.b_q_in);
        add(&mut self.w_mem_in, &other.w_mem_in);
        add(&mut self.b_mem_in, &other.b_mem_in);
        add(&mut self.null_token, &other.null_token);
        add(&mut self.w_k, &other.w_k);
        add(&mut self.w_v, &other.w_v);
        add(&mut self.w_o, &other.w_o);
        add(&mut self.ln_gamma, &other.ln_gamma);
        add(&mut self.ln_beta, &other.ln_beta);
        add(&mut self.w1, &other.w1);
        add(&mut self.b1, &other.b1);
        add(&mut self.w2, &other.w2);
        add(&mut self.b2, &other.b2);
    }
}

struct ForwardCache {
    q_proj: [f64; MP_D_MODEL],
    /// Token 0 = `null_token`, Tokens 1..=K = projected memories
    tokens_e: Vec<[f64; MP_D_MODEL]>,
    ks: Vec<[f64; MP_D_MODEL]>,
    vs: Vec<[f64; MP_D_MODEL]>,
    /// Per-head attention weights `[MP_N_HEADS][T]`
    alphas: Vec<Vec<f64>>,
    concat_ctx: [f64; MP_D_MODEL],
    ln_x_hat: [f64; MP_D_MODEL],
    ln_inv_std: f64,
    mlp_in: [f64; MP_MLP_IN],
    h_pre: [f64; MP_MLP_HIDDEN],
    h_act: [f64; MP_MLP_HIDDEN],
    raw_out: [f64; MP_OUT_DIM],
    avg_alpha_per_token: Vec<f64>,
}

/// #25 行为记忆交叉注意力 FiLM 调制网（3,095 参数纯 Rust，端到端解析反向传播）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralMemoryPolicyModulator {
    pub model_version: u64,
    pub w_q_in: Vec<f64>,
    pub b_q_in: Vec<f64>,
    pub w_mem_in: Vec<f64>,
    pub b_mem_in: Vec<f64>,
    pub null_token: [f64; MP_D_MODEL],
    pub w_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub ln_gamma: Vec<f64>,
    pub ln_beta: Vec<f64>,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    #[serde(default)]
    pub online_samples: Vec<MemoryPolicySample>,
    #[serde(default)]
    pub total_modulations: u64,
    #[serde(default)]
    pub total_online_updates: u64,
    #[serde(default)]
    pub total_sleep_replays: u64,
}

impl Default for NeuralMemoryPolicyModulator {
    fn default() -> Self {
        Self::bootstrapped(2026_1222)
    }
}

/// 从输入记忆 Token 集合提取确定性的躯体与情景汇总（供 MLP 条件化使用，不引入循环依赖）。
fn direct_somatic_features(mem_tokens: &[[f64; MP_MEM_IN]]) -> [f64; 4] {
    if mem_tokens.is_empty() {
        return [0.0; 4];
    }
    let mut w_sum = 0.0;
    let mut val_sum = 0.0;
    let mut aro_sum = 0.0;
    let mut max_pos = 0.0_f64;
    let mut max_neg = 0.0_f64;
    for tok in mem_tokens.iter().take(MAX_POLICY_TRACES) {
        let rel = tok[25].clamp(0.05, 1.5);
        w_sum += rel;
        val_sum += rel * tok[16];
        aro_sum += rel * tok[17];
        if tok[24] > 0.5 {
            let r = tok[23] * rel.min(1.0);
            if r > 0.0 {
                max_pos = max_pos.max(r);
            } else {
                max_neg = max_neg.max(-r);
            }
        }
    }
    let inv = 1.0 / w_sum.max(1e-6);
    [
        (val_sum * inv).clamp(-1.0, 1.0),
        (aro_sum * inv).clamp(0.0, 1.0),
        max_pos.clamp(0.0, 1.0),
        max_neg.clamp(0.0, 1.0),
    ]
}

impl NeuralMemoryPolicyModulator {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = seed ^ 0x4d45_4d50_4f4c_4943;
        let sq = (2.0 / (MP_QUERY_IN + MP_D_MODEL) as f64).sqrt();
        let sm = (2.0 / (MP_MEM_IN + MP_D_MODEL) as f64).sqrt();
        let sa = (2.0 / (2 * MP_D_MODEL) as f64).sqrt();
        let s1 = (2.0 / (MP_MLP_IN + MP_MLP_HIDDEN) as f64).sqrt();
        let s2 = (2.0 / (MP_MLP_HIDDEN + MP_OUT_DIM) as f64).sqrt() * 0.25;
        let mk = |len: usize, sc: f64, rng: &mut u64| -> Vec<f64> {
            (0..len).map(|_| next_rand_signed(rng) * sc).collect()
        };
        let mut null_token = [0.0_f64; MP_D_MODEL];
        for v in &mut null_token {
            *v = next_rand_signed(&mut rng) * 0.15;
        }
        Self {
            model_version: 1,
            w_q_in: mk(MP_D_MODEL * MP_QUERY_IN, sq, &mut rng),
            b_q_in: vec![0.0; MP_D_MODEL],
            w_mem_in: mk(MP_D_MODEL * MP_MEM_IN, sm, &mut rng),
            b_mem_in: vec![0.0; MP_D_MODEL],
            null_token,
            w_k: mk(MP_D_MODEL * MP_D_MODEL, sa, &mut rng),
            w_v: mk(MP_D_MODEL * MP_D_MODEL, sa, &mut rng),
            w_o: mk(MP_D_MODEL * MP_D_MODEL, sa, &mut rng),
            ln_gamma: vec![1.0; MP_D_MODEL],
            ln_beta: vec![0.0; MP_D_MODEL],
            w1: mk(MP_MLP_HIDDEN * MP_MLP_IN, s1, &mut rng),
            b1: vec![0.0; MP_MLP_HIDDEN],
            w2: mk(MP_OUT_DIM * MP_MLP_HIDDEN, s2, &mut rng),
            b2: vec![0.0; MP_OUT_DIM],
            online_samples: Vec::new(),
            total_modulations: 0,
            total_online_updates: 0,
            total_sleep_replays: 0,
        }
    }

    pub fn param_count(&self) -> usize {
        self.w_q_in.len()
            + self.b_q_in.len()
            + self.w_mem_in.len()
            + self.b_mem_in.len()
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

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_memory_policy_dataset();
        for ep in 0..190 {
            let lr = if ep < 95 { 0.085 } else { 0.038 };
            net.train_epoch(&data, lr, 3e-4);
        }
        net.model_version = 1;
        net
    }

    fn forward_with_cache(
        &self,
        query_16: &[f64; MP_QUERY_IN],
        rel_traits: [f64; 4],
        mem_tokens: &[[f64; MP_MEM_IN]],
    ) -> ForwardCache {
        let mut q_proj = [0.0_f64; MP_D_MODEL];
        for r in 0..MP_D_MODEL {
            let mut sum = self.b_q_in[r];
            let row = r * MP_QUERY_IN;
            for c in 0..MP_QUERY_IN {
                sum += self.w_q_in[row + c] * query_16[c];
            }
            q_proj[r] = sum.tanh();
        }

        let k_used = mem_tokens.len().min(MAX_POLICY_TRACES);
        let t_len = 1 + k_used;
        let mut tokens_e = Vec::with_capacity(t_len);
        tokens_e.push(self.null_token);
        for tok in mem_tokens.iter().take(k_used) {
            let mut e = [0.0_f64; MP_D_MODEL];
            for r in 0..MP_D_MODEL {
                let mut sum = self.b_mem_in[r];
                let row = r * MP_MEM_IN;
                for c in 0..MP_MEM_IN {
                    sum += self.w_mem_in[row + c] * tok[c];
                }
                e[r] = sum.tanh();
            }
            tokens_e.push(e);
        }

        let mut ks = Vec::with_capacity(t_len);
        let mut vs = Vec::with_capacity(t_len);
        for e in &tokens_e {
            let mut k = [0.0_f64; MP_D_MODEL];
            let mut v = [0.0_f64; MP_D_MODEL];
            for r in 0..MP_D_MODEL {
                let row = r * MP_D_MODEL;
                let mut sk = 0.0;
                let mut sv = 0.0;
                for c in 0..MP_D_MODEL {
                    sk += self.w_k[row + c] * e[c];
                    sv += self.w_v[row + c] * e[c];
                }
                k[r] = sk;
                v[r] = sv;
            }
            ks.push(k);
            vs.push(v);
        }

        let scale = 1.0 / (MP_D_HEAD as f64).sqrt();
        let mut alphas = vec![vec![0.0_f64; t_len]; MP_N_HEADS];
        let mut concat_ctx = [0.0_f64; MP_D_MODEL];
        let mut avg_alpha_per_token = vec![0.0_f64; t_len];

        for h in 0..MP_N_HEADS {
            let off = h * MP_D_HEAD;
            let mut logits = vec![0.0_f64; t_len];
            let mut max_l = f64::NEG_INFINITY;
            for t in 0..t_len {
                let mut dot = 0.0;
                for d in 0..MP_D_HEAD {
                    dot += q_proj[off + d] * ks[t][off + d];
                }
                // 记忆相关性先验偏置（null_token 保持 0，高相关记忆自然获得更高注意力）
                let rel_bias = if t == 0 {
                    0.0
                } else {
                    0.45 * (mem_tokens[t - 1][25].clamp(0.0, 1.5) - 0.35)
                };
                let l = dot * scale + rel_bias;
                logits[t] = l;
                if l > max_l {
                    max_l = l;
                }
            }
            let mut denom = 0.0;
            for t in 0..t_len {
                let e = (logits[t] - max_l).exp();
                alphas[h][t] = e;
                denom += e;
            }
            let inv_d = 1.0 / denom.max(1e-12);
            for t in 0..t_len {
                alphas[h][t] *= inv_d;
                avg_alpha_per_token[t] += alphas[h][t] / (MP_N_HEADS as f64);
            }
            for d in 0..MP_D_HEAD {
                let mut acc = 0.0;
                for t in 0..t_len {
                    acc += alphas[h][t] * vs[t][off + d];
                }
                concat_ctx[off + d] = acc;
            }
        }

        let mut attn_out = [0.0_f64; MP_D_MODEL];
        for r in 0..MP_D_MODEL {
            let row = r * MP_D_MODEL;
            let mut sum = q_proj[r]; // residual connection
            for c in 0..MP_D_MODEL {
                sum += self.w_o[row + c] * concat_ctx[c];
            }
            attn_out[r] = sum;
        }
        let (ln_out, ln_x_hat, ln_inv_std) =
            layer_norm_forward(&attn_out, &self.ln_gamma, &self.ln_beta);

        let somatic_direct = direct_somatic_features(mem_tokens);
        let mut mlp_in = [0.0_f64; MP_MLP_IN];
        mlp_in[..MP_D_MODEL].copy_from_slice(&ln_out);
        mlp_in[MP_D_MODEL..MP_D_MODEL + 4].copy_from_slice(&rel_traits);
        mlp_in[MP_D_MODEL + 4..].copy_from_slice(&somatic_direct);

        let mut h_pre = [0.0_f64; MP_MLP_HIDDEN];
        let mut h_act = [0.0_f64; MP_MLP_HIDDEN];
        for r in 0..MP_MLP_HIDDEN {
            let mut sum = self.b1[r];
            let row = r * MP_MLP_IN;
            for c in 0..MP_MLP_IN {
                sum += self.w1[row + c] * mlp_in[c];
            }
            h_pre[r] = sum;
            h_act[r] = silu(sum);
        }

        let mut raw_out = [0.0_f64; MP_OUT_DIM];
        for k in 0..MP_OUT_DIM {
            let mut sum = self.b2[k];
            let row = k * MP_MLP_HIDDEN;
            for r in 0..MP_MLP_HIDDEN {
                sum += self.w2[row + r] * h_act[r];
            }
            raw_out[k] = sum;
        }

        ForwardCache {
            q_proj,
            tokens_e,
            ks,
            vs,
            alphas,
            concat_ctx,
            ln_x_hat,
            ln_inv_std,
            mlp_in,
            h_pre,
            h_act,
            raw_out,
            avg_alpha_per_token,
        }
    }

    /// 实时推理：输入当前状态、关系图式与 `#5` 隔离作用域记忆痕，输出 FiLM 调制、躯体情绪牵引与 One-Shot 动作偏置。
    pub fn modulate(
        &mut self,
        state_10: &[f64; 10],
        rel_profile: Option<&RelationalSchemaProfile>,
        fallback_fam: f64,
        policy_traces: &[(MemoryTrace, f64)],
    ) -> MemoryPolicyModulation {
        self.total_modulations = self.total_modulations.saturating_add(1);
        let rel_traits = rel_traits_from_profile(rel_profile, fallback_fam);
        let k_used = policy_traces.len().min(MAX_POLICY_TRACES);
        let mem_tokens: Vec<[f64; MP_MEM_IN]> = policy_traces
            .iter()
            .take(k_used)
            .map(|(t, rel)| encode_policy_memory_token(t, *rel))
            .collect();
        let avg_rel = if k_used == 0 {
            0.0
        } else {
            policy_traces
                .iter()
                .take(k_used)
                .map(|(_, r)| *r)
                .sum::<f64>()
                / (k_used as f64)
        };
        let query_16 = build_policy_query_16(state_10, rel_traits, k_used, avg_rel);
        let cache = self.forward_with_cache(&query_16, rel_traits, &mem_tokens);

        let alpha_null = cache.avg_alpha_per_token[0].clamp(0.0, 1.0);
        let memory_confidence = if k_used == 0 {
            0.0
        } else {
            (1.0 - alpha_null).clamp(0.0, 1.0)
        };

        // 1) FiLM 神经调制门控（无记忆时衰减至近零，绝不干扰冷启动稳态）
        let film_scale = if k_used == 0 {
            0.15
        } else {
            (0.25 + 0.75 * memory_confidence).clamp(0.0, 1.0)
        };
        let mut film_gamma = [0.0_f64; PROSODY_HIDDEN];
        let mut film_beta = [0.0_f64; PROSODY_HIDDEN];
        for i in 0..PROSODY_HIDDEN {
            film_gamma[i] = 0.55 * cache.raw_out[i].tanh() * film_scale;
            film_beta[i] = 0.45 * cache.raw_out[PROSODY_HIDDEN + i].tanh() * film_scale;
        }

        // 2) One-Shot Neural Episodic Control 动作价值直接读出 + 神经策略偏置融合
        //    按结果槽位分别做注意力加权均值 × 置信饱和项，避免多条中性背景记忆（如 self:*）稀释单条强奖惩记忆痕！
        let mut episodic_num = [0.0_f64; MP_ACTION_SLOTS];
        let mut episodic_den = [0.0_f64; MP_ACTION_SLOTS];
        let mut nec_val_acc = 0.0;
        let mut nec_aro_acc = 0.0;
        let mut nec_w_acc = 0.0;
        let mut top_mem_idx: Option<(usize, f64)> = None;
        let k_scale = (k_used.max(1) as f64).sqrt();

        for (i, (trace, rel)) in policy_traces.iter().take(k_used).enumerate() {
            let alpha_i = cache.avg_alpha_per_token[1 + i];
            let w_i = alpha_i * rel.clamp(0.05, 1.4);
            if top_mem_idx.is_none_or(|(_, best)| alpha_i > best) {
                top_mem_idx = Some((i, alpha_i));
            }
            // 情绪显著度加权：中性 self:* 背景（valence=0）不稀释真实带情绪的往事体感
            let som_w = w_i * (0.25 + trace.emotional_valence.abs() * 1.4);
            nec_val_acc += som_w * trace.emotional_valence;
            nec_aro_acc += som_w * trace.emotional_arousal;
            nec_w_acc += som_w;
            if trace.outcome_observed
                && let Some(slot) = trace.action_kind.policy_slot()
            {
                let eff_w = w_i * k_scale;
                episodic_num[slot] += eff_w * trace.outcome_reward;
                episodic_den[slot] += eff_w;
            }
        }

        let mut episodic_q_deltas = [0.0_f64; MP_ACTION_SLOTS];
        for s in 0..MP_ACTION_SLOTS {
            if episodic_den[s] > 1e-6 {
                let mean_r = (episodic_num[s] / episodic_den[s]).clamp(-1.0, 1.0);
                let conf = (episodic_den[s] / (episodic_den[s] + 0.14)).clamp(0.0, 1.0);
                episodic_q_deltas[s] = (mean_r * conf * 1.35).tanh();
            }
        }
        // 若历史 Speak 收到明显负反馈，自动反向增强 StayQuiet 偏置（反之亦然）
        if episodic_q_deltas[0] < -0.15 {
            episodic_q_deltas[1] =
                (episodic_q_deltas[1] + (-episodic_q_deltas[0]) * 0.45).clamp(-1.0, 1.0);
        }

        let mut action_biases = [0.0_f64; MP_ACTION_SLOTS];
        for s in 0..MP_ACTION_SLOTS {
            let net_b = cache.raw_out[PROSODY_HIDDEN * 2 + s].tanh() * film_scale;
            action_biases[s] = (0.45 * net_b + 0.85 * episodic_q_deltas[s]).clamp(-1.0, 1.0);
        }

        // 3) Damasio 躯体标记：神经输出与回忆效价直接融合
        let net_val = 0.45 * cache.raw_out[PROSODY_HIDDEN * 2 + MP_ACTION_SLOTS].tanh();
        let net_aro = 0.35 * cache.raw_out[PROSODY_HIDDEN * 2 + MP_ACTION_SLOTS + 1].tanh();
        let (nec_val, nec_aro) = if nec_w_acc > 1e-6 {
            (
                (nec_val_acc / nec_w_acc).clamp(-1.0, 1.0) * 0.40,
                ((nec_aro_acc / nec_w_acc) - 0.35).clamp(-0.35, 0.35),
            )
        } else {
            (0.0, 0.0)
        };
        let somatic_valence_delta =
            ((0.55 * net_val + 0.45 * nec_val) * memory_confidence).clamp(-0.45, 0.45);
        let somatic_arousal_delta =
            ((0.55 * net_aro + 0.45 * nec_aro) * memory_confidence).clamp(-0.35, 0.35);

        let top_memory_summary = top_mem_idx.and_then(|(idx, alpha)| {
            if alpha >= 0.08 {
                Some(policy_traces[idx].0.text.chars().take(60).collect())
            } else {
                None
            }
        });

        MemoryPolicyModulation {
            film_gamma,
            film_beta,
            action_biases,
            episodic_q_deltas,
            somatic_valence_delta,
            somatic_arousal_delta,
            memory_confidence,
            attended_memories: k_used,
            top_memory_summary,
        }
    }

    /// 精确计算单个样本的损失与全 3,095 参数解析梯度（含 4 头交叉注意力与 LayerNorm 反传，供有限差分校验）。
    pub fn loss_and_grads(&self, sample: &MemoryPolicySample) -> (f64, MemoryPolicyGrads) {
        let k_used = sample.mem_tokens.len().min(MAX_POLICY_TRACES);
        let mem_slice = &sample.mem_tokens[..k_used];
        let cache = self.forward_with_cache(&sample.query_16, sample.rel_traits, mem_slice);

        let mut loss = 0.0;
        let mut draw = [0.0_f64; MP_OUT_DIM];

        // 1) FiLM gamma (0..16): pred = 0.55 * tanh(raw)
        for i in 0..PROSODY_HIDDEN {
            let th = cache.raw_out[i].tanh();
            let pred = 0.55 * th;
            let diff = pred - sample.target_film_gamma[i];
            loss += 0.5 * 0.35 * diff * diff;
            draw[i] = 0.35 * diff * 0.55 * (1.0 - th * th);
        }
        // 2) FiLM beta (16..32): pred = 0.45 * tanh(raw)
        for i in 0..PROSODY_HIDDEN {
            let idx = PROSODY_HIDDEN + i;
            let th = cache.raw_out[idx].tanh();
            let pred = 0.45 * th;
            let diff = pred - sample.target_film_beta[i];
            loss += 0.5 * 0.35 * diff * diff;
            draw[idx] = 0.35 * diff * 0.45 * (1.0 - th * th);
        }
        // 3) Action biases (32..37): pred = tanh(raw)
        for s in 0..MP_ACTION_SLOTS {
            let idx = PROSODY_HIDDEN * 2 + s;
            let th = cache.raw_out[idx].tanh();
            let diff = th - sample.target_action_biases[s];
            loss += 0.5 * 1.2 * diff * diff;
            draw[idx] = 1.2 * diff * (1.0 - th * th);
        }
        // 4) Somatic valence & arousal (37, 38)
        let idx_v = PROSODY_HIDDEN * 2 + MP_ACTION_SLOTS;
        let th_v = cache.raw_out[idx_v].tanh();
        let diff_v = 0.45 * th_v - sample.target_somatic_valence;
        loss += 0.5 * 1.0 * diff_v * diff_v;
        draw[idx_v] = diff_v * 0.45 * (1.0 - th_v * th_v);

        let idx_a = idx_v + 1;
        let th_a = cache.raw_out[idx_a].tanh();
        let diff_a = 0.35 * th_a - sample.target_somatic_arousal;
        loss += 0.5 * 0.8 * diff_a * diff_a;
        draw[idx_a] = 0.8 * diff_a * 0.35 * (1.0 - th_a * th_a);

        let mut g = MemoryPolicyGrads::zeros();

        // MLP Layer 2 backward
        let mut dh_act = [0.0_f64; MP_MLP_HIDDEN];
        for k in 0..MP_OUT_DIM {
            g.b2[k] = draw[k];
            let row = k * MP_MLP_HIDDEN;
            for r in 0..MP_MLP_HIDDEN {
                g.w2[row + r] = draw[k] * cache.h_act[r];
                dh_act[r] += draw[k] * self.w2[row + r];
            }
        }

        // MLP Layer 1 backward
        let mut d_ln_out = [0.0_f64; MP_D_MODEL];
        for r in 0..MP_MLP_HIDDEN {
            let dpre = dh_act[r] * silu_deriv(cache.h_pre[r]);
            g.b1[r] = dpre;
            let row = r * MP_MLP_IN;
            for c in 0..MP_MLP_IN {
                g.w1[row + c] = dpre * cache.mlp_in[c];
                if c < MP_D_MODEL {
                    d_ln_out[c] += dpre * self.w1[row + c];
                }
            }
        }

        // LayerNorm backward
        let d_attn_out = layer_norm_backward(
            &d_ln_out,
            &cache.ln_x_hat,
            cache.ln_inv_std,
            &self.ln_gamma,
            &mut g.ln_gamma,
            &mut g.ln_beta,
        );

        // Residual + W_o backward
        let mut d_q_proj = d_attn_out;
        let mut d_concat = [0.0_f64; MP_D_MODEL];
        for r in 0..MP_D_MODEL {
            let row = r * MP_D_MODEL;
            for c in 0..MP_D_MODEL {
                g.w_o[row + c] += d_attn_out[r] * cache.concat_ctx[c];
                d_concat[c] += d_attn_out[r] * self.w_o[row + c];
            }
        }

        // 4-Head Cross-Attention backward
        let t_len = cache.tokens_e.len();
        let scale = 1.0 / (MP_D_HEAD as f64).sqrt();
        let mut d_ks = vec![[0.0_f64; MP_D_MODEL]; t_len];
        let mut d_vs = vec![[0.0_f64; MP_D_MODEL]; t_len];

        for h in 0..MP_N_HEADS {
            let off = h * MP_D_HEAD;
            let mut d_alpha = vec![0.0_f64; t_len];
            for t in 0..t_len {
                let a = cache.alphas[h][t];
                for d in 0..MP_D_HEAD {
                    d_vs[t][off + d] += a * d_concat[off + d];
                    d_alpha[t] += d_concat[off + d] * cache.vs[t][off + d];
                }
            }
            let dot_da: f64 = (0..t_len).map(|t| cache.alphas[h][t] * d_alpha[t]).sum();
            for t in 0..t_len {
                let d_logit = cache.alphas[h][t] * (d_alpha[t] - dot_da);
                for d in 0..MP_D_HEAD {
                    d_q_proj[off + d] += d_logit * scale * cache.ks[t][off + d];
                    d_ks[t][off + d] += d_logit * scale * cache.q_proj[off + d];
                }
            }
        }

        // K, V projections -> token embeddings backward
        for t in 0..t_len {
            let mut d_e = [0.0_f64; MP_D_MODEL];
            for r in 0..MP_D_MODEL {
                let row = r * MP_D_MODEL;
                for c in 0..MP_D_MODEL {
                    g.w_k[row + c] += d_ks[t][r] * cache.tokens_e[t][c];
                    g.w_v[row + c] += d_vs[t][r] * cache.tokens_e[t][c];
                    d_e[c] += d_ks[t][r] * self.w_k[row + c] + d_vs[t][r] * self.w_v[row + c];
                }
            }
            if t == 0 {
                for c in 0..MP_D_MODEL {
                    g.null_token[c] += d_e[c];
                }
            } else {
                let tok = &mem_slice[t - 1];
                for r in 0..MP_D_MODEL {
                    let dt = d_e[r] * (1.0 - cache.tokens_e[t][r] * cache.tokens_e[t][r]);
                    g.b_mem_in[r] += dt;
                    let row = r * MP_MEM_IN;
                    for c in 0..MP_MEM_IN {
                        g.w_mem_in[row + c] += dt * tok[c];
                    }
                }
            }
        }

        // Query projection backward
        for r in 0..MP_D_MODEL {
            let dt = d_q_proj[r] * (1.0 - cache.q_proj[r] * cache.q_proj[r]);
            g.b_q_in[r] += dt;
            let row = r * MP_QUERY_IN;
            for c in 0..MP_QUERY_IN {
                g.w_q_in[row + c] += dt * sample.query_16[c];
            }
        }

        (loss, g)
    }

    pub fn eval_loss(&self, samples: &[MemoryPolicySample]) -> f64 {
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
        samples: &[MemoryPolicySample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc = MemoryPolicyGrads::zeros();
        for s in samples {
            let (l, gs) = self.loss_and_grads(s);
            total_loss += l;
            acc.add_assign(&gs);
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                let grad = (gi * inv_n).clamp(-3.5, 3.5);
                *wi = *wi * (1.0 - lr * wd) - lr * grad;
            }
        };
        apply(&mut self.w_q_in, &acc.w_q_in, weight_decay);
        apply(&mut self.b_q_in, &acc.b_q_in, 0.0);
        apply(&mut self.w_mem_in, &acc.w_mem_in, weight_decay);
        apply(&mut self.b_mem_in, &acc.b_mem_in, 0.0);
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

    /// 收到一次真实交互后置反馈（开心回聊 / 纠偏 / 止话 / 语音反馈）时，
    /// 立刻沉淀在线学习样本并执行轻量一步梯度微调（同时在睡眠期重放巩固）。
    pub fn observe_action_outcome(
        &mut self,
        state_10: &[f64; 10],
        rel_profile: Option<&RelationalSchemaProfile>,
        fallback_fam: f64,
        trace: &MemoryTrace,
        outcome_reward: f64,
    ) {
        let rel_traits = rel_traits_from_profile(rel_profile, fallback_fam);
        let tok = encode_policy_memory_token(trace, 1.0);
        let sample = build_sample_from_episodic_trace(
            state_10,
            rel_traits,
            tok,
            trace.action_kind,
            outcome_reward,
            trace.emotional_valence,
            trace.emotional_arousal,
        );
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    /// 睡眠期海马体尖波涟漪重放（Sharp-Wave Ripple Replay）：
    /// 从 `#5 Hopfield` 抽样高情绪显著度 / 高奖惩记忆痕 + 在线反馈样本，构建回放批供验证门禁巩固。
    pub fn build_hopfield_replay_batch(&self, traces: &[MemoryTrace]) -> Vec<MemoryPolicySample> {
        let mut batch = self.online_samples.clone();
        let default_state = [0.65, 0.10, 0.45, 0.45, 0.25, 0.0, 1.0, 0.65, 0.15, 0.0];
        let default_rel = [0.65, 0.50, 0.55, 0.55];
        for t in traces.iter().rev() {
            if batch.len() >= 96 {
                break;
            }
            if t.outcome_observed && t.outcome_reward.abs() >= 0.35 {
                let tok = encode_policy_memory_token(t, 0.95);
                batch.push(build_sample_from_episodic_trace(
                    &default_state,
                    default_rel,
                    tok,
                    t.action_kind,
                    t.outcome_reward,
                    t.emotional_valence,
                    t.emotional_arousal,
                ));
            }
        }
        batch
    }
}

fn build_sample_from_episodic_trace(
    state_10: &[f64; 10],
    rel_traits: [f64; 4],
    tok: [f64; MP_MEM_IN],
    action_kind: EpisodicActionKind,
    outcome_reward: f64,
    valence: f64,
    arousal: f64,
) -> MemoryPolicySample {
    let r = outcome_reward.clamp(-1.0, 1.0);
    let mut target_action_biases = [0.0_f64; MP_ACTION_SLOTS];
    if let Some(slot) = action_kind.policy_slot() {
        target_action_biases[slot] = (r * 0.85).clamp(-0.95, 0.95);
        if slot == 0 && r < -0.25 {
            target_action_biases[1] = (-r * 0.55).clamp(0.0, 0.85);
        }
    }
    let mut target_film_gamma = [0.0_f64; PROSODY_HIDDEN];
    let mut target_film_beta = [0.0_f64; PROSODY_HIDDEN];
    // 温和低秩 FiLM 目标：正反馈与熟络轻提表达活力，负反馈收拢幅度
    for i in 0..PROSODY_HIDDEN {
        let sign = if i % 2 == 0 { 1.0 } else { -0.5 };
        target_film_gamma[i] = (0.14 * r * sign).clamp(-0.35, 0.35);
        target_film_beta[i] = (0.10 * valence.clamp(-1.0, 1.0) * sign).clamp(-0.25, 0.25);
    }
    MemoryPolicySample {
        query_16: build_policy_query_16(state_10, rel_traits, 1, tok[25]),
        rel_traits,
        mem_tokens: vec![tok],
        target_film_gamma,
        target_film_beta,
        target_action_biases,
        target_somatic_valence: (valence.clamp(-1.0, 1.0) * 0.35).clamp(-0.40, 0.40),
        target_somatic_arousal: ((arousal.clamp(0.0, 1.0) - 0.35) * 0.35).clamp(-0.30, 0.30),
    }
}

/// 行为记忆先验引导集：冷启动无记忆时严格零偏置；各类正负经验记忆按预期驱动动作偏置与躯体情绪。
pub fn bootstrap_memory_policy_dataset() -> Vec<MemoryPolicySample> {
    let mk_tok = |seed: u64,
                  val: f64,
                  aro: f64,
                  action: EpisodicActionKind,
                  reward: f64,
                  obs: bool,
                  rel: f64|
     -> [f64; MP_MEM_IN] {
        let mut s = seed ^ 0xA5A5_1234;
        let mut v = [0.0_f64; MP_MEM_IN];
        let mut norm = 0.0;
        for d in 0..HOPFIELD_LATENT {
            let x = next_rand_signed(&mut s);
            v[d] = x;
            norm += x * x;
        }
        let inv = 1.0 / norm.sqrt().max(1e-6);
        for d in 0..HOPFIELD_LATENT {
            v[d] *= inv;
        }
        v[16] = val;
        v[17] = aro;
        if let Some(slot) = action.policy_slot() {
            v[18 + slot] = 1.0;
        }
        v[23] = reward;
        v[24] = if obs { 1.0 } else { 0.0 };
        v[25] = rel;
        v
    };

    let dm_active = [0.80, 0.25, 0.55, 0.55, 0.20, 0.0, 1.0, 0.85, 0.05, 0.0];
    let dm_late = [0.22, -0.10, 0.30, 0.25, 0.20, 0.0, 1.0, 0.70, 0.15, 0.0];
    let grp_busy = [0.70, 0.10, 0.45, 0.40, 0.75, 1.0, 0.0, 0.40, 0.45, 0.0];

    let mut samples = Vec::new();
    // 1. 无记忆冷启动 → 严格中性零偏置（绝不破坏原有 #10 韵律）
    for &(st, rt) in &[
        (dm_active, [0.85, 0.75, 0.80, 0.75]),
        (dm_late, [0.35, 0.30, 0.35, 0.45]),
        (grp_busy, [0.30, 0.30, 0.30, 0.35]),
    ] {
        samples.push(MemoryPolicySample {
            query_16: build_policy_query_16(&st, rt, 0, 0.0),
            rel_traits: rt,
            mem_tokens: Vec::new(),
            target_film_gamma: [0.0; PROSODY_HIDDEN],
            target_film_beta: [0.0; PROSODY_HIDDEN],
            target_action_biases: [0.0; MP_ACTION_SLOTS],
            target_somatic_valence: 0.0,
            target_somatic_arousal: 0.0,
        });
    }

    // 2. 凌晨/过往发语音被嫌打扰 → 强烈压低 SendVoice，轻提安静偏置
    samples.push(build_sample_from_episodic_trace(
        &dm_late,
        [0.80, 0.55, 0.75, 0.75],
        mk_tok(
            11,
            -0.55,
            0.45,
            EpisodicActionKind::SendVoice,
            -0.95,
            true,
            1.0,
        ),
        EpisodicActionKind::SendVoice,
        -0.95,
        -0.55,
        0.45,
    ));
    // 3. 过往发语音/清唱得到热情夸奖 → 正向强化 SendVoice 与愉悦效价
    samples.push(build_sample_from_episodic_trace(
        &dm_active,
        [0.88, 0.82, 0.85, 0.78],
        mk_tok(
            12,
            0.85,
            0.78,
            EpisodicActionKind::SendVoice,
            0.90,
            true,
            1.0,
        ),
        EpisodicActionKind::SendVoice,
        0.90,
        0.85,
        0.78,
    ));
    // 4. 过往插话被嫌吵/止话 → 压低 Speak、抬高 StayQuiet
    samples.push(build_sample_from_episodic_trace(
        &grp_busy,
        [0.45, 0.35, 0.40, 0.40],
        mk_tok(13, -0.70, 0.65, EpisodicActionKind::Speak, -0.90, true, 1.0),
        EpisodicActionKind::Speak,
        -0.90,
        -0.70,
        0.65,
    ));
    // 5. 过往主动查状态/工具很受用 → 强化 UseTool
    samples.push(build_sample_from_episodic_trace(
        &dm_active,
        [0.90, 0.60, 0.88, 0.70],
        mk_tok(14, 0.55, 0.55, EpisodicActionKind::UseTool, 0.85, true, 1.0),
        EpisodicActionKind::UseTool,
        0.85,
        0.55,
        0.55,
    ));
    // 6. 过往乱报 CPU 监控工具引起反感 → 压低 UseTool
    samples.push(build_sample_from_episodic_trace(
        &dm_active,
        [0.85, 0.65, 0.80, 0.65],
        mk_tok(
            15,
            -0.40,
            0.40,
            EpisodicActionKind::UseTool,
            -0.85,
            true,
            1.0,
        ),
        EpisodicActionKind::UseTool,
        -0.85,
        -0.40,
        0.40,
    ));
    // 7. 过往主动关心被暖心回复 → 强化 ProactiveOutreach
    samples.push(build_sample_from_episodic_trace(
        &dm_active,
        [0.86, 0.72, 0.84, 0.88],
        mk_tok(
            16,
            0.80,
            0.62,
            EpisodicActionKind::ProactiveOutreach,
            0.90,
            true,
            1.0,
        ),
        EpisodicActionKind::ProactiveOutreach,
        0.90,
        0.80,
        0.62,
    ));
    // 8. 过往主动打扰被忽略/要求勿扰 → 压低 ProactiveOutreach
    samples.push(build_sample_from_episodic_trace(
        &dm_late,
        [0.65, 0.45, 0.60, 0.60],
        mk_tok(
            17,
            -0.50,
            0.30,
            EpisodicActionKind::ProactiveOutreach,
            -0.90,
            true,
            1.0,
        ),
        EpisodicActionKind::ProactiveOutreach,
        -0.90,
        -0.50,
        0.30,
    ));
    // 9. 过往选择保持安静得到尊重/正向反馈 → 强化 StayQuiet
    samples.push(build_sample_from_episodic_trace(
        &dm_late,
        [0.82, 0.60, 0.85, 0.80],
        mk_tok(
            18,
            0.35,
            0.20,
            EpisodicActionKind::StayQuiet,
            0.75,
            true,
            0.95,
        ),
        EpisodicActionKind::StayQuiet,
        0.75,
        0.35,
        0.20,
    ));
    // 10. 纯事实记忆带有悲伤/担心情绪（如“发烧吃退烧药”）→ 传递负向躯体效价 + 温柔照料 FiLM，不压制开口
    samples.push(build_sample_from_episodic_trace(
        &dm_active,
        [0.85, 0.55, 0.82, 0.92],
        mk_tok(
            19,
            -0.75,
            0.65,
            EpisodicActionKind::PassiveFact,
            0.0,
            false,
            1.0,
        ),
        EpisodicActionKind::PassiveFact,
        0.0,
        -0.75,
        0.65,
    ));
    // 11. 纯事实记忆带有开心/暖心情绪 → 传递正向躯体效价与轻快 FiLM
    samples.push(build_sample_from_episodic_trace(
        &dm_active,
        [0.88, 0.85, 0.85, 0.78],
        mk_tok(
            20,
            0.85,
            0.75,
            EpisodicActionKind::PassiveFact,
            0.0,
            false,
            1.0,
        ),
        EpisodicActionKind::PassiveFact,
        0.0,
        0.85,
        0.75,
    ));
    samples
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuous::hopfield_memory::HopfieldMemoryNet;

    #[test]
    fn memory_policy_analytical_gradients_match_finite_differences() {
        let net = NeuralMemoryPolicyModulator::init_seeded(42);
        assert_eq!(net.param_count(), MEMORY_POLICY_PARAM_COUNT);
        let sample = &bootstrap_memory_policy_dataset()[3];
        let (_, g) = net.loss_and_grads(sample);
        let eps = 1e-5;

        // 校验输入投影、null_token、多头交叉注意力 W_k/W_v/W_o、LayerNorm 与 MLP 全链路解析梯度
        for idx in [0usize, 23, g.w_q_in.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_q_in[idx] += eps;
            m.w_q_in[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((g.w_q_in[idx] - num).abs() < 1e-5, "w_q_in[{idx}]");
        }
        for idx in [0usize, 47, g.w_mem_in.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_mem_in[idx] += eps;
            m.w_mem_in[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((g.w_mem_in[idx] - num).abs() < 1e-5, "w_mem_in[{idx}]");
        }
        for idx in [0usize, 7, 15] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.null_token[idx] += eps;
            m.null_token[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((g.null_token[idx] - num).abs() < 1e-5, "null_token[{idx}]");
        }
        for idx in [0usize, 33, 128, g.w_k.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_k[idx] += eps;
            m.w_k[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((g.w_k[idx] - num).abs() < 1e-5, "w_k[{idx}]");
        }
        for idx in [0usize, 55, g.w_v.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_v[idx] += eps;
            m.w_v[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((g.w_v[idx] - num).abs() < 1e-5, "w_v[{idx}]");
        }
        for idx in [0usize, 91, g.w_o.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_o[idx] += eps;
            m.w_o[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((g.w_o[idx] - num).abs() < 1e-5, "w_o[{idx}]");
        }
        for idx in [0usize, 8, 15] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.ln_gamma[idx] += eps;
            m.ln_gamma[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((g.ln_gamma[idx] - num).abs() < 1e-5, "ln_gamma[{idx}]");
        }
        for idx in [0usize, 29, g.w2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((g.w2[idx] - num).abs() < 1e-5, "w2[{idx}]");
        }
    }

    #[test]
    fn memory_policy_one_shot_suppresses_disliked_voice_and_shifts_somatic_affect() {
        let mut hop = HopfieldMemoryNet::new(7);
        let mut policy = NeuralMemoryPolicyModulator::bootstrapped(2026_1222);
        let ctx = [0.0_f32; 16];
        let now = 1_797_700_000_000;
        let dm_state = [0.35, 0.05, 0.35, 0.30, 0.20, 0.0, 1.0, 0.80, 0.10, 0.0];

        // 1. 空记忆冷启动：应保持严格中性
        let cold = policy.modulate(&dm_state, None, 0.80, &[]);
        assert_eq!(cold.memory_confidence, 0.0);
        assert!(cold.send_voice_bias().abs() < 0.15, "cold={cold:?}");

        // 2. 先写入 4 条中性背景记忆（模拟线上 self:* 背景），再写入 1 次凌晨发语音被拒负反馈（验证不被中性记忆稀释）
        for idx in 0..4 {
            hop.store_memory(
                format!("self:bio-{idx}"),
                format!("我平时在成都新都生活学习日常记录第{idx}条"),
                &ctx,
                0.5,
                now - 100_000 + idx * 1_000,
            );
        }
        hop.store_episodic_memory(
            "room:r1:ep-voice",
            "凌晨在寝室别发语音，我室友睡了",
            &ctx,
            0.9,
            -0.65,
            0.50,
            EpisodicActionKind::SendVoice,
            -0.95,
            true,
            now,
        );
        let traces = hop.select_policy_traces(
            crate::continuous::hopfield_memory::MemoryRecallScope::RoomIsolated { room_id: "r1" },
            "凌晨了室友睡了帮我说说天气",
            now + 60_000,
            6,
        );
        let mod_after = policy.modulate(&dm_state, None, 0.80, &traces);
        assert!(
            mod_after.send_voice_bias() < -0.50,
            "多条背景记忆并存时 One-Shot 仍应强力压低发语音偏好: {mod_after:?}"
        );
        assert!(
            mod_after.somatic_valence_delta < -0.08,
            "应产生清晰负向躯体效价提醒: {mod_after:?}"
        );
    }
}
