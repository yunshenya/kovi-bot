// SPDX-License-Identifier: GPL-3.0-only
//! 多模态 Set-Attention 感知融合网 + 自蒸馏神经工具路由网（WP-N ③，5,527 参数纯 Rust）。
//!
//! 包含两个核心神经模块：
//! 1. **`SetAttentionEncoder`（2,144 参数）**：
//!    对齐 *Set Transformer*（Lee et al., 2019）与 *Attention Is All You Need*（Vaswani et al., 2017）的
//!    **4 头 Pooling by Multihead Attention（PMA）**，对任意数量、任意模态（视觉/语音/文字/遥测/雷达）
//!    的周围主体信号自动分配注意力权重 $\alpha_i$，输出可解释的“当前最关注谁/哪个异常源”与 16 维融合潜态，
//!    不再依赖手写 `max/mean` 粗暴池化；
//! 2. **`NeuralToolRouter`（3,383 参数）**：
//!    以 32 维 `[环境潜态(16) || 语义投影(16)]` 为输入，预测 7 类工具路由分布（无需工具 / 宿主机体检 /
//!    查服务日志 / 联网搜索 / 建提醒 / 写笔记 / 读笔记）。具备完整解析反向传播（带有限差分校验）与
//!    在线自蒸馏样本缓冲：Layer 2 每次真实调用工具都会自动反哺它；当置信度够高且为只读工具时，
//!    可在调大模型之前**微秒级预判并预取工具结果**，直接省掉一轮大模型往返延迟与 token。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use yunxi_contracts::embodiment::{ActorSignal, ModalityKind};
use yunxi_contracts::identity::SpaceId;

use super::hopfield_memory::{combine_context_and_text, text_to_semantic_16};
use super::semantic_embed::hybrid_semantic_similarity;

// ============================================================================
// Part A: Set-Attention 多模态感知融合编码器 (2,144 params)
// ============================================================================

pub const SIGNAL_FEAT_DIM: usize = 12;
pub const SET_D_MODEL: usize = 16;
pub const SET_NUM_HEADS: usize = 4;
pub const SET_D_HEAD: usize = SET_D_MODEL / SET_NUM_HEADS; // 4
pub const SET_D_FF: usize = 32;
pub const GIFT_EDGE_TYPES: usize = 4; // [reply_to_self, replied_by_self, same_speaker, indirect_peer]
pub const SET_ATTN_PARAM_COUNT: usize = (SET_D_MODEL * SIGNAL_FEAT_DIM + SET_D_MODEL) // 208
    + SET_D_MODEL // seed_q: 16
    + 3 * (SET_D_MODEL * SET_D_MODEL + SET_D_MODEL) // w_k/b_k, w_v/b_v, w_o/b_o: 816
    + (SET_D_FF * SET_D_MODEL + SET_D_FF + SET_D_MODEL * SET_D_FF + SET_D_MODEL) // ffn: 1072
    + (2 * SET_D_MODEL) // layernorm: 32
    + GIFT_EDGE_TYPES; // GIFT edge biases: 4 -> total 2,148

fn default_gift_edge_bias() -> [f64; GIFT_EDGE_TYPES] {
    // [直接回复/指向自己, 自己发出/自引用, 同说话人连续边, 间接旁观/指他人]
    [0.95, -0.45, 0.25, -0.35]
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetAttentionWeights {
    pub model_version: u64,
    pub w_in: Vec<f64>,
    pub b_in: Vec<f64>,
    pub seed_q: Vec<f64>,
    pub w_k: Vec<f64>,
    pub b_k: Vec<f64>,
    pub w_v: Vec<f64>,
    pub b_v: Vec<f64>,
    pub w_o: Vec<f64>,
    pub b_o: Vec<f64>,
    pub w_ff1: Vec<f64>,
    pub b_ff1: Vec<f64>,
    pub w_ff2: Vec<f64>,
    pub b_ff2: Vec<f64>,
    pub ln_gamma: Vec<f64>,
    pub ln_beta: Vec<f64>,
    /// GIFT (ACL 2023, arXiv:2305.09360): 4 种图边类型注意力偏置标量（每层仅 +4 参数）
    #[serde(default = "default_gift_edge_bias")]
    pub gift_edge_bias: [f64; GIFT_EDGE_TYPES],
}

impl SetAttentionWeights {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = Lcg::new(seed ^ 0x5345_5441_5454_4e31);
        let init_mat = |rows: usize, cols: usize, rng: &mut Lcg| -> Vec<f64> {
            let scale = (2.0 / cols as f64).sqrt();
            (0..rows * cols)
                .map(|_| (rng.next_f64() * 2.0 - 1.0) * scale)
                .collect()
        };

        // 赋予 seed_q 和 w_in 合理先验：优先聚焦 directed_at_self / salience / intensity 高的主体
        let mut w_in = init_mat(SET_D_MODEL, SIGNAL_FEAT_DIM, &mut rng);
        for d in 0..SIGNAL_FEAT_DIM.min(SET_D_MODEL) {
            w_in[d * SIGNAL_FEAT_DIM + d] += 0.65;
        }
        let mut seed_q = vec![0.15; SET_D_MODEL];
        seed_q[6] = 1.4; // directed_at_self
        seed_q[8] = 0.8; // intensity
        seed_q[9] = 1.2; // salience
        seed_q[7] = -0.6; // directed_at_other

        Self {
            model_version: 1,
            w_in,
            b_in: vec![0.0; SET_D_MODEL],
            seed_q,
            w_k: init_mat(SET_D_MODEL, SET_D_MODEL, &mut rng),
            b_k: vec![0.0; SET_D_MODEL],
            w_v: init_mat(SET_D_MODEL, SET_D_MODEL, &mut rng),
            b_v: vec![0.0; SET_D_MODEL],
            w_o: init_mat(SET_D_MODEL, SET_D_MODEL, &mut rng),
            b_o: vec![0.0; SET_D_MODEL],
            w_ff1: init_mat(SET_D_FF, SET_D_MODEL, &mut rng),
            b_ff1: vec![0.0; SET_D_FF],
            w_ff2: init_mat(SET_D_MODEL, SET_D_FF, &mut rng),
            b_ff2: vec![0.0; SET_D_MODEL],
            ln_gamma: vec![1.0; SET_D_MODEL],
            ln_beta: vec![0.0; SET_D_MODEL],
            gift_edge_bias: default_gift_edge_bias(),
        }
    }

    pub fn param_count(&self) -> usize {
        self.w_in.len()
            + self.b_in.len()
            + self.seed_q.len()
            + self.w_k.len()
            + self.b_k.len()
            + self.w_v.len()
            + self.b_v.len()
            + self.w_o.len()
            + self.b_o.len()
            + self.w_ff1.len()
            + self.b_ff1.len()
            + self.w_ff2.len()
            + self.b_ff2.len()
            + self.ln_gamma.len()
            + self.ln_beta.len()
            + self.gift_edge_bias.len()
    }
}

/// 单个主体的注意力焦点权重（前端神经仪表盘可直接可视化芸汐此刻在看谁）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActorAttentionWeight {
    pub actor_id: String,
    pub actor_label: String,
    pub weight: f64,
}

/// Set-Attention 多模态融合输出。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetAttentionOutput {
    pub fused_16: [f32; SET_D_MODEL],
    pub actor_weights: Vec<ActorAttentionWeight>,
    pub focus_actor: Option<String>,
    pub attention_entropy: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetAttentionEncoder {
    pub weights: SetAttentionWeights,
}

impl Default for SetAttentionEncoder {
    fn default() -> Self {
        Self::new(2026_1218)
    }
}

impl SetAttentionEncoder {
    pub fn new(seed: u64) -> Self {
        Self {
            weights: SetAttentionWeights::init_seeded(seed),
        }
    }

    /// 对无序多模态主体信号集合执行 4 头 PMA 融合，返回 16 维表征与可解释注意力分布。
    pub fn encode_signals(&self, signals: &[ActorSignal]) -> SetAttentionOutput {
        if signals.is_empty() {
            return SetAttentionOutput {
                fused_16: [0.0; SET_D_MODEL],
                actor_weights: Vec::new(),
                focus_actor: None,
                attention_entropy: 0.0,
            };
        }

        let n = signals.len();
        let mut keys = Vec::with_capacity(n);
        let mut vals = Vec::with_capacity(n);
        for sig in signals {
            let x = signal_to_vec12(sig);
            let h = linear_vec(&self.weights.w_in, &self.weights.b_in, &x, SET_D_MODEL)
                .into_iter()
                .map(silu)
                .collect::<Vec<_>>();
            let k = linear_vec(&self.weights.w_k, &self.weights.b_k, &h, SET_D_MODEL);
            let v = linear_vec(&self.weights.w_v, &self.weights.b_v, &h, SET_D_MODEL);
            keys.push(k);
            vals.push(v);
        }

        // 4 头缩放点积注意力，每头使用 seed_q 对应切片与所有信号 Key 做点积
        let scale = 1.0 / (SET_D_HEAD as f64).sqrt();
        let mut head_concat = [0.0_f64; SET_D_MODEL];
        let mut avg_attn = vec![0.0_f64; n];

        for head in 0..SET_NUM_HEADS {
            let off = head * SET_D_HEAD;
            let mut logits = Vec::with_capacity(n);
            for (i, sig) in signals.iter().enumerate() {
                let mut dot = 0.0;
                for d in 0..SET_D_HEAD {
                    dot += self.weights.seed_q[off + d] * keys[i][off + d];
                }
                // 加入显式显著度/指向偏置 + GIFT 边类型偏置（ACL 2023，每层 +4 参数）
                let edge_idx = if sig.directed_at_self >= 0.5 {
                    0 // reply / directed to self
                } else if sig.is_self {
                    1 // self-emitted
                } else if i > 0 && signals[i - 1].actor_id == sig.actor_id {
                    2 // same-speaker continuation edge
                } else {
                    3 // indirect peer
                };
                let gift_bias = self.weights.gift_edge_bias[edge_idx];
                let prior = 1.8 * (sig.directed_at_self as f64)
                    + 1.2 * (sig.salience as f64)
                    + 0.4 * (sig.intensity as f64)
                    - if sig.directed_at_other.is_some() {
                        0.8
                    } else {
                        0.0
                    }
                    - if sig.is_self { 1.2 } else { 0.0 }
                    + gift_bias;
                logits.push(dot * scale + prior);
            }
            let probs = softmax(&logits);
            for i in 0..n {
                avg_attn[i] += probs[i] / (SET_NUM_HEADS as f64);
                for d in 0..SET_D_HEAD {
                    head_concat[off + d] += probs[i] * vals[i][off + d];
                }
            }
        }

        let attn_out = linear_vec(
            &self.weights.w_o,
            &self.weights.b_o,
            &head_concat,
            SET_D_MODEL,
        );
        // Residual + LayerNorm + FFN
        let mut res1 = [0.0_f64; SET_D_MODEL];
        for i in 0..SET_D_MODEL {
            res1[i] = self.weights.seed_q[i] * 0.25 + attn_out[i];
        }
        let norm1 = layer_norm(&res1, &self.weights.ln_gamma, &self.weights.ln_beta);
        let ff1: Vec<f64> = linear_vec(&self.weights.w_ff1, &self.weights.b_ff1, &norm1, SET_D_FF)
            .into_iter()
            .map(silu)
            .collect();
        let ff2 = linear_vec(&self.weights.w_ff2, &self.weights.b_ff2, &ff1, SET_D_MODEL);
        let mut fused_16 = [0.0_f32; SET_D_MODEL];
        for i in 0..SET_D_MODEL {
            fused_16[i] = ((norm1[i] + ff2[i]).tanh()) as f32;
        }

        let attention_entropy = -avg_attn
            .iter()
            .filter(|&&p| p > 1e-12)
            .map(|&p| p * p.ln())
            .sum::<f64>();

        let mut actor_weights: Vec<ActorAttentionWeight> = signals
            .iter()
            .zip(avg_attn.iter())
            .map(|(s, &w)| ActorAttentionWeight {
                actor_id: s.actor_id.clone(),
                actor_label: s.actor_label.clone(),
                weight: w,
            })
            .collect();
        actor_weights.sort_by(|a, b| {
            b.weight
                .partial_cmp(&a.weight)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let focus_actor = actor_weights.first().map(|a| a.actor_label.clone());

        SetAttentionOutput {
            fused_16,
            actor_weights,
            focus_actor,
            attention_entropy,
        }
    }
}

fn signal_to_vec12(sig: &ActorSignal) -> [f64; SIGNAL_FEAT_DIM] {
    let mut v = [0.0_f64; SIGNAL_FEAT_DIM];
    match sig.modality {
        ModalityKind::TextStream => v[0] = 1.0,
        ModalityKind::AudioSpeech => v[1] = 1.0,
        ModalityKind::VisionScene => v[2] = 1.0,
        ModalityKind::TouchOrImu => v[3] = 1.0,
        ModalityKind::ProximityOrRadar => v[4] = 1.0,
        ModalityKind::SystemTelemetry | ModalityKind::Custom(_) => v[5] = 1.0,
    }
    v[6] = sig.directed_at_self.clamp(0.0, 1.0) as f64;
    v[7] = if sig.directed_at_other.is_some() {
        1.0
    } else {
        0.0
    };
    v[8] = sig.intensity.clamp(0.0, 1.0) as f64;
    v[9] = sig.salience.clamp(0.0, 1.0) as f64;
    v[10] = if sig.is_self { 1.0 } else { 0.0 };
    v[11] = if sig.closed_loop { 1.0 } else { 0.0 };
    v
}

// ============================================================================
// Part B: 自蒸馏神经工具路由网 (3,383 params)
// ============================================================================

pub const ROUTER_IN_DIM: usize = 32;
pub const ROUTER_H1: usize = 48;
pub const ROUTER_H2: usize = 32;
pub const ROUTER_CLASSES: usize = 7;
pub const ROUTER_PARAM_COUNT: usize = (ROUTER_H1 * ROUTER_IN_DIM + ROUTER_H1)
    + (ROUTER_H2 * ROUTER_H1 + ROUTER_H2)
    + (ROUTER_CLASSES * ROUTER_H2 + ROUTER_CLASSES); // 1584 + 1568 + 231 = 3,383

const MAX_DISTILL_SAMPLES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRouteClass {
    NoTool = 0,
    InspectHost = 1,
    InspectService = 2,
    SearchWeb = 3,
    CreateReminder = 4,
    SaveNote = 5,
    ReadNotes = 6,
}

impl ToolRouteClass {
    pub const ALL: [Self; ROUTER_CLASSES] = [
        Self::NoTool,
        Self::InspectHost,
        Self::InspectService,
        Self::SearchWeb,
        Self::CreateReminder,
        Self::SaveNote,
        Self::ReadNotes,
    ];

    pub fn from_tool_name(name: &str) -> Self {
        match name {
            "inspect_host" => Self::InspectHost,
            "inspect_service" => Self::InspectService,
            "search_web" | "check_url" => Self::SearchWeb,
            "create_reminder" | "list_reminders" | "delete_reminder" => Self::CreateReminder,
            "save_note" => Self::SaveNote,
            "read_notes" => Self::ReadNotes,
            _ => Self::NoTool,
        }
    }

    pub fn as_tool_name(self) -> Option<&'static str> {
        match self {
            Self::NoTool => None,
            Self::InspectHost => Some("inspect_host"),
            Self::InspectService => Some("inspect_service"),
            Self::SearchWeb => Some("search_web"),
            Self::CreateReminder => Some("create_reminder"),
            Self::SaveNote => Some("save_note"),
            Self::ReadNotes => Some("read_notes"),
        }
    }

    /// 是否允许神经路由网在调大模型前**无副作用预取**（仅限只读工具，绝不预写/改状态）。
    pub fn is_safe_readonly_prefetch(self) -> bool {
        matches!(
            self,
            Self::InspectHost | Self::InspectService | Self::ReadNotes
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRouterWeights {
    pub model_version: u64,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub w3: Vec<f64>,
    pub b3: Vec<f64>,
}

impl ToolRouterWeights {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = Lcg::new(seed ^ 0x524f_5554_4552_3031);
        let init_mat = |rows: usize, cols: usize, rng: &mut Lcg| -> Vec<f64> {
            let scale = (2.0 / cols as f64).sqrt();
            (0..rows * cols)
                .map(|_| (rng.next_f64() * 2.0 - 1.0) * scale)
                .collect()
        };
        Self {
            model_version: 1,
            w1: init_mat(ROUTER_H1, ROUTER_IN_DIM, &mut rng),
            b1: vec![0.0; ROUTER_H1],
            w2: init_mat(ROUTER_H2, ROUTER_H1, &mut rng),
            b2: vec![0.0; ROUTER_H2],
            w3: init_mat(ROUTER_CLASSES, ROUTER_H2, &mut rng),
            b3: vec![0.0; ROUTER_CLASSES],
        }
    }

    pub fn param_count(&self) -> usize {
        self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
            + self.w3.len()
            + self.b3.len()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouterDistillSample {
    /// 由服务在获准提交时写入。离线或旧版未标记样本不进入实时训练和导出。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_space: Option<SpaceId>,
    pub input_32: [f32; ROUTER_IN_DIM],
    pub target: ToolRouteClass,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRoutePrediction {
    pub predicted: ToolRouteClass,
    pub tool_name: Option<String>,
    pub confidence: f64,
    pub probs: [f64; ROUTER_CLASSES],
    pub allow_speculative_prefetch: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralToolRouter {
    pub weights: ToolRouterWeights,
    pub distill_buffer: VecDeque<RouterDistillSample>,
    pub total_predictions: u64,
    pub speculative_prefetches: u64,
}

impl Default for NeuralToolRouter {
    fn default() -> Self {
        Self::bootstrapped(2026_1218)
    }
}

impl NeuralToolRouter {
    pub fn new(seed: u64) -> Self {
        Self {
            weights: ToolRouterWeights::init_seeded(seed),
            distill_buffer: VecDeque::new(),
            total_predictions: 0,
            speculative_prefetches: 0,
        }
    }

    /// 构造并冷启动预训练 3,383 参数工具路由网（纯 Rust 毫秒级训练完毕）。
    pub fn bootstrapped(seed: u64) -> Self {
        let mut router = Self::new(seed);
        let ds = bootstrap_router_dataset();
        for _ in 0..220 {
            let _ = router.train_epoch(&ds, 0.38, 1e-3);
        }
        router
    }

    /// 自检并修复历史误预取反馈环导致的路由漂移（例如日常闲聊被 99% 误判成 `inspect_host`）。
    pub fn ensure_unpoisoned(&mut self) -> bool {
        let zero_ctx = [0.0_f32; 16];
        let casual_probes = ["你好呀", "你连发四句", "分开发", "马上睡觉了"];
        let poisoned_probes = casual_probes
            .iter()
            .filter(|q| {
                let x = combine_context_and_text(&zero_ctx, q);
                let cache = self.forward_cache(&x);
                cache.probs[ToolRouteClass::InspectHost as usize] >= 0.65
            })
            .count();
        let host_ratio = if self.distill_buffer.len() >= 10 {
            let host_cnt = self
                .distill_buffer
                .iter()
                .filter(|s| s.target == ToolRouteClass::InspectHost)
                .count();
            (host_cnt as f64) / (self.distill_buffer.len() as f64)
        } else {
            0.0
        };
        if poisoned_probes >= 2 || host_ratio > 0.75 {
            *self = Self::bootstrapped(2026_1218);
            true
        } else {
            false
        }
    }

    fn forward_cache(&self, x: &[f32; ROUTER_IN_DIM]) -> RouterCache {
        let mut pre1 = [0.0_f64; ROUTER_H1];
        let mut h1 = [0.0_f64; ROUTER_H1];
        for i in 0..ROUTER_H1 {
            let mut sum = self.weights.b1[i];
            let row = i * ROUTER_IN_DIM;
            for (j, &xj) in x.iter().enumerate() {
                sum += self.weights.w1[row + j] * (xj as f64);
            }
            pre1[i] = sum;
            h1[i] = silu(sum);
        }
        let mut pre2 = [0.0_f64; ROUTER_H2];
        let mut h2 = [0.0_f64; ROUTER_H2];
        for i in 0..ROUTER_H2 {
            let mut sum = self.weights.b2[i];
            let row = i * ROUTER_H1;
            for (j, &h1j) in h1.iter().enumerate() {
                sum += self.weights.w2[row + j] * h1j;
            }
            pre2[i] = sum;
            h2[i] = silu(sum);
        }
        let mut logits = [0.0_f64; ROUTER_CLASSES];
        for (i, l_val) in logits.iter_mut().enumerate() {
            let mut sum = self.weights.b3[i];
            let row = i * ROUTER_H2;
            for (j, &h2j) in h2.iter().enumerate() {
                sum += self.weights.w3[row + j] * h2j;
            }
            *l_val = sum;
        }
        let probs_vec = softmax(&logits);
        let mut probs = [0.0_f64; ROUTER_CLASSES];
        probs.copy_from_slice(&probs_vec);
        RouterCache {
            pre1,
            h1,
            pre2,
            h2,
            probs,
        }
    }

    pub fn predict(&mut self, context_16: &[f32; 16], text: &str) -> ToolRoutePrediction {
        let x = combine_context_and_text(context_16, text);
        let pred = self.predict_raw(&x);
        self.total_predictions = self.total_predictions.saturating_add(1);
        if pred.allow_speculative_prefetch {
            self.speculative_prefetches = self.speculative_prefetches.saturating_add(1);
        }
        pred
    }

    pub fn predict_raw(&self, x: &[f32; ROUTER_IN_DIM]) -> ToolRoutePrediction {
        let cache = self.forward_cache(x);
        let mut best_idx = 0usize;
        let mut best_p = cache.probs[0];
        for (i, &p) in cache.probs.iter().enumerate().skip(1) {
            if p > best_p {
                best_p = p;
                best_idx = i;
            }
        }
        let predicted = ToolRouteClass::ALL[best_idx];
        let allow_speculative_prefetch = predicted.is_safe_readonly_prefetch() && best_p >= 0.65;
        ToolRoutePrediction {
            predicted,
            tool_name: predicted.as_tool_name().map(ToString::to_string),
            confidence: best_p,
            probs: cache.probs,
            allow_speculative_prefetch,
        }
    }

    /// 记录 Layer 2 实际选择调用的工具作为自蒸馏样本（供后台睡眠巩固训练）。
    pub fn record_distill_sample(
        &mut self,
        context_16: &[f32; 16],
        text: &str,
        actual_tool_name: Option<&str>,
        now_ms: i64,
    ) {
        self.record_distill_sample_in(None, context_16, text, actual_tool_name, now_ms);
    }

    pub fn record_distill_sample_in(
        &mut self,
        live_space: Option<&SpaceId>,
        context_16: &[f32; 16],
        text: &str,
        actual_tool_name: Option<&str>,
        now_ms: i64,
    ) {
        let target = actual_tool_name
            .map(ToolRouteClass::from_tool_name)
            .unwrap_or(ToolRouteClass::NoTool);
        let sample = RouterDistillSample {
            live_space: live_space.cloned(),
            input_32: combine_context_and_text(context_16, text),
            target,
            at_ms: now_ms,
        };
        if self.distill_buffer.len() >= MAX_DISTILL_SAMPLES {
            self.distill_buffer.pop_front();
        }
        self.distill_buffer.push_back(sample);
    }

    #[allow(clippy::needless_range_loop)]
    pub fn loss_and_grads(&self, sample: &RouterDistillSample) -> (f64, RouterGrads) {
        let mut g = RouterGrads::zeros();
        let c = self.forward_cache(&sample.input_32);
        let tgt = sample.target as usize;
        let loss = -c.probs[tgt].max(1e-12).ln();

        let mut dlogits = c.probs;
        dlogits[tgt] -= 1.0;

        let mut dh2 = [0.0_f64; ROUTER_H2];
        for i in 0..ROUTER_CLASSES {
            g.b3[i] += dlogits[i];
            let row = i * ROUTER_H2;
            for j in 0..ROUTER_H2 {
                g.w3[row + j] += dlogits[i] * c.h2[j];
                dh2[j] += dlogits[i] * self.weights.w3[row + j];
            }
        }
        let mut dh1 = [0.0_f64; ROUTER_H1];
        for i in 0..ROUTER_H2 {
            let dpre2 = dh2[i] * silu_deriv(c.pre2[i]);
            g.b2[i] += dpre2;
            let row = i * ROUTER_H1;
            for j in 0..ROUTER_H1 {
                g.w2[row + j] += dpre2 * c.h1[j];
                dh1[j] += dpre2 * self.weights.w2[row + j];
            }
        }
        for i in 0..ROUTER_H1 {
            let dpre1 = dh1[i] * silu_deriv(c.pre1[i]);
            g.b1[i] += dpre1;
            let row = i * ROUTER_IN_DIM;
            for (j, &xj) in sample.input_32.iter().enumerate() {
                g.w1[row + j] += dpre1 * (xj as f64);
            }
        }
        (loss, g)
    }

    pub fn train_epoch(
        &mut self,
        batch: &[RouterDistillSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if batch.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc = RouterGrads::zeros();
        for s in batch {
            let (l, g) = self.loss_and_grads(s);
            total_loss += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (batch.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], decay: f64| {
            for (wi, &gi) in w.iter_mut().zip(g.iter()) {
                let grad = (gi * inv_n).clamp(-5.0, 5.0);
                *wi = *wi * (1.0 - lr * decay) - lr * grad;
            }
        };
        apply(&mut self.weights.w1, &acc.w1, weight_decay);
        apply(&mut self.weights.b1, &acc.b1, 0.0);
        apply(&mut self.weights.w2, &acc.w2, weight_decay);
        apply(&mut self.weights.b2, &acc.b2, 0.0);
        apply(&mut self.weights.w3, &acc.w3, weight_decay);
        apply(&mut self.weights.b3, &acc.b3, 0.0);
        self.weights.model_version = self.weights.model_version.saturating_add(1);
        total_loss * inv_n
    }

    pub fn eval_accuracy(&self, batch: &[RouterDistillSample]) -> f64 {
        if batch.is_empty() {
            return 1.0;
        }
        let ok = batch
            .iter()
            .filter(|s| self.predict_raw(&s.input_32).predicted == s.target)
            .count();
        (ok as f64) / (batch.len() as f64)
    }
}

struct RouterCache {
    pre1: [f64; ROUTER_H1],
    h1: [f64; ROUTER_H1],
    pre2: [f64; ROUTER_H2],
    h2: [f64; ROUTER_H2],
    probs: [f64; ROUTER_CLASSES],
}

#[derive(Clone, Debug)]
pub struct RouterGrads {
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub w3: Vec<f64>,
    pub b3: Vec<f64>,
}

impl RouterGrads {
    fn zeros() -> Self {
        Self {
            w1: vec![0.0; ROUTER_H1 * ROUTER_IN_DIM],
            b1: vec![0.0; ROUTER_H1],
            w2: vec![0.0; ROUTER_H2 * ROUTER_H1],
            b2: vec![0.0; ROUTER_H2],
            w3: vec![0.0; ROUTER_CLASSES * ROUTER_H2],
            b3: vec![0.0; ROUTER_CLASSES],
        }
    }

    fn add_assign(&mut self, other: &Self) {
        for (a, b) in self.w1.iter_mut().zip(&other.w1) {
            *a += *b;
        }
        for (a, b) in self.b1.iter_mut().zip(&other.b1) {
            *a += *b;
        }
        for (a, b) in self.w2.iter_mut().zip(&other.w2) {
            *a += *b;
        }
        for (a, b) in self.b2.iter_mut().zip(&other.b2) {
            *a += *b;
        }
        for (a, b) in self.w3.iter_mut().zip(&other.w3) {
            *a += *b;
        }
        for (a, b) in self.b3.iter_mut().zip(&other.b3) {
            *a += *b;
        }
    }
}

/// 生成多意图自蒸馏冷启动数据集（覆盖日常聊天与 6 类工具路由，用于冷启动及睡眠重放防遗忘）。
pub fn bootstrap_router_dataset() -> Vec<RouterDistillSample> {
    let ctx_zero = [0.0_f32; 16];
    let cases: &[(&str, ToolRouteClass)] = &[
        ("晚上吃啥火锅好呀", ToolRouteClass::NoTool),
        ("哈哈哈哈笑死我了", ToolRouteClass::NoTool),
        ("今天天气真舒服你在干嘛", ToolRouteClass::NoTool),
        ("早安芸汐睡醒没", ToolRouteClass::NoTool),
        ("最近玩什么游戏比较好玩", ToolRouteClass::NoTool),
        ("帮我查一下服务器磁盘还剩多少", ToolRouteClass::InspectHost),
        ("看看宿主机CPU和内存负载高不高", ToolRouteClass::InspectHost),
        ("帮我看看服务器磁盘和CPU负载", ToolRouteClass::InspectHost),
        ("即时体检一下机器健康状态", ToolRouteClass::InspectHost),
        ("查下服务器内存占用和磁盘空间", ToolRouteClass::InspectHost),
        (
            "查一下 kovi-bot.service 最近日志报错没",
            ToolRouteClass::InspectService,
        ),
        (
            "看看 nginx 服务状态和最近几行日志",
            ToolRouteClass::InspectService,
        ),
        (
            "帮我排查一下 systemd 服务日志异常",
            ToolRouteClass::InspectService,
        ),
        (
            "看下 kovi-bot 服务日志运行正常吗",
            ToolRouteClass::InspectService,
        ),
        (
            "帮我联网搜一下 Rust 最新版本特性",
            ToolRouteClass::SearchWeb,
        ),
        ("上网查一下今天的新闻和开源动态", ToolRouteClass::SearchWeb),
        ("搜索一下 Tokio 异步框架文档", ToolRouteClass::SearchWeb),
        ("联网查一下最新科技资讯", ToolRouteClass::SearchWeb),
        ("10分钟后提醒我喝水", ToolRouteClass::CreateReminder),
        (
            "建一个定时提醒明天早上九点开会",
            ToolRouteClass::CreateReminder,
        ),
        ("定个闹钟半小时后复查服务器", ToolRouteClass::CreateReminder),
        ("5分钟后记得提醒我起身活动", ToolRouteClass::CreateReminder),
        ("帮我把这条重点记到你的工作笔记里", ToolRouteClass::SaveNote),
        ("记住我喜欢喝温水写进笔记", ToolRouteClass::SaveNote),
        ("保存一条工作备忘笔记", ToolRouteClass::SaveNote),
        ("把这段结论记下来存进工作笔记", ToolRouteClass::SaveNote),
        ("翻一下你之前记过哪些工作笔记", ToolRouteClass::ReadNotes),
        ("查一下你的备忘笔记里写了什么", ToolRouteClass::ReadNotes),
        ("读取之前保存的笔记记录", ToolRouteClass::ReadNotes),
        ("给我看看你记下的所有工作笔记", ToolRouteClass::ReadNotes),
    ];

    cases
        .iter()
        .enumerate()
        .map(|(i, (text, cls))| RouterDistillSample {
            live_space: None,
            input_32: combine_context_and_text(&ctx_zero, text),
            target: *cls,
            at_ms: (i as i64) * 1_000,
        })
        .collect()
}

fn linear_vec(w: &[f64], b: &[f64], x: &[f64], out_dim: usize) -> Vec<f64> {
    let in_dim = x.len();
    let mut out = vec![0.0; out_dim];
    for i in 0..out_dim {
        let mut sum = b[i];
        let row = i * in_dim;
        for (j, &xj) in x.iter().enumerate() {
            sum += w[row + j] * xj;
        }
        out[i] = sum;
    }
    out
}

// ============================================================================
// Part C: 双塔开放工具路由网 BiEncoderToolRouter (1,857 params，零固定工具枚举！)
// ============================================================================

pub const BI_ENCODER_Q_IN: usize = 32;
pub const BI_ENCODER_Q_H: usize = 32;
pub const BI_ENCODER_LATENT: usize = 16;
pub const BI_ENCODER_PARAM_COUNT: usize = (BI_ENCODER_Q_H * BI_ENCODER_Q_IN + BI_ENCODER_Q_H) // 1056
    + (BI_ENCODER_LATENT * BI_ENCODER_Q_H + BI_ENCODER_LATENT) // 528
    + (BI_ENCODER_LATENT * BI_ENCODER_LATENT + BI_ENCODER_LATENT) // 272
    + 1; // beta_raw -> total 1,857

/// 任意动态注册工具/硬件动作的开放描述（无需写死枚举，热插拔第 N 个工具直接参与路由）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenToolDescriptor {
    pub name: String,
    pub description: String,
    pub readonly_safe: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenToolRouteScore {
    pub name: String,
    pub probability: f64,
    #[serde(default)]
    pub sigmoid_prob: f64,
    pub similarity: f64,
    pub readonly_safe: bool,
    /// Speculative Actions 净收益估计（毫秒节省 - 工具成本）
    #[serde(default)]
    pub speculative_net_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenToolRoutePrediction {
    pub selected_tool: Option<String>,
    pub confidence: f64,
    pub allow_speculative_prefetch: bool,
    /// TinyAgent ToolRAG 多标签只读并发预取清单（最多 2 个，经 Speculative Actions 成本模型过滤）
    #[serde(default)]
    pub prefetch_tools: Vec<String>,
    pub ranked: Vec<OpenToolRouteScore>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BiEncoderDistillSample {
    /// 由服务在获准提交时写入。离线或旧版未标记样本不进入实时训练和导出。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_space: Option<SpaceId>,
    pub query_32: [f32; BI_ENCODER_Q_IN],
    pub positive_tool_16: [f32; BI_ENCODER_LATENT],
    pub negative_tools_16: Vec<[f32; BI_ENCODER_LATENT]>,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BiEncoderRouterWeights {
    pub model_version: u64,
    pub w_q1: Vec<f64>,
    pub b_q1: Vec<f64>,
    pub w_q2: Vec<f64>,
    pub b_q2: Vec<f64>,
    pub w_t: Vec<f64>,
    pub b_t: Vec<f64>,
    pub beta_raw: f64,
}

impl BiEncoderRouterWeights {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = Lcg::new(seed ^ 0x4249_454e_434f_4445);
        let init_mat = |rows: usize, cols: usize, rng: &mut Lcg, mult: f64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * mult;
            (0..rows * cols)
                .map(|_| (rng.next_f64() * 2.0 - 1.0) * scale)
                .collect()
        };
        // 近恒等冷启动：保持后 16 维查询语义与工具描述 16 维语义同空间对齐，零训练即可路由任意新工具
        let mut w_q1 = init_mat(BI_ENCODER_Q_H, BI_ENCODER_Q_IN, &mut rng, 0.10);
        for i in 0..16 {
            w_q1[i * BI_ENCODER_Q_IN + (16 + i)] += 1.30;
            w_q1[(16 + i) * BI_ENCODER_Q_IN + i] += 0.35;
        }
        let mut w_q2 = init_mat(BI_ENCODER_LATENT, BI_ENCODER_Q_H, &mut rng, 0.10);
        for i in 0..BI_ENCODER_LATENT {
            w_q2[i * BI_ENCODER_Q_H + i] += 1.30;
        }
        let mut w_t = init_mat(BI_ENCODER_LATENT, BI_ENCODER_LATENT, &mut rng, 0.10);
        for i in 0..BI_ENCODER_LATENT {
            w_t[i * BI_ENCODER_LATENT + i] += 1.30;
        }
        Self {
            model_version: 1,
            w_q1,
            b_q1: vec![0.0; BI_ENCODER_Q_H],
            w_q2,
            b_q2: vec![0.0; BI_ENCODER_LATENT],
            w_t,
            b_t: vec![0.0; BI_ENCODER_LATENT],
            beta_raw: 2.2,
        }
    }

    pub fn param_count(&self) -> usize {
        self.w_q1.len()
            + self.b_q1.len()
            + self.w_q2.len()
            + self.b_q2.len()
            + self.w_t.len()
            + self.b_t.len()
            + 1
    }

    pub fn beta(&self) -> f64 {
        let sp = if self.beta_raw > 20.0 {
            self.beta_raw
        } else {
            (1.0 + self.beta_raw.exp()).ln()
        };
        sp + 1.5
    }
}

/// 1,857 参数双塔开放工具路由网：彻底脱离固定 7 类枚举，支持动态热插拔任意新工具/硬件动作，
/// 融合 ToolRet Hybrid 静态语义 + Tool2Vec 使用原型 EMA + TinyAgent 多标签预取与 Speculative Actions 成本门控。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BiEncoderToolRouter {
    pub weights: BiEncoderRouterWeights,
    pub distill_buffer: VecDeque<BiEncoderDistillSample>,
    /// Tool2Vec (2409.02141): 每个工具由真实调用日志滑动平均演化出的 16 维使用原型
    #[serde(default)]
    pub usage_prototypes: BTreeMap<String, [f32; BI_ENCODER_LATENT]>,
    pub total_routes: u64,
    pub open_prefetches: u64,
    #[serde(default)]
    pub prefetch_hits: u64,
}

impl Default for BiEncoderToolRouter {
    fn default() -> Self {
        Self::new(2026_1220)
    }
}

impl BiEncoderToolRouter {
    pub fn new(seed: u64) -> Self {
        Self {
            weights: BiEncoderRouterWeights::init_seeded(seed),
            distill_buffer: VecDeque::new(),
            usage_prototypes: BTreeMap::new(),
            total_routes: 0,
            open_prefetches: 0,
            prefetch_hits: 0,
        }
    }

    pub fn record_prefetch_hit(&mut self) {
        self.prefetch_hits = self.prefetch_hits.saturating_add(1);
    }

    fn encode_query_cache(
        &self,
        x: &[f32; BI_ENCODER_Q_IN],
    ) -> (
        [f64; BI_ENCODER_Q_H],
        [f64; BI_ENCODER_LATENT],
        [f64; BI_ENCODER_LATENT],
    ) {
        let mut h = [0.0_f64; BI_ENCODER_Q_H];
        for (i, hv) in h.iter_mut().enumerate() {
            let mut sum = self.weights.b_q1[i];
            let row = i * BI_ENCODER_Q_IN;
            for (j, &xj) in x.iter().enumerate() {
                sum += self.weights.w_q1[row + j] * (xj as f64);
            }
            *hv = sum.tanh();
        }
        let mut raw = [0.0_f64; BI_ENCODER_LATENT];
        for (i, rv) in raw.iter_mut().enumerate() {
            let mut sum = self.weights.b_q2[i];
            let row = i * BI_ENCODER_Q_H;
            for (j, &hj) in h.iter().enumerate() {
                sum += self.weights.w_q2[row + j] * hj;
            }
            *rv = sum;
        }
        let norm = l2_norm_16(&raw);
        (h, raw, norm)
    }

    fn encode_tool_cache(
        &self,
        t16: &[f32; BI_ENCODER_LATENT],
    ) -> ([f64; BI_ENCODER_LATENT], [f64; BI_ENCODER_LATENT]) {
        let mut raw = [0.0_f64; BI_ENCODER_LATENT];
        for (i, rv) in raw.iter_mut().enumerate() {
            let mut sum = self.weights.b_t[i];
            let row = i * BI_ENCODER_LATENT;
            for (j, &tj) in t16.iter().enumerate() {
                sum += self.weights.w_t[row + j] * (tj as f64);
            }
            *rv = sum;
        }
        let norm = l2_norm_16(&raw);
        (raw, norm)
    }

    /// 对任意动态候选工具清单执行双塔开放路由打分。
    pub fn route(
        &mut self,
        context_16: &[f32; 16],
        query_text: &str,
        candidates: &[OpenToolDescriptor],
    ) -> OpenToolRoutePrediction {
        self.total_routes = self.total_routes.saturating_add(1);
        if candidates.is_empty() {
            return OpenToolRoutePrediction {
                selected_tool: None,
                confidence: 1.0,
                allow_speculative_prefetch: false,
                prefetch_tools: Vec::new(),
                ranked: Vec::new(),
            };
        }
        let q32 = combine_context_and_text(context_16, query_text);
        let (_, _, q_vec) = self.encode_query_cache(&q32);
        let beta = self.weights.beta();

        let mut logits = Vec::with_capacity(candidates.len() + 1);
        let mut sims = Vec::with_capacity(candidates.len());
        let mut sig_probs = Vec::with_capacity(candidates.len());
        for cand in candidates {
            let combined = format!("{} {}", cand.name, cand.description);
            let mut t16 = text_to_semantic_16(&combined);
            // Tool2Vec: 若该工具已积累真实使用原型，以 0.70 描述 + 0.30 使用原型融合
            if let Some(proto) = self.usage_prototypes.get(&cand.name) {
                let mut norm_sq = 0.0_f32;
                for (dst, &p) in t16.iter_mut().zip(proto.iter()) {
                    *dst = 0.70 * *dst + 0.30 * p;
                    norm_sq += *dst * *dst;
                }
                let n = norm_sq.sqrt().max(1e-6);
                for dst in &mut t16 {
                    *dst /= n;
                }
            }
            let (_, t_vec) = self.encode_tool_cache(&t16);
            let cos: f64 = q_vec.iter().zip(t_vec.iter()).map(|(a, b)| a * b).sum();
            let (hyb, has_static) = hybrid_semantic_similarity(query_text, &combined);
            let sim = if has_static {
                (0.45 * cos + 0.55 * hyb).clamp(-1.0, 1.0)
            } else {
                let lex = bi_char_bigram_overlap(query_text, &combined);
                (cos + 0.70 * lex).clamp(-1.0, 1.0)
            };
            sims.push(sim);
            logits.push(beta * sim);
            // TinyAgent ToolRAG 多标签独立 sigmoid 概率（门槛 0.32）
            sig_probs.push(sigmoid(beta * (sim - 0.32)));
        }
        // 最后一个槽位表示“纯闲聊无需工具”中性基线（门槛相似度 ~ 0.24）
        logits.push(beta * 0.24);
        let probs = softmax(&logits);

        // Speculative Actions 成本模型：预估节省一次 LLM 往返 RTT (~1400ms) vs 工具平均成本 (~260ms)
        const SAVED_RTT_MS: f64 = 1400.0;
        const READONLY_TOOL_COST_MS: f64 = 260.0;
        let mut ranked: Vec<OpenToolRouteScore> = candidates
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let sp = sig_probs[i];
                let net_ms = if c.readonly_safe {
                    sp * SAVED_RTT_MS - READONLY_TOOL_COST_MS
                } else {
                    -READONLY_TOOL_COST_MS
                };
                OpenToolRouteScore {
                    name: c.name.clone(),
                    probability: probs[i],
                    sigmoid_prob: sp,
                    similarity: sims[i],
                    readonly_safe: c.readonly_safe,
                    speculative_net_ms: net_ms,
                }
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.probability
                .partial_cmp(&a.probability)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let no_tool_prob = *probs.last().unwrap_or(&0.0);
        let prefetch_tools: Vec<String> = ranked
            .iter()
            .filter(|s| {
                s.readonly_safe
                    && s.similarity >= 0.38
                    && s.sigmoid_prob >= 0.55
                    && s.speculative_net_ms > 180.0
            })
            .take(2)
            .map(|s| s.name.clone())
            .collect();

        let (selected_tool, confidence, allow_speculative_prefetch) = if let Some(top) =
            ranked.first()
            && top.probability > no_tool_prob
            && top.similarity >= 0.28
        {
            let prefetch = !prefetch_tools.is_empty()
                || (top.readonly_safe && top.probability >= 0.42 && top.similarity >= 0.38);
            if prefetch {
                self.open_prefetches = self.open_prefetches.saturating_add(1);
            }
            (Some(top.name.clone()), top.probability, prefetch)
        } else {
            (None, no_tool_prob, false)
        };

        OpenToolRoutePrediction {
            selected_tool,
            confidence,
            allow_speculative_prefetch,
            prefetch_tools,
            ranked,
        }
    }

    /// 记录一次真实工具调用到双塔自蒸馏缓冲（任意新工具均可直接学）。
    pub fn record_open_distill(
        &mut self,
        context_16: &[f32; 16],
        query_text: &str,
        chosen_tool_name: &str,
        candidates: &[OpenToolDescriptor],
        now_ms: i64,
    ) {
        self.record_open_distill_in(
            None,
            context_16,
            query_text,
            chosen_tool_name,
            candidates,
            now_ms,
        );
    }

    pub fn record_open_distill_in(
        &mut self,
        live_space: Option<&SpaceId>,
        context_16: &[f32; 16],
        query_text: &str,
        chosen_tool_name: &str,
        candidates: &[OpenToolDescriptor],
        now_ms: i64,
    ) {
        let Some(pos) = candidates.iter().find(|c| c.name == chosen_tool_name) else {
            return;
        };
        let pos_16 = text_to_semantic_16(&format!("{} {}", pos.name, pos.description));
        // Tool2Vec (2409.02141): 用真实查询语义滑动平均更新该工具的使用原型
        let q_sem = text_to_semantic_16(query_text);
        let entry = self
            .usage_prototypes
            .entry(chosen_tool_name.to_string())
            .or_insert(q_sem);
        let mut norm_sq = 0.0_f32;
        for (e, &q) in entry.iter_mut().zip(q_sem.iter()) {
            *e = 0.85 * *e + 0.15 * q;
            norm_sq += *e * *e;
        }
        let n = norm_sq.sqrt().max(1e-6);
        for e in entry.iter_mut() {
            *e /= n;
        }
        let negs: Vec<[f32; BI_ENCODER_LATENT]> = candidates
            .iter()
            .filter(|c| c.name != chosen_tool_name)
            .take(5)
            .map(|c| text_to_semantic_16(&format!("{} {}", c.name, c.description)))
            .collect();
        if negs.is_empty() {
            return;
        }
        let sample = BiEncoderDistillSample {
            live_space: live_space.cloned(),
            query_32: combine_context_and_text(context_16, query_text),
            positive_tool_16: pos_16,
            negative_tools_16: negs,
            at_ms: now_ms,
        };
        if self.distill_buffer.len() >= MAX_DISTILL_SAMPLES {
            self.distill_buffer.pop_front();
        }
        self.distill_buffer.push_back(sample);
    }

    #[allow(clippy::needless_range_loop)]
    pub fn contrastive_loss_and_grads(
        &self,
        sample: &BiEncoderDistillSample,
    ) -> (f64, BiEncoderGrads) {
        let mut g = BiEncoderGrads::zeros();
        let beta = self.weights.beta();
        let dbeta_draw = sigmoid(self.weights.beta_raw);
        let (h_q, raw_q, q) = self.encode_query_cache(&sample.query_32);

        let mut all_t: Vec<&[f32; BI_ENCODER_LATENT]> =
            Vec::with_capacity(1 + sample.negative_tools_16.len());
        all_t.push(&sample.positive_tool_16);
        for neg in &sample.negative_tools_16 {
            all_t.push(neg);
        }

        let mut caches = Vec::with_capacity(all_t.len());
        let mut logits = Vec::with_capacity(all_t.len());
        for t16 in &all_t {
            let (raw_t, t) = self.encode_tool_cache(t16);
            let sim: f64 = q.iter().zip(t.iter()).map(|(a, b)| a * b).sum();
            logits.push(beta * sim);
            caches.push((raw_t, t, sim));
        }
        let probs = softmax(&logits);
        let loss = -probs[0].max(1e-12).ln();

        let mut dq = [0.0_f64; BI_ENCODER_LATENT];
        for (i, (raw_t, t, sim)) in caches.iter().enumerate() {
            let target = if i == 0 { 1.0 } else { 0.0 };
            let dlogit = probs[i] - target;
            g.beta_raw += dlogit * (*sim) * dbeta_draw;
            for d in 0..BI_ENCODER_LATENT {
                dq[d] += dlogit * beta * t[d];
            }
            let mut dt = [0.0_f64; BI_ENCODER_LATENT];
            for d in 0..BI_ENCODER_LATENT {
                dt[d] = dlogit * beta * q[d];
            }
            let draw_t = l2_norm_16_backward(raw_t, t, &dt);
            let t16 = all_t[i];
            for r in 0..BI_ENCODER_LATENT {
                g.b_t[r] += draw_t[r];
                let row = r * BI_ENCODER_LATENT;
                for c in 0..BI_ENCODER_LATENT {
                    g.w_t[row + c] += draw_t[r] * (t16[c] as f64);
                }
            }
        }

        let draw_q = l2_norm_16_backward(&raw_q, &q, &dq);
        let mut dh = [0.0_f64; BI_ENCODER_Q_H];
        for r in 0..BI_ENCODER_LATENT {
            g.b_q2[r] += draw_q[r];
            let row = r * BI_ENCODER_Q_H;
            for c in 0..BI_ENCODER_Q_H {
                g.w_q2[row + c] += draw_q[r] * h_q[c];
                dh[c] += draw_q[r] * self.weights.w_q2[row + c];
            }
        }
        for r in 0..BI_ENCODER_Q_H {
            let dpre = dh[r] * (1.0 - h_q[r] * h_q[r]);
            g.b_q1[r] += dpre;
            let row = r * BI_ENCODER_Q_IN;
            for c in 0..BI_ENCODER_Q_IN {
                g.w_q1[row + c] += dpre * (sample.query_32[c] as f64);
            }
        }

        (loss, g)
    }

    pub fn train_epoch(&mut self, batch: &[BiEncoderDistillSample], lr: f64, decay: f64) -> f64 {
        if batch.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc = BiEncoderGrads::zeros();
        for s in batch {
            let (l, g) = self.contrastive_loss_and_grads(s);
            total_loss += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (batch.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], d: f64| {
            for (wi, &gi) in w.iter_mut().zip(g.iter()) {
                let grad = (gi * inv_n).clamp(-4.0, 4.0);
                *wi = *wi * (1.0 - lr * d) - lr * grad;
            }
        };
        apply(&mut self.weights.w_q1, &acc.w_q1, decay);
        apply(&mut self.weights.b_q1, &acc.b_q1, 0.0);
        apply(&mut self.weights.w_q2, &acc.w_q2, decay);
        apply(&mut self.weights.b_q2, &acc.b_q2, 0.0);
        apply(&mut self.weights.w_t, &acc.w_t, decay);
        apply(&mut self.weights.b_t, &acc.b_t, 0.0);
        self.weights.beta_raw =
            (self.weights.beta_raw - lr * (acc.beta_raw * inv_n).clamp(-2.0, 2.0)).clamp(-1.0, 4.0);
        self.weights.model_version = self.weights.model_version.saturating_add(1);
        total_loss * inv_n
    }
}

#[derive(Clone, Debug)]
pub struct BiEncoderGrads {
    pub w_q1: Vec<f64>,
    pub b_q1: Vec<f64>,
    pub w_q2: Vec<f64>,
    pub b_q2: Vec<f64>,
    pub w_t: Vec<f64>,
    pub b_t: Vec<f64>,
    pub beta_raw: f64,
}

impl BiEncoderGrads {
    fn zeros() -> Self {
        Self {
            w_q1: vec![0.0; BI_ENCODER_Q_H * BI_ENCODER_Q_IN],
            b_q1: vec![0.0; BI_ENCODER_Q_H],
            w_q2: vec![0.0; BI_ENCODER_LATENT * BI_ENCODER_Q_H],
            b_q2: vec![0.0; BI_ENCODER_LATENT],
            w_t: vec![0.0; BI_ENCODER_LATENT * BI_ENCODER_LATENT],
            b_t: vec![0.0; BI_ENCODER_LATENT],
            beta_raw: 0.0,
        }
    }

    fn add_assign(&mut self, other: &Self) {
        for (a, b) in self.w_q1.iter_mut().zip(&other.w_q1) {
            *a += *b;
        }
        for (a, b) in self.b_q1.iter_mut().zip(&other.b_q1) {
            *a += *b;
        }
        for (a, b) in self.w_q2.iter_mut().zip(&other.w_q2) {
            *a += *b;
        }
        for (a, b) in self.b_q2.iter_mut().zip(&other.b_q2) {
            *a += *b;
        }
        for (a, b) in self.w_t.iter_mut().zip(&other.w_t) {
            *a += *b;
        }
        for (a, b) in self.b_t.iter_mut().zip(&other.b_t) {
            *a += *b;
        }
        self.beta_raw += other.beta_raw;
    }
}

fn l2_norm_16(v: &[f64; 16]) -> [f64; 16] {
    let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-8);
    let mut out = [0.0_f64; 16];
    for i in 0..16 {
        out[i] = v[i] / norm;
    }
    out
}

fn l2_norm_16_backward(raw: &[f64; 16], normed: &[f64; 16], dnormed: &[f64; 16]) -> [f64; 16] {
    let norm = raw.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-8);
    let dot: f64 = normed
        .iter()
        .zip(dnormed.iter())
        .map(|(y, dy)| y * dy)
        .sum();
    let mut out = [0.0_f64; 16];
    for i in 0..16 {
        out[i] = (dnormed[i] - normed[i] * dot) / norm;
    }
    out
}

fn bi_char_bigram_overlap(a: &str, b: &str) -> f64 {
    let norm = |s: &str| -> Vec<char> {
        s.chars()
            .filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let ca = norm(a);
    let cb = norm(b);
    if ca.len() < 2 || cb.len() < 2 {
        return 0.0;
    }
    let set_a: std::collections::HashSet<(char, char)> =
        ca.windows(2).map(|w| (w[0], w[1])).collect();
    let set_b: std::collections::HashSet<(char, char)> =
        cb.windows(2).map(|w| (w[0], w[1])).collect();
    let inter = set_a.intersection(&set_b).count() as f64;
    let denom = set_a.len().min(set_b.len()).max(1) as f64;
    (inter / denom).clamp(0.0, 1.0)
}

fn layer_norm(x: &[f64], gamma: &[f64], beta: &[f64]) -> Vec<f64> {
    let n = x.len() as f64;
    let mean = x.iter().sum::<f64>() / n;
    let var = x.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
    let inv_std = 1.0 / (var + 1e-5).sqrt();
    x.iter()
        .enumerate()
        .map(|(i, &v)| gamma[i] * ((v - mean) * inv_std) + beta[i])
        .collect()
}

fn softmax(logits: &[f64]) -> Vec<f64> {
    let max_l = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut exps: Vec<f64> = logits.iter().map(|&l| (l - max_l).exp()).collect();
    let sum: f64 = exps.iter().sum::<f64>().max(1e-12);
    for e in &mut exps {
        *e /= sum;
    }
    exps
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

fn silu_deriv(x: f64) -> f64 {
    let s = sigmoid(x);
    s * (1.0 + x * (1.0 - s))
}

struct Lcg(u64);
impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        self.0
    }
    fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_attention_focuses_on_direct_salient_actor() {
        let enc = SetAttentionEncoder::new(42);
        assert_eq!(enc.weights.param_count(), SET_ATTN_PARAM_COUNT);

        let signals = vec![
            ActorSignal {
                actor_id: "a1".into(),
                actor_label: "路人甲".into(),
                modality: ModalityKind::AudioSpeech,
                directed_at_self: 0.05,
                directed_at_other: Some("a2".into()),
                intensity: 0.4,
                salience: 0.2,
                is_self: false,
                closed_loop: false,
                summary: None,
                at_ms: 1_000,
            },
            ActorSignal {
                actor_id: "owner".into(),
                actor_label: "直呼芸汐的主人".into(),
                modality: ModalityKind::VisionScene,
                directed_at_self: 0.92,
                directed_at_other: None,
                intensity: 0.75,
                salience: 0.90,
                is_self: false,
                closed_loop: false,
                summary: None,
                at_ms: 1_100,
            },
        ];
        let out = enc.encode_signals(&signals);
        assert_eq!(out.focus_actor.as_deref(), Some("直呼芸汐的主人"));
        assert!(out.actor_weights[0].weight > 0.65);
    }

    #[test]
    fn router_gradients_match_finite_difference_and_bootstrap_accuracy_high() {
        let router = NeuralToolRouter::new(55);
        assert_eq!(router.weights.param_count(), ROUTER_PARAM_COUNT);
        let sample = bootstrap_router_dataset().remove(5);
        let (_, g) = router.loss_and_grads(&sample);
        let h = 1e-5;

        let check = |plus: NeuralToolRouter, minus: NeuralToolRouter, analytic: f64| {
            let lp = plus.loss_and_grads(&sample).0;
            let lm = minus.loss_and_grads(&sample).0;
            let num = (lp - lm) / (2.0 * h);
            assert!(
                (analytic - num).abs() < 1e-5,
                "grad mismatch: analytic={analytic}, numeric={num}"
            );
        };

        let (mut p, mut m) = (router.clone(), router.clone());
        p.weights.w3[11] += h;
        m.weights.w3[11] -= h;
        check(p, m, g.w3[11]);

        let (mut p, mut m) = (router.clone(), router.clone());
        p.weights.w2[19] += h;
        m.weights.w2[19] -= h;
        check(p, m, g.w2[19]);

        let (mut p, mut m) = (router.clone(), router.clone());
        p.weights.w1[29] += h;
        m.weights.w1[29] -= h;
        check(p, m, g.w1[29]);

        let mut trained = NeuralToolRouter::bootstrapped(2026);
        let ds = bootstrap_router_dataset();
        assert!(trained.eval_accuracy(&ds) >= 0.90);
        let pred_host = trained.predict(&[0.0; 16], "帮我看看服务器磁盘和CPU负载");
        assert_eq!(pred_host.predicted, ToolRouteClass::InspectHost);
        assert!(pred_host.allow_speculative_prefetch);
    }
}
