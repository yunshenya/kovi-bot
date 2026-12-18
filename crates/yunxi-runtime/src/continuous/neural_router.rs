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
use std::collections::VecDeque;
use yunxi_contracts::embodiment::{ActorSignal, ModalityKind};

use super::hopfield_memory::combine_context_and_text;

// ============================================================================
// Part A: Set-Attention 多模态感知融合编码器 (2,144 params)
// ============================================================================

pub const SIGNAL_FEAT_DIM: usize = 12;
pub const SET_D_MODEL: usize = 16;
pub const SET_NUM_HEADS: usize = 4;
pub const SET_D_HEAD: usize = SET_D_MODEL / SET_NUM_HEADS; // 4
pub const SET_D_FF: usize = 32;
pub const SET_ATTN_PARAM_COUNT: usize = (SET_D_MODEL * SIGNAL_FEAT_DIM + SET_D_MODEL) // 208
    + SET_D_MODEL // seed_q: 16
    + 3 * (SET_D_MODEL * SET_D_MODEL + SET_D_MODEL) // w_k/b_k, w_v/b_v, w_o/b_o: 816
    + (SET_D_FF * SET_D_MODEL + SET_D_FF + SET_D_MODEL * SET_D_FF + SET_D_MODEL) // ffn: 1072
    + (2 * SET_D_MODEL); // layernorm: 32 -> total 2,144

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
                // 加入显式显著度/指向偏置以稳定冷启动注意力排序
                let prior = 1.8 * (sig.directed_at_self as f64)
                    + 1.2 * (sig.salience as f64)
                    + 0.4 * (sig.intensity as f64)
                    - if sig.directed_at_other.is_some() { 0.8 } else { 0.0 }
                    - if sig.is_self { 1.2 } else { 0.0 };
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
    v[7] = if sig.directed_at_other.is_some() { 1.0 } else { 0.0 };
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
        let allow_speculative_prefetch =
            predicted.is_safe_readonly_prefetch() && best_p >= 0.72;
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
        let target = actual_tool_name
            .map(ToolRouteClass::from_tool_name)
            .unwrap_or(ToolRouteClass::NoTool);
        let sample = RouterDistillSample {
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
        ("查一下 kovi-bot.service 最近日志报错没", ToolRouteClass::InspectService),
        ("看看 nginx 服务状态和最近几行日志", ToolRouteClass::InspectService),
        ("帮我排查一下 systemd 服务日志异常", ToolRouteClass::InspectService),
        ("看下 kovi-bot 服务日志运行正常吗", ToolRouteClass::InspectService),
        ("帮我联网搜一下 Rust 最新版本特性", ToolRouteClass::SearchWeb),
        ("上网查一下今天的新闻和开源动态", ToolRouteClass::SearchWeb),
        ("搜索一下 Tokio 异步框架文档", ToolRouteClass::SearchWeb),
        ("联网查一下最新科技资讯", ToolRouteClass::SearchWeb),
        ("10分钟后提醒我喝水", ToolRouteClass::CreateReminder),
        ("建一个定时提醒明天早上九点开会", ToolRouteClass::CreateReminder),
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
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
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
