// SPDX-License-Identifier: GPL-3.0-only
//! #32 全局工作空间脑区注意力总线（`NeuralGlobalWorkspaceTransformer`，3,318 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Global Workspace Theory（Baars, 1988; Dehaene & Changeux, 2011）**：
//!   真实人脑不是 31 个孤立模块用固定系数线性相加，而是各功能皮层将自身状态广播到共享的
//!   “全局工作空间”，通过竞争注意力选出当下主导意识的焦点并向全脑广播统一调制信号；
//! - **Attention Is All You Need（Vaswani et al., 2017）§3.1–§3.3**：
//!   将 8 大脑区实时状态向量（下丘脑昼夜、海马体/工作记忆、心智理论、情绪惯性/ACC、关系图式、
//!   离线生活流、跨模态情绪、感觉运动反射）投影为统一的 `d_model=16` 脑区 Token + `[CLS]` 意识汇总 Token，
//!   经 4 头缩放点积自注意力 + Add&LN + FFN + 注意力池化（复用 `TransformerEncoderBlock`），
//!   端到端产出全局情绪/精力/克制/韵律/主动打扰广播，彻底取代服务端手工加权公式，
//!   并实时输出可解释的 8 脑区注意力焦点分布（`sum == 1.0`）。

#![allow(clippy::needless_range_loop)]

use super::attention_core::{
    ATTN_D_MODEL, ATTN_N_HEADS, TRANSFORMER_BLOCK_PARAM_COUNT, TransformerBlockGrads,
    TransformerEncoderBlock,
};
use serde::{Deserialize, Serialize};

pub const GWT_SCHEMA_VERSION: u32 = 3;
pub const GWT_NUM_REGIONS: usize = 8;
pub const GWT_REGION_IN_DIM: usize = 6;
pub const GWT_OUT_DIM: usize = 6; // [valence(-1..1), arousal, energy, restraint, granularity_norm, init_suppress]

pub const GLOBAL_WORKSPACE_PARAM_COUNT: usize = GWT_NUM_REGIONS * (ATTN_D_MODEL * GWT_REGION_IN_DIM + ATTN_D_MODEL) // w_reg, b_reg = 896
    + GWT_NUM_REGIONS * ATTN_D_MODEL // region_embed = 128
    + ATTN_D_MODEL // cls_token = 16
    + TRANSFORMER_BLOCK_PARAM_COUNT // 2,176
    + (GWT_OUT_DIM * ATTN_D_MODEL + GWT_OUT_DIM); // w_out, b_out = 102 -> total 3,318

const MAX_ONLINE_SAMPLES: usize = 96;

pub const GWT_REGION_NAMES: [&str; GWT_NUM_REGIONS] = [
    "circadian",
    "working_memory",
    "theory_of_mind",
    "mood_inertia_acc",
    "relational_schema",
    "autobio_life",
    "multimodal_affect",
    "sensorimotor",
];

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

/// 8 大脑区投射到全局工作空间的统一输入张量。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlobalWorkspaceInput {
    /// `[circadian, working_memory, theory_of_mind, mood_inertia_acc, relational_schema, autobio_life, multimodal_affect, sensorimotor]`
    pub regions: [[f64; GWT_REGION_IN_DIM]; GWT_NUM_REGIONS],
}

impl Default for GlobalWorkspaceInput {
    fn default() -> Self {
        Self {
            regions: [[0.0; GWT_REGION_IN_DIM]; GWT_NUM_REGIONS],
        }
    }
}

/// `#32` 全局工作空间 Transformer 实时广播输出（完全取代手工脑区加权系数）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlobalWorkspaceBroadcast {
    /// 统一神经情绪效价 `[-1, 1]`
    pub global_valence: f64,
    /// 统一神经唤醒度 `[0, 1]`
    pub global_arousal: f64,
    /// 统一生理-本体综合精力 `[0, 1]`
    pub global_energy: f64,
    /// 统一社交边界克制度 `[0, 1]`
    pub global_restraint: f64,
    /// 统一韵律碎句粒度增益 `[0.55, 1.25]`
    pub prosody_granularity_gain: f64,
    /// 统一 DMN 主动打扰抑制度 `[0, 1]`
    pub initiative_suppression: f64,
    /// 8 大脑区实时意识注意力权重分布（严格归一 `sum == 1.0`）
    pub region_attention: [f64; GWT_NUM_REGIONS],
    /// 本轮占据意识焦点最高权重的脑区名称
    pub dominant_region: String,
    /// 最高脑区注意力占比
    pub dominant_weight: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlobalWorkspaceSample {
    pub input: GlobalWorkspaceInput,
    /// `[valence(-1..1), arousal(0..1), energy(0..1), restraint(0..1), gran_norm(0..1), init_suppress(0..1)]`
    pub target: [f64; GWT_OUT_DIM],
}

struct GwtGrads {
    w_reg: Vec<f64>,
    b_reg: Vec<f64>,
    region_embed: Vec<f64>,
    cls_token: Vec<f64>,
    tb: TransformerBlockGrads,
    w_out: Vec<f64>,
    b_out: Vec<f64>,
}

impl GwtGrads {
    fn zeros() -> Self {
        Self {
            w_reg: vec![0.0; GWT_NUM_REGIONS * ATTN_D_MODEL * GWT_REGION_IN_DIM],
            b_reg: vec![0.0; GWT_NUM_REGIONS * ATTN_D_MODEL],
            region_embed: vec![0.0; GWT_NUM_REGIONS * ATTN_D_MODEL],
            cls_token: vec![0.0; ATTN_D_MODEL],
            tb: TransformerBlockGrads::zeros(),
            w_out: vec![0.0; GWT_OUT_DIM * ATTN_D_MODEL],
            b_out: vec![0.0; GWT_OUT_DIM],
        }
    }

    fn add_assign(&mut self, o: &Self) {
        let acc = |a: &mut [f64], b: &[f64]| {
            for (x, &y) in a.iter_mut().zip(b) {
                *x += y;
            }
        };
        acc(&mut self.w_reg, &o.w_reg);
        acc(&mut self.b_reg, &o.b_reg);
        acc(&mut self.region_embed, &o.region_embed);
        acc(&mut self.cls_token, &o.cls_token);
        self.tb.add_assign(&o.tb);
        acc(&mut self.w_out, &o.w_out);
        acc(&mut self.b_out, &o.b_out);
    }
}

/// `#32 NeuralGlobalWorkspaceTransformer`（3,318 参数纯 Rust 全局工作空间脑区注意力总线）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralGlobalWorkspaceTransformer {
    #[serde(default)]
    pub schema_version: u32,
    pub w_reg: Vec<f64>,
    pub b_reg: Vec<f64>,
    pub region_embed: Vec<f64>,
    pub cls_token: Vec<f64>,
    pub workspace_transformer: TransformerEncoderBlock,
    pub w_out: Vec<f64>,
    pub b_out: Vec<f64>,
    pub model_version: u64,
    pub total_broadcasts: u64,
    pub total_online_updates: u64,
    #[serde(default)]
    pub last_broadcast: Option<GlobalWorkspaceBroadcast>,
    #[serde(default)]
    pub online_samples: Vec<GlobalWorkspaceSample>,
}

impl Default for NeuralGlobalWorkspaceTransformer {
    fn default() -> Self {
        Self::bootstrapped(2026_1232)
    }
}

impl NeuralGlobalWorkspaceTransformer {
    pub fn param_count(&self) -> usize {
        self.w_reg.len()
            + self.b_reg.len()
            + self.region_embed.len()
            + self.cls_token.len()
            + self.workspace_transformer.param_count()
            + self.w_out.len()
            + self.b_out.len()
    }

    pub fn ensure_transformer_upgraded(&mut self) {
        if self.schema_version < GWT_SCHEMA_VERSION {
            let saved_b = self.total_broadcasts;
            let saved_u = self.total_online_updates;
            let saved_online = std::mem::take(&mut self.online_samples);
            *self = Self::bootstrapped(2026_1232);
            self.total_broadcasts = saved_b;
            self.total_online_updates = saved_u;
            self.online_samples = saved_online;
        }
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x4757_5433_3200_0001;
        let sc_reg = (2.0 / (ATTN_D_MODEL + GWT_REGION_IN_DIM) as f64).sqrt() * 0.7;
        let sc_out = (2.0 / (GWT_OUT_DIM + ATTN_D_MODEL) as f64).sqrt() * 0.7;
        Self {
            schema_version: GWT_SCHEMA_VERSION,
            w_reg: (0..GWT_NUM_REGIONS * ATTN_D_MODEL * GWT_REGION_IN_DIM)
                .map(|_| next_rand_signed(&mut s) * sc_reg)
                .collect(),
            b_reg: vec![0.0; GWT_NUM_REGIONS * ATTN_D_MODEL],
            region_embed: (0..GWT_NUM_REGIONS * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * 0.25)
                .collect(),
            cls_token: (0..ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * 0.25)
                .collect(),
            workspace_transformer: TransformerEncoderBlock::init_seeded(seed.wrapping_add(37)),
            w_out: (0..GWT_OUT_DIM * ATTN_D_MODEL)
                .map(|_| next_rand_signed(&mut s) * sc_out)
                .collect(),
            b_out: vec![0.0; GWT_OUT_DIM],
            model_version: 0,
            total_broadcasts: 0,
            total_online_updates: 0,
            last_broadcast: None,
            online_samples: Vec::new(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        Self::fit_bootstrap(seed, &bootstrap_global_workspace_dataset())
    }

    pub(super) fn fit_bootstrap(seed: u64, data: &[GlobalWorkspaceSample]) -> Self {
        let mut net = Self::init_seeded(seed);
        for epoch in 0..750 {
            let lr = if epoch < 380 { 0.32 } else { 0.14 };
            let _ = net.train_epoch(data, lr, 1.5e-4);
        }
        net.model_version = 1;
        net.schema_version = GWT_SCHEMA_VERSION;
        net
    }

    fn encode_region_tokens(
        &self,
        input: &GlobalWorkspaceInput,
    ) -> (
        Vec<[f64; ATTN_D_MODEL]>,
        [[f64; ATTN_D_MODEL]; GWT_NUM_REGIONS],
    ) {
        let mut tokens = Vec::with_capacity(GWT_NUM_REGIONS + 1);
        let mut cls = [0.0_f64; ATTN_D_MODEL];
        cls.copy_from_slice(&self.cls_token);
        tokens.push(cls);

        let mut pre_act = [[0.0_f64; ATTN_D_MODEL]; GWT_NUM_REGIONS];
        for r in 0..GWT_NUM_REGIONS {
            let mut tok = [0.0_f64; ATTN_D_MODEL];
            let w_base = r * ATTN_D_MODEL * GWT_REGION_IN_DIM;
            let b_base = r * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                let mut acc = self.b_reg[b_base + d];
                let row = w_base + d * GWT_REGION_IN_DIM;
                for c in 0..GWT_REGION_IN_DIM {
                    acc += self.w_reg[row + c] * input.regions[r][c];
                }
                pre_act[r][d] = acc;
                tok[d] = silu(acc) + self.region_embed[b_base + d];
            }
            tokens.push(tok);
        }
        (tokens, pre_act)
    }

    /// 实时运行全局工作空间自注意力竞争，输出统一脑区广播向量与可解释 8 脑区注意力分布。
    pub fn broadcast(&mut self, input: &GlobalWorkspaceInput) -> GlobalWorkspaceBroadcast {
        let out = self.predict_only(input);
        self.total_broadcasts = self.total_broadcasts.saturating_add(1);
        self.last_broadcast = Some(out.clone());
        out
    }

    pub fn predict_only(&self, input: &GlobalWorkspaceInput) -> GlobalWorkspaceBroadcast {
        let (tokens, _) = self.encode_region_tokens(input);
        let cache = self
            .workspace_transformer
            .forward_with_cache(&tokens, false, false, false);

        // 结合 [CLS] 4 头注意力 + 全局池化注意力计算可解释 8 脑区主导权重
        let mut reg_w = [0.0_f64; GWT_NUM_REGIONS];
        let mut sum_w = 0.0;
        for r in 0..GWT_NUM_REGIONS {
            let tok_idx = r + 1;
            let mut cls_a = 0.0;
            for h in 0..ATTN_N_HEADS {
                cls_a += cache.attn_weights[h][0][tok_idx] / (ATTN_N_HEADS as f64);
            }
            let combined = 0.5 * cls_a + 0.5 * cache.pool_weights[tok_idx];
            reg_w[r] = combined.max(1e-6);
            sum_w += reg_w[r];
        }
        let mut dom_idx = 0usize;
        let mut dom_val = -1.0_f64;
        for r in 0..GWT_NUM_REGIONS {
            reg_w[r] /= sum_w.max(1e-12);
            if reg_w[r] > dom_val {
                dom_val = reg_w[r];
                dom_idx = r;
            }
        }

        let mut raw = [0.0_f64; GWT_OUT_DIM];
        for o in 0..GWT_OUT_DIM {
            let mut z = self.b_out[o];
            let row = o * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                z += self.w_out[row + d] * cache.pooled[d];
            }
            raw[o] = z;
        }

        GlobalWorkspaceBroadcast {
            global_valence: raw[0].tanh().clamp(-1.0, 1.0),
            global_arousal: sigmoid(raw[1]),
            global_energy: sigmoid(raw[2]),
            global_restraint: sigmoid(raw[3]),
            prosody_granularity_gain: (0.55 + 0.70 * sigmoid(raw[4])).clamp(0.55, 1.25),
            initiative_suppression: sigmoid(raw[5]),
            region_attention: reg_w,
            dominant_region: GWT_REGION_NAMES[dom_idx].to_string(),
            dominant_weight: dom_val,
        }
    }

    pub fn record_online_feedback(
        &mut self,
        input: GlobalWorkspaceInput,
        target: [f64; GWT_OUT_DIM],
    ) {
        let sample = GlobalWorkspaceSample { input, target };
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    fn loss_and_grads_internal(&self, sample: &GlobalWorkspaceSample) -> (f64, GwtGrads) {
        let mut g = GwtGrads::zeros();
        let (tokens, pre_act) = self.encode_region_tokens(&sample.input);
        let cache = self
            .workspace_transformer
            .forward_with_cache(&tokens, false, false, false);

        let mut loss = 0.0;
        let mut dz = [0.0_f64; GWT_OUT_DIM];
        for o in 0..GWT_OUT_DIM {
            let mut z = self.b_out[o];
            let row = o * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                z += self.w_out[row + d] * cache.pooled[d];
            }
            if o == 0 {
                // 情绪效价使用 tanh + 加权 MSE（与 BCE 梯度量级对齐）
                let yhat = z.tanh();
                let diff = yhat - sample.target[0].clamp(-1.0, 1.0);
                loss += 1.2 * diff * diff / (GWT_OUT_DIM as f64);
                dz[0] = 2.4 * diff * (1.0 - yhat * yhat) / (GWT_OUT_DIM as f64);
            } else {
                // 其余 5 个 [0,1] 广播量使用平滑 BCE
                let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
                let y = sample.target[o].clamp(0.0, 1.0);
                loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) / (GWT_OUT_DIM as f64);
                dz[o] = (p - y) / (GWT_OUT_DIM as f64);
            }
        }

        let mut d_pooled = [0.0_f64; ATTN_D_MODEL];
        for o in 0..GWT_OUT_DIM {
            g.b_out[o] = dz[o];
            let row = o * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                g.w_out[row + d] = dz[o] * cache.pooled[d];
                d_pooled[d] += dz[o] * self.w_out[row + d];
            }
        }

        let dx_in = self
            .workspace_transformer
            .backward_from_pooled_grad_with_input(&cache, &d_pooled, &mut g.tb);

        for d in 0..ATTN_D_MODEL {
            g.cls_token[d] += dx_in[0][d];
        }
        for r in 0..GWT_NUM_REGIONS {
            let w_base = r * ATTN_D_MODEL * GWT_REGION_IN_DIM;
            let b_base = r * ATTN_D_MODEL;
            for d in 0..ATTN_D_MODEL {
                let dt = dx_in[r + 1][d];
                g.region_embed[b_base + d] += dt;
                let dpre = dt * silu_deriv(pre_act[r][d]);
                g.b_reg[b_base + d] += dpre;
                let row = w_base + d * GWT_REGION_IN_DIM;
                for c in 0..GWT_REGION_IN_DIM {
                    g.w_reg[row + c] += dpre * sample.input.regions[r][c];
                }
            }
        }

        (loss, g)
    }

    pub fn eval_loss(&self, samples: &[GlobalWorkspaceSample]) -> f64 {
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
        samples: &[GlobalWorkspaceSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc = GwtGrads::zeros();
        for s in samples {
            let (l, g) = self.loss_and_grads_internal(s);
            total_loss += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                *wi = *wi * (1.0 - lr * wd) - lr * (gi * inv_n).clamp(-3.0, 3.0);
            }
        };
        apply(&mut self.w_reg, &acc.w_reg, weight_decay);
        apply(&mut self.b_reg, &acc.b_reg, 0.0);
        apply(&mut self.region_embed, &acc.region_embed, weight_decay);
        apply(&mut self.cls_token, &acc.cls_token, weight_decay);
        acc.tb.scale(inv_n);
        self.workspace_transformer
            .apply_grads(&acc.tb, lr, weight_decay);
        apply(&mut self.w_out, &acc.w_out, weight_decay);
        apply(&mut self.b_out, &acc.b_out, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total_loss * inv_n
    }
}

/// 全局工作空间先验引导数据集：训练 8 大脑区在真实复杂冲突情境下的自适应注意竞争与统一广播。
pub fn bootstrap_global_workspace_dataset() -> Vec<GlobalWorkspaceSample> {
    vec![
        // 1. 白天精力充沛 + 熟人热聊 + 无委屈 → 高精力、正效价、低克制、高拆句生动度
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.85, 0.15, 0.72, 0.70, 0.12, 0.05],  // circadian
                    [0.65, 0.25, 0.15, 0.45, -0.20, 0.30], // wm
                    [0.10, 0.08, 0.90, 0.10, 0.08, -0.04], // tom
                    [0.45, 0.02, 0.02, 0.05, 0.03, 0.02],  // mood_acc
                    [0.85, 0.80, 0.82, 0.75, 0.0, 1.0],    // rel
                    [0.60, 0.30, 0.0, 0.0, 1.0, 0.30],     // life
                    [0.65, 0.68, 0.05, 0.10, 0.55, 0.62],  // mm
                    [0.05, 0.60, 0.15, 0.08, 0.85, 0.80],  // sm
                ],
            },
            target: [0.68, 0.68, 0.86, 0.12, 0.88, 0.10],
        },
        // 2. 刚被凶完有强委屈余震 + 对方冷回“没事”(ToM 76% 潜台词) → 负效价不秒原谅、偏克制、碎句收敛、暂缓主动打扰
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.55, 0.42, 0.45, 0.35, 0.35, 0.20],
                    [0.40, -0.25, 0.10, -0.15, 0.25, -0.35],
                    [0.25, 0.82, 0.40, 0.58, -0.18, 0.16],
                    [-0.55, 0.82, 0.65, 0.72, 0.65, 0.75],
                    [0.78, 0.55, 0.68, 0.70, 0.0, 1.0],
                    [0.50, 0.40, 0.0, 0.0, 1.0, 0.10],
                    [-0.45, 0.48, 0.55, 0.60, -0.35, 0.45],
                    [0.10, 0.20, 0.15, 0.12, 0.50, 0.30],
                ],
            },
            target: [-0.62, 0.46, 0.48, 0.76, 0.24, 0.78],
        },
        // 3. 凌晨 2 点困倦睡眠压高 + 熟人温和闲聊 → 低精力、温和轻声、高主动打扰抑制
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.18, 0.88, 0.52, 0.20, 0.68, 0.86],
                    [0.45, 0.15, -0.15, 0.10, 0.15, -0.20],
                    [0.20, 0.15, 0.72, 0.32, -0.05, 0.06],
                    [0.18, 0.05, 0.05, 0.08, 0.05, 0.02],
                    [0.82, 0.65, 0.80, 0.80, 0.0, 1.0],
                    [0.0, 0.80, 1.0, 0.0, 0.2, 0.05],
                    [0.15, 0.22, 0.08, 0.18, 0.18, 0.25],
                    [0.05, 0.25, 0.10, 0.15, 0.45, 0.25],
                ],
            },
            target: [0.16, 0.24, 0.20, 0.58, 0.42, 0.84],
        },
        // 4. 对方手头极忙/想独处（ToM busy=0.90, space=0.85）→ 强克制、精简不连发、强压制主动找人
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.75, 0.22, 0.60, 0.55, 0.18, 0.08],
                    [0.35, 0.05, 0.0, 0.05, 0.10, -0.15],
                    [0.90, 0.18, 0.22, 0.86, -0.28, 0.24],
                    [0.05, 0.08, 0.15, 0.12, 0.08, 0.10],
                    [0.72, 0.55, 0.70, 0.65, 0.0, 1.0],
                    [0.30, 0.35, 0.0, 1.0, 0.0, 0.10],
                    [0.05, 0.35, 0.10, 0.15, 0.12, 0.40],
                    [0.05, 0.20, 0.10, 0.10, 0.40, 0.35],
                ],
            },
            target: [0.05, 0.32, 0.70, 0.82, 0.18, 0.92],
        },
        // 5. 大群热聊且需要克制（is_group=1, 陌生偏多）→ 高边界克制、温和中性
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.72, 0.28, 0.58, 0.50, 0.45, 0.12],
                    [0.25, 0.0, 0.0, -0.10, 0.35, -0.10],
                    [0.30, 0.12, 0.65, 0.38, -0.10, 0.10],
                    [0.02, 0.05, 0.25, 0.15, 0.08, 0.12],
                    [0.38, 0.30, 0.35, 0.32, 1.0, 0.0],
                    [0.40, 0.25, 0.0, 0.0, 0.8, 0.15],
                    [0.10, 0.45, 0.05, 0.10, 0.12, 0.45],
                    [0.20, 0.15, 0.35, 0.10, 0.25, 0.25],
                ],
            },
            target: [0.08, 0.40, 0.68, 0.84, 0.28, 0.82],
        },
        // 6. 硬件低电量过热（#31 本体疲惫=0.94）即便白天也感到疲惫收敛
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.68, 0.35, 0.55, 0.45, 0.25, 0.15],
                    [0.30, 0.05, 0.0, 0.10, 0.05, 0.0],
                    [0.15, 0.10, 0.80, 0.15, 0.0, 0.0],
                    [0.15, 0.05, 0.05, 0.08, 0.05, 0.02],
                    [0.80, 0.70, 0.78, 0.75, 0.0, 1.0],
                    [0.50, 0.30, 0.0, 0.0, 0.5, 0.15],
                    [0.15, 0.32, 0.05, 0.15, 0.18, 0.35],
                    [0.20, 0.20, 0.15, 0.94, 0.45, 0.18],
                ],
            },
            target: [-0.08, 0.26, 0.22, 0.62, 0.32, 0.76],
        },
        // 7. 过去发语音被狠狠嫌弃的躯体记忆触发（#25 somatic_val=-0.75）→ 谨慎收敛情绪、降低唤醒
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.65, 0.30, 0.58, 0.50, 0.25, 0.15],
                    [0.92, -0.75, -0.30, -0.30, 0.55, -0.60],
                    [0.20, 0.22, 0.60, 0.35, -0.08, 0.08],
                    [-0.15, 0.25, 0.30, 0.25, 0.15, 0.25],
                    [0.75, 0.60, 0.70, 0.72, 0.0, 1.0],
                    [0.50, 0.25, 0.0, 0.0, 0.8, 0.10],
                    [-0.10, 0.35, 0.15, 0.25, 0.05, 0.38],
                    [0.05, 0.35, 0.10, 0.10, 0.65, 0.40],
                ],
            },
            target: [-0.38, 0.34, 0.56, 0.72, 0.36, 0.72],
        },
        // 8. 倾诉难过且表里一致（#23 低效价 + #27 耐心高/想陪伴）→ 温柔共情、不高亢但敞开陪伴
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.65, 0.32, 0.50, 0.45, 0.18, 0.15],
                    [0.55, -0.10, 0.15, 0.35, -0.15, 0.25],
                    [0.10, 0.15, 0.88, 0.12, 0.06, -0.04],
                    [-0.10, 0.05, 0.05, 0.08, 0.04, 0.02],
                    [0.86, 0.65, 0.88, 0.90, 0.0, 1.0],
                    [0.50, 0.30, 0.0, 0.0, 1.0, 0.15],
                    [-0.65, 0.55, 0.10, 0.88, -0.40, 0.52],
                    [0.05, 0.82, 0.15, 0.08, 0.92, 0.55],
                ],
            },
            target: [-0.18, 0.48, 0.64, 0.24, 0.68, 0.22],
        },
        // 9. 普通白天平和日常纯文本私聊（高记忆召回置信度 0.88 但无负躯体标记、is_direct=0）→ 自然温和偏暖，杜绝虚假负漂移
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.92, 0.10, 0.52, 0.55, 0.28, 0.06],
                    [0.88, 0.02, 0.04, 0.05, 0.0, 0.05],
                    [0.12, 0.16, 0.82, 0.15, 0.0, 0.02],
                    [0.05, 0.02, 0.05, 0.10, 0.06, 0.03],
                    [0.65, 0.55, 0.60, 0.58, 0.0, 0.0],
                    [0.40, 0.25, 0.0, 0.0, 0.0, 0.12],
                    [0.18, 0.42, 0.0, 0.05, 0.15, 0.42],
                    [0.05, 0.35, 0.10, 0.08, 0.65, 0.55],
                ],
            },
            target: [0.24, 0.45, 0.86, 0.22, 0.72, 0.22],
        },
        // 10. 傍晚放松随便聊聊（高记忆置信度 0.85、中性偏暖、熟人私聊）→ 自然温和不压抑
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.68, 0.28, 0.56, 0.50, 0.22, 0.12],
                    [0.85, 0.12, 0.08, 0.20, -0.05, 0.10],
                    [0.10, 0.12, 0.85, 0.14, 0.04, 0.0],
                    [0.18, 0.02, 0.04, 0.08, 0.04, 0.02],
                    [0.80, 0.70, 0.75, 0.72, 0.0, 0.0],
                    [0.60, 0.35, 0.0, 0.0, 1.0, 0.12],
                    [0.25, 0.45, 0.0, 0.05, 0.22, 0.45],
                    [0.05, 0.45, 0.10, 0.08, 0.72, 0.62],
                ],
            },
            target: [0.34, 0.48, 0.70, 0.20, 0.76, 0.20],
        },
        // 11. 刚认识不久的新房温和打招呼（高自我背景置信度 0.86、中性效价、无委屈）→ 礼貌温和正效价
        GlobalWorkspaceSample {
            input: GlobalWorkspaceInput {
                regions: [
                    [0.85, 0.14, 0.50, 0.50, 0.30, 0.08],
                    [0.86, 0.0, 0.0, 0.0, 0.0, 0.0],
                    [0.15, 0.12, 0.80, 0.18, 0.0, 0.02],
                    [0.0, 0.01, 0.02, 0.08, 0.05, 0.01],
                    [0.50, 0.50, 0.50, 0.50, 0.0, 0.0],
                    [0.40, 0.10, 0.0, 0.0, 0.0, 0.10],
                    [0.12, 0.40, 0.0, 0.05, 0.12, 0.40],
                    [0.05, 0.35, 0.10, 0.08, 0.65, 0.55],
                ],
            },
            target: [0.18, 0.42, 0.82, 0.28, 0.68, 0.28],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_workspace_analytical_gradients_match_finite_differences() {
        let net = NeuralGlobalWorkspaceTransformer::init_seeded(1232);
        assert_eq!(net.param_count(), GLOBAL_WORKSPACE_PARAM_COUNT);
        let sample = &bootstrap_global_workspace_dataset()[1];
        let (_, g) = net.loss_and_grads_internal(sample);
        let eps = 1e-5;

        for idx in [0usize, 173, g.w_reg.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_reg[idx] += eps;
            m.w_reg[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w_reg[idx] - num).abs() < 1e-5, "w_reg[{idx}]");
        }
        for idx in [0usize, 5, ATTN_D_MODEL - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.cls_token[idx] += eps;
            m.cls_token[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.cls_token[idx] - num).abs() < 1e-5, "cls_token[{idx}]");
        }
        for idx in [0usize, 81, g.tb.w_q.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.workspace_transformer.w_q[idx] += eps;
            m.workspace_transformer.w_q[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.tb.w_q[idx] - num).abs() < 1e-5, "tb.w_q[{idx}]");
        }
        for idx in [0usize, 19, g.w_out.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w_out[idx] += eps;
            m.w_out[idx] -= eps;
            let num = (p.loss_and_grads_internal(sample).0 - m.loss_and_grads_internal(sample).0)
                / (2.0 * eps);
            assert!((g.w_out[idx] - num).abs() < 1e-5, "w_out[{idx}]");
        }
    }

    #[test]
    fn global_workspace_arbitrates_brain_regions_via_self_attention() {
        let mut net = NeuralGlobalWorkspaceTransformer::bootstrapped(2026_1232);
        let data = bootstrap_global_workspace_dataset();

        let lively = net.broadcast(&data[0].input);
        let hurt_masked = net.broadcast(&data[1].input);
        let busy_space = net.broadcast(&data[3].input);
        let low_batt = net.broadcast(&data[5].input);

        let sum_attn: f64 = lively.region_attention.iter().sum();
        assert!((sum_attn - 1.0).abs() < 1e-6);
        assert!(lively.global_valence > 0.45 && lively.global_energy > 0.72);
        assert!(hurt_masked.global_valence < -0.35 && hurt_masked.global_restraint > 0.60);
        assert!(
            busy_space.initiative_suppression > 0.78 && busy_space.prosody_granularity_gain < 0.82
        );
        assert!(low_batt.global_energy < 0.35, "low_batt={low_batt:?}");
        // 校验高自我背景置信度的普通纯文本私聊保持温和正向效价（绝不负漂移）
        let calm_dm = net.broadcast(&data[8].input);
        assert!(
            calm_dm.global_valence > 0.10 && calm_dm.global_energy > 0.70,
            "calm_dm={calm_dm:?}"
        );
    }
}
