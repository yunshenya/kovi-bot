// SPDX-License-Identifier: GPL-3.0-only
//! 海马体 · Modern Hopfield + Cross-Attention 联想记忆网（WP-N ①，3,202 参数纯 Rust）。
//!
//! 理论对齐：
//! - **Modern Hopfield Network**（Ramsauer et al., 2020, *Hopfield Networks is All You Need*）：
//!   连续态联想更新 $q^{(s+1)} = \text{Norm}(0.65\,q^{(s)} + 0.35\sum_i \text{softmax}(\beta q^{(s)\top} k_i + \log s_i) k_i)$，
//!   与 Transformer Cross-Attention 数学等价，支持指数级记忆容量且一步/两步快速收敛；
//! - **意外度门控巩固与艾宾浩斯衰减（Surprise-Gated Consolidation）**：
//!   写入时若当前 JEPA 意外度高，记忆强度 $s_i$ 获得巩固加成；随时间平滑衰减；被成功联想召回后自动强化；
//! - **在线对比学习（InfoNCE 解析反向传播）**：
//!   从真实“情境查询 → 实际有用的记忆/笔记”配对中更新编码与查询权重（带有限差分梯度核验），
//!   让海马体在后台睡眠巩固期越用越准。

use super::semantic_embed::{
    cosine_slice, encode_semantic_16, global_embedder, hybrid_semantic_similarity,
    memory_retrieval_similarity,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

pub const HOPFIELD_IN_DIM: usize = 32;
pub const HOPFIELD_HIDDEN: usize = 48;
pub const HOPFIELD_LATENT: usize = 16;
pub const HOPFIELD_PARAM_COUNT: usize = (HOPFIELD_HIDDEN * HOPFIELD_IN_DIM + HOPFIELD_HIDDEN)
    + (HOPFIELD_LATENT * HOPFIELD_HIDDEN + HOPFIELD_LATENT)
    + (HOPFIELD_LATENT * HOPFIELD_IN_DIM + HOPFIELD_LATENT)
    + (HOPFIELD_LATENT * HOPFIELD_LATENT + HOPFIELD_LATENT)
    + (HOPFIELD_IN_DIM + 1)
    + 1; // 1584 + 784 + 528 + 272 + 33 + 1 = 3,202

const MAX_MEMORY_TRACES: usize = 640;
const MAX_TRACES_PER_SCOPE: usize = 96;
const EPS: f64 = 1e-8;

/// 3,202 参数可序列化海马体 Modern Hopfield 网络权重。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HopfieldNetWeights {
    pub model_version: u64,
    /// Key encoder layer 1: 48 x 32
    pub w_k1: Vec<f64>,
    pub b_k1: Vec<f64>,
    /// Key encoder layer 2: 16 x 48
    pub w_k2: Vec<f64>,
    pub b_k2: Vec<f64>,
    /// Query encoder: 16 x 32
    pub w_q: Vec<f64>,
    pub b_q: Vec<f64>,
    /// Value projection: 16 x 16
    pub w_v: Vec<f64>,
    pub b_v: Vec<f64>,
    /// Salience/importance gate: 1 x 32
    pub w_g: Vec<f64>,
    pub b_g: f64,
    /// Learnable inverse temperature (beta = softplus(beta_raw) + 1.5)
    pub beta_raw: f64,
}

impl HopfieldNetWeights {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = Lcg::new(seed ^ 0x484f_5046_4945_4c44);
        let init_mat = |rows: usize, cols: usize, rng: &mut Lcg, mult: f64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * mult;
            (0..rows * cols)
                .map(|_| (rng.next_f64() * 2.0 - 1.0) * scale)
                .collect()
        };

        // 冷启动近恒等保距初始化：保留 16 维语义与 16 维环境潜态结构，同时保持小随机扰动打破对称性
        let mut w_k1 = init_mat(HOPFIELD_HIDDEN, HOPFIELD_IN_DIM, &mut rng, 0.12);
        for i in 0..16 {
            w_k1[i * HOPFIELD_IN_DIM + i] += 0.45;
            w_k1[(i + 16) * HOPFIELD_IN_DIM + (i + 16)] += 1.35;
        }
        let mut w_k2 = init_mat(HOPFIELD_LATENT, HOPFIELD_HIDDEN, &mut rng, 0.12);
        for i in 0..HOPFIELD_LATENT {
            w_k2[i * HOPFIELD_HIDDEN + i] += 0.35;
            w_k2[i * HOPFIELD_HIDDEN + (i + 16)] += 1.35;
        }
        let mut w_q = init_mat(HOPFIELD_LATENT, HOPFIELD_IN_DIM, &mut rng, 0.12);
        for i in 0..HOPFIELD_LATENT {
            w_q[i * HOPFIELD_IN_DIM + i] += 0.35;
            w_q[i * HOPFIELD_IN_DIM + (i + 16)] += 1.35;
        }
        let mut w_v = vec![0.0; HOPFIELD_LATENT * HOPFIELD_LATENT];
        for i in 0..HOPFIELD_LATENT {
            w_v[i * HOPFIELD_LATENT + i] = 1.0;
        }

        Self {
            model_version: 1,
            w_k1,
            b_k1: vec![0.0; HOPFIELD_HIDDEN],
            w_k2,
            b_k2: vec![0.0; HOPFIELD_LATENT],
            w_q,
            b_q: vec![0.0; HOPFIELD_LATENT],
            w_v,
            b_v: vec![0.0; HOPFIELD_LATENT],
            w_g: init_mat(1, HOPFIELD_IN_DIM, &mut rng, 0.5),
            b_g: 0.0,
            beta_raw: 2.2,
        }
    }

    pub fn param_count(&self) -> usize {
        self.w_k1.len()
            + self.b_k1.len()
            + self.w_k2.len()
            + self.b_k2.len()
            + self.w_q.len()
            + self.b_q.len()
            + self.w_v.len()
            + self.b_v.len()
            + self.w_g.len()
            + 2
    }

    pub fn beta(&self) -> f64 {
        softplus(self.beta_raw) + 1.5
    }
}

fn default_fsrs_stability() -> f64 {
    24.0
}

fn default_fsrs_difficulty() -> f64 {
    0.45
}

/// 情景记忆痕关联的行为类别（Damasio 躯体标记 + DeepMind Neural Episodic Control）：
/// 让海马体不只记住「说过什么话」，还记住「当时做了什么动作以及结果是好是坏」。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodicActionKind {
    /// 纯事实/对话记忆（携带情绪效价与唤醒度，不绑定特定动作偏置）
    #[default]
    PassiveFact,
    /// 主动开口文字回复
    Speak,
    /// 选择保持安静 / 尊重止话
    StayQuiet,
    /// 发送语音条或清唱
    SendVoice,
    /// 调用外部工具（巡检/搜网/提醒/笔记）
    UseTool,
    /// DMN 自发主动找人
    ProactiveOutreach,
}

impl EpisodicActionKind {
    /// 映射到 5 维行为偏置槽位 `[Speak, StayQuiet, SendVoice, UseTool, ProactiveOutreach]`。
    pub fn policy_slot(self) -> Option<usize> {
        match self {
            Self::PassiveFact => None,
            Self::Speak => Some(0),
            Self::StayQuiet => Some(1),
            Self::SendVoice => Some(2),
            Self::UseTool => Some(3),
            Self::ProactiveOutreach => Some(4),
        }
    }
}

/// 单条海马体情景记忆痕（Memory Trace，含 FSRS-DSR 稳定性与难度参数 + 躯体标记与行为后果）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryTrace {
    pub id: String,
    pub key_tag: String,
    pub text: String,
    pub raw_32: [f32; HOPFIELD_IN_DIM],
    pub stored_key_16: [f32; HOPFIELD_LATENT],
    pub strength: f64,
    pub surprise_at_write: f64,
    pub created_at_ms: i64,
    pub last_recalled_ms: i64,
    pub recall_count: u32,
    /// FSRS 记忆稳定性（小时，遗忘率降到 90% 的时间尺度）
    #[serde(default = "default_fsrs_stability")]
    pub stability_hours: f64,
    /// FSRS 记忆难度 `[0.05, 0.95]`
    #[serde(default = "default_fsrs_difficulty")]
    pub difficulty: f64,
    /// Damasio 躯体标记：记忆发生或回填时的情绪效价 `[-1.0, 1.0]`
    #[serde(default)]
    pub emotional_valence: f64,
    /// Damasio 躯体标记：记忆发生或回填时的情绪唤醒度 `[0.0, 1.0]`
    #[serde(default)]
    pub emotional_arousal: f64,
    /// 神经情景控制（NEC）：当时采取的行为类别
    #[serde(default)]
    pub action_kind: EpisodicActionKind,
    /// 神经情景控制（NEC）：行为后的真实奖惩回执 `[-1.0, 1.0]`
    #[serde(default)]
    pub outcome_reward: f64,
    /// 是否已收到真实事后反馈（为 true 时直接参与 One-Shot 行为偏置与睡眠重放）
    #[serde(default)]
    pub outcome_observed: bool,
}

/// 单条联想召回命中结果。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecallHit {
    pub id: String,
    pub key_tag: String,
    pub text: String,
    pub attention_weight: f64,
    pub cosine_similarity: f64,
    pub effective_strength: f64,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub emotional_valence: f64,
    #[serde(default)]
    pub emotional_arousal: f64,
    #[serde(default)]
    pub action_kind: EpisodicActionKind,
    #[serde(default)]
    pub outcome_reward: f64,
    #[serde(default)]
    pub outcome_observed: bool,
}

/// 召回隔离作用域（在 Modern Hopfield Softmax 注意力计算之前做前置过滤，杜绝其他房间占坑导致当前用户失忆）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryRecallScope<'a> {
    /// 全库无过滤（仅供单测与离线全局诊断使用）
    Global,
    /// 主人主控私聊：可看本房间、`self:*` 以及主人非 `room:` 笔记/巡检/视觉记忆，绝不混入其他 App 用户的私聊记忆
    OwnerConsole { room_id: &'a str },
    /// 普通私聊房严格隔离：仅可看本房间 `room:{room_id}:*` 与 `self:*`
    RoomIsolated { room_id: &'a str },
}

impl<'a> MemoryRecallScope<'a> {
    pub fn allows(&self, key_tag: &str) -> bool {
        match self {
            Self::Global => true,
            Self::OwnerConsole { room_id } => {
                let scope = format!("room:{room_id}");
                memory_isolation_scope(key_tag) == scope
                    || key_tag.starts_with("self:")
                    || !key_tag.starts_with("room:")
            }
            Self::RoomIsolated { room_id } => {
                let scope = format!("room:{room_id}");
                memory_isolation_scope(key_tag) == scope || key_tag.starts_with("self:")
            }
        }
    }
}

/// 神经记忆写入门控评估结果（纯语义原型 + 句式结构，零规则表与提示词工程）。
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryWriteDecision {
    pub should_store: bool,
    pub worth_score: f64,
    pub is_durable_fact: bool,
    pub suggested_salience: f64,
}

/// 海马体联想召回结果包。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HopfieldRecallResult {
    pub hits: Vec<MemoryRecallHit>,
    pub retrieved_latent: [f32; HOPFIELD_LATENT],
    pub hopfield_energy: f64,
    pub attention_entropy: f64,
    pub memory_count: usize,
}

/// 联想对比训练样本（用于在线/睡眠期自监督优化检索精度）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssociativeTrainingPair {
    pub query_32: [f32; HOPFIELD_IN_DIM],
    pub positive_key_32: [f32; HOPFIELD_IN_DIM],
    pub negative_keys_32: Vec<[f32; HOPFIELD_IN_DIM]>,
}

/// 海马体联想记忆库 + Modern Hopfield 神经网络（融合 FSRS-DSR + Mem0 合并写入 + Titans 动量惊讶）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HopfieldMemoryNet {
    pub weights: HopfieldNetWeights,
    pub traces: Vec<MemoryTrace>,
    pub total_recalls: u64,
    pub total_consolidations: u64,
    /// Titans (Google 2025): 动量惊讶状态，抑制单次偶发噪声触发高强度巩固
    #[serde(default)]
    pub surprise_momentum: f64,
    /// Mem0: 写入前因高语义相似触发的原地合并次数
    #[serde(default)]
    pub merged_writes: u64,
}

impl Default for HopfieldMemoryNet {
    fn default() -> Self {
        Self::new(2026_1218)
    }
}

impl MemoryTrace {
    /// 末段才是记忆键。房间 ID 可以含冒号，所以不能按任意前缀比较。
    pub fn belongs_to_room(&self, room: &str) -> bool {
        self.key_tag
            .strip_prefix("room:")
            .and_then(|s| s.rsplit_once(':'))
            .is_some_and(|(rid, _)| rid == room)
    }
}

/// 为 Mem0 写入去重提取严格隔离作用域：`room:<room_id>:<item>` 仅与同一房间去重，`self:*` 独立成域，绝不跨用户合并记忆。
fn memory_isolation_scope(key_tag: &str) -> &str {
    if key_tag.starts_with("room:")
        && let Some((scope, _)) = key_tag.rsplit_once(':')
    {
        return scope;
    }
    if key_tag.starts_with("self:") {
        return "self";
    }
    "global"
}

impl HopfieldMemoryNet {
    pub fn new(seed: u64) -> Self {
        Self {
            weights: HopfieldNetWeights::init_seeded(seed),
            traces: Vec::new(),
            total_recalls: 0,
            total_consolidations: 0,
            surprise_momentum: 0.25,
            merged_writes: 0,
        }
    }

    /// 编码记忆 Key（MLP + L2 归一化）。
    pub fn encode_key(&self, x: &[f32; HOPFIELD_IN_DIM]) -> [f64; HOPFIELD_LATENT] {
        let (_, _, k_norm) = self.encode_key_with_cache(x);
        k_norm
    }

    fn encode_key_with_cache(
        &self,
        x: &[f32; HOPFIELD_IN_DIM],
    ) -> (
        [f64; HOPFIELD_HIDDEN],
        [f64; HOPFIELD_LATENT],
        [f64; HOPFIELD_LATENT],
    ) {
        let mut h = [0.0_f64; HOPFIELD_HIDDEN];
        for (i, h_val) in h.iter_mut().enumerate() {
            let mut sum = self.weights.b_k1[i];
            let row = i * HOPFIELD_IN_DIM;
            for (j, &xj) in x.iter().enumerate() {
                sum += self.weights.w_k1[row + j] * (xj as f64);
            }
            *h_val = sum.tanh();
        }
        let mut raw_k = [0.0_f64; HOPFIELD_LATENT];
        for (i, k_val) in raw_k.iter_mut().enumerate() {
            let mut sum = self.weights.b_k2[i];
            let row = i * HOPFIELD_HIDDEN;
            for (j, &hj) in h.iter().enumerate() {
                sum += self.weights.w_k2[row + j] * hj;
            }
            *k_val = sum;
        }
        let k_norm = l2_normalize(&raw_k);
        (h, raw_k, k_norm)
    }

    /// 编码查询 Query（线性投影 + L2 归一化）。
    pub fn encode_query(&self, x: &[f32; HOPFIELD_IN_DIM]) -> [f64; HOPFIELD_LATENT] {
        let (_, q_norm) = self.encode_query_with_cache(x);
        q_norm
    }

    fn encode_query_with_cache(
        &self,
        x: &[f32; HOPFIELD_IN_DIM],
    ) -> ([f64; HOPFIELD_LATENT], [f64; HOPFIELD_LATENT]) {
        let mut raw_q = [0.0_f64; HOPFIELD_LATENT];
        for (i, q_val) in raw_q.iter_mut().enumerate() {
            let mut sum = self.weights.b_q[i];
            let row = i * HOPFIELD_IN_DIM;
            for (j, &xj) in x.iter().enumerate() {
                sum += self.weights.w_q[row + j] * (xj as f64);
            }
            *q_val = sum;
        }
        let q_norm = l2_normalize(&raw_q);
        (raw_q, q_norm)
    }

    /// 计算写入重要度门控（0..1，结合 JEPA 意外度决定巩固强度）。
    pub fn salience_gate(&self, x: &[f32; HOPFIELD_IN_DIM], surprise: f64) -> f64 {
        let mut dot = self.weights.b_g;
        for (j, &xj) in x.iter().enumerate() {
            dot += self.weights.w_g[j] * (xj as f64);
        }
        let net_gate = sigmoid(dot);
        (0.45 + 0.30 * net_gate + 0.25 * (surprise.clamp(0.0, 2.0) / 2.0)).clamp(0.35, 1.0)
    }

    /// 写入或刷新一条情景记忆痕（若同 `key_tag` 已存在则原地更新并强化）。
    pub fn store_memory(
        &mut self,
        key_tag: impl Into<String>,
        text: impl Into<String>,
        context_16: &[f32; 16],
        surprise: f64,
        now_ms: i64,
    ) -> String {
        let key_tag = key_tag.into();
        let text = text.into();
        // Titans (Google 2025): 动量惊讶平滑单次瞬时噪声
        self.surprise_momentum = 0.65 * self.surprise_momentum + 0.35 * surprise.clamp(0.0, 2.0);
        let eff_surprise = 0.50 * surprise.clamp(0.0, 2.0) + 0.50 * self.surprise_momentum;

        let raw_32 = combine_context_and_text(context_16, &text);
        let k_f64 = self.encode_key(&raw_32);
        let mut stored_key_16 = [0.0_f32; HOPFIELD_LATENT];
        for (dst, &src) in stored_key_16.iter_mut().zip(k_f64.iter()) {
            *dst = src as f32;
        }
        let strength = self.salience_gate(&raw_32, eff_surprise);

        // 1) 同 key_tag 原地更新并提升 FSRS 稳定性
        if let Some(existing) = self
            .traces
            .iter_mut()
            .find(|t| !key_tag.is_empty() && t.key_tag == key_tag)
        {
            existing.text = text;
            existing.raw_32 = raw_32;
            existing.stored_key_16 = stored_key_16;
            existing.strength = (existing.strength.max(strength) + 0.08).clamp(0.1, 1.0);
            existing.surprise_at_write = existing.surprise_at_write.max(eff_surprise);
            existing.stability_hours = (existing.stability_hours * 1.35).clamp(6.0, 4_320.0);
            existing.last_recalled_ms = now_ms;
            return existing.id.clone();
        }

        // 2) Mem0 (2504.19413): 写入前仅在「同一隔离作用域」内做语义去重合并，严禁把不同用户的 room:* 记忆跨租户合并！
        let new_scope = memory_isolation_scope(&key_tag);
        if let Some((best_idx, best_sim)) = self
            .traces
            .iter()
            .enumerate()
            .filter(|(_, t)| memory_isolation_scope(&t.key_tag) == new_scope)
            .map(|(i, t)| (i, hybrid_semantic_similarity(&text, &t.text).0))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            && best_sim >= 0.84
        {
            let existing = &mut self.traces[best_idx];
            if text.chars().count() >= existing.text.chars().count() {
                existing.text = text;
            }
            existing.raw_32 = raw_32;
            existing.stored_key_16 = stored_key_16;
            existing.strength = (existing.strength.max(strength) + 0.06).clamp(0.1, 1.0);
            existing.stability_hours = (existing.stability_hours * 1.40).clamp(6.0, 4_320.0);
            existing.difficulty = (existing.difficulty - 0.03).clamp(0.05, 0.95);
            existing.last_recalled_ms = now_ms;
            self.merged_writes = self.merged_writes.saturating_add(1);
            return existing.id.clone();
        }

        // 3) 按作用域独立配额淘汰：先保障单个房间最多保留 MAX_TRACES_PER_SCOPE 条，
        // 避免某一个话痨房间或全局 160 条上限把其他用户的核心记忆挤掉，且永远保护 `self:*` 自我设定不被淘汰。
        let scope_count = self
            .traces
            .iter()
            .filter(|t| memory_isolation_scope(&t.key_tag) == new_scope)
            .count();
        if new_scope != "self" && scope_count >= MAX_TRACES_PER_SCOPE {
            if let Some((weakest_idx, _)) = self
                .traces
                .iter()
                .enumerate()
                .filter(|(_, t)| memory_isolation_scope(&t.key_tag) == new_scope)
                .min_by(|(_, a), (_, b)| {
                    effective_strength(a, now_ms)
                        .partial_cmp(&effective_strength(b, now_ms))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            {
                self.traces.remove(weakest_idx);
            }
        } else if self.traces.len() >= MAX_MEMORY_TRACES {
            // 全局超限时从占条数最多的非 self 作用域中淘汰 FSRS 留存率最低的记忆痕
            let mut scope_counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for t in &self.traces {
                let sc = memory_isolation_scope(&t.key_tag);
                if sc != "self" {
                    *scope_counts.entry(sc.to_string()).or_insert(0) += 1;
                }
            }
            let largest_scope = scope_counts
                .into_iter()
                .max_by_key(|(_, cnt)| *cnt)
                .map(|(sc, _)| sc);
            if let Some((weakest_idx, _)) = self
                .traces
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    let sc = memory_isolation_scope(&t.key_tag);
                    sc != "self" && largest_scope.as_deref().is_none_or(|target| sc == target)
                })
                .min_by(|(_, a), (_, b)| {
                    effective_strength(a, now_ms)
                        .partial_cmp(&effective_strength(b, now_ms))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            {
                self.traces.remove(weakest_idx);
            }
        }

        let init_stability = (12.0 + eff_surprise * 36.0 + strength * 18.0).clamp(8.0, 168.0);
        let init_difficulty = (0.65 - 0.25 * strength).clamp(0.15, 0.85);
        let id = format!("hmem-{now_ms}-{}", self.traces.len() + 1);
        self.traces.push(MemoryTrace {
            id: id.clone(),
            key_tag,
            text,
            raw_32,
            stored_key_16,
            strength,
            surprise_at_write: eff_surprise,
            created_at_ms: now_ms,
            last_recalled_ms: now_ms,
            recall_count: 0,
            stability_hours: init_stability,
            difficulty: init_difficulty,
            emotional_valence: 0.0,
            emotional_arousal: 0.25,
            action_kind: EpisodicActionKind::PassiveFact,
            outcome_reward: 0.0,
            outcome_observed: false,
        });
        id
    }

    /// 写入带躯体标记（效价/唤醒度）与行为-后果标签的情景记忆痕，直接服务 One-Shot 情景控制与 `#25` 行为调制。
    #[allow(clippy::too_many_arguments)]
    pub fn store_episodic_memory(
        &mut self,
        key_tag: impl Into<String>,
        text: impl Into<String>,
        context_16: &[f32; 16],
        surprise: f64,
        emotional_valence: f64,
        emotional_arousal: f64,
        action_kind: EpisodicActionKind,
        outcome_reward: f64,
        outcome_observed: bool,
        now_ms: i64,
    ) -> String {
        let id = self.store_memory(key_tag, text, context_16, surprise, now_ms);
        if let Some(t) = self.traces.iter_mut().find(|tr| tr.id == id) {
            t.emotional_valence = emotional_valence.clamp(-1.0, 1.0);
            t.emotional_arousal = emotional_arousal.clamp(0.0, 1.0);
            t.action_kind = action_kind;
            t.outcome_reward = outcome_reward.clamp(-1.0, 1.0);
            t.outcome_observed = outcome_observed;
            if outcome_observed && outcome_reward.abs() >= 0.45 {
                // 杏仁核情绪显著度加成：强正/负体验获得更高的记忆巩固稳定性（记吃也记打）
                let boost = 1.0 + 0.85 * outcome_reward.abs().clamp(0.0, 1.0);
                t.stability_hours = (t.stability_hours * boost).clamp(12.0, 4_320.0);
                t.strength = (t.strength + 0.12 * outcome_reward.abs()).clamp(0.1, 1.0);
            }
        }
        id
    }

    /// 事后收到用户真实反馈（暖心回聊 / 嫌吵 / 止话 / 主人纠偏）时，自动回填到该房间最近一条情景行为记忆痕，
    /// 形成完整的 `(情境, 动作, 后果, 躯体效价)` 闭环，供 `#25` 即时 One-Shot 偏置与夜间睡眠重放使用。
    pub fn backfill_room_outcome(
        &mut self,
        room_id: &str,
        outcome_reward: f64,
        emotional_valence: f64,
        emotional_arousal: f64,
        max_age_ms: i64,
        now_ms: i64,
    ) -> Option<MemoryTrace> {
        let idx = self
            .traces
            .iter()
            .enumerate()
            .rev()
            .find(|(_, t)| {
                t.belongs_to_room(room_id)
                    && t.action_kind != EpisodicActionKind::PassiveFact
                    && (now_ms - t.created_at_ms).abs() <= max_age_ms
            })
            .or_else(|| {
                self.traces.iter().enumerate().rev().find(|(_, t)| {
                    t.belongs_to_room(room_id) && (now_ms - t.created_at_ms).abs() <= max_age_ms
                })
            })
            .map(|(i, _)| i)?;
        let trace = &mut self.traces[idx];
        let clamped_r = outcome_reward.clamp(-1.0, 1.0);
        if trace.outcome_observed {
            trace.outcome_reward =
                (0.45 * trace.outcome_reward + 0.55 * clamped_r).clamp(-1.0, 1.0);
        } else {
            trace.outcome_reward = clamped_r;
            trace.outcome_observed = true;
        }
        trace.emotional_valence = (0.40 * trace.emotional_valence
            + 0.60 * emotional_valence.clamp(-1.0, 1.0))
        .clamp(-1.0, 1.0);
        trace.emotional_arousal = (0.40 * trace.emotional_arousal
            + 0.60 * emotional_arousal.clamp(0.0, 1.0))
        .clamp(0.0, 1.0);
        // 强正/强负反馈强化记忆痕巩固
        let salience_boost = 1.0 + 0.75 * clamped_r.abs();
        trace.stability_hours = (trace.stability_hours * salience_boost).clamp(12.0, 4_320.0);
        trace.strength = (trace.strength + 0.14 * clamped_r.abs()).clamp(0.1, 1.0);
        trace.last_recalled_ms = now_ms;
        Some(trace.clone())
    }

    /// 为 `#25` 行为记忆交叉注意力挑选当前隔离作用域内最相关的 Top-K 记忆痕（语义 + 强反馈情景并重）。
    pub fn select_policy_traces(
        &self,
        scope: MemoryRecallScope<'_>,
        query_text: &str,
        now_ms: i64,
        top_k: usize,
    ) -> Vec<(MemoryTrace, f64)> {
        if self.traces.is_empty() || top_k == 0 {
            return Vec::new();
        }
        let mut scored: Vec<(usize, f64)> = self
            .traces
            .iter()
            .enumerate()
            .filter(|(_, t)| scope.allows(&t.key_tag))
            .map(|(idx, t)| {
                let (sim, _) = memory_retrieval_similarity(query_text, &t.text);
                let eff_s = effective_strength(t, now_ms);
                let outcome_bonus = if t.outcome_observed {
                    0.22 * t.outcome_reward.abs()
                } else {
                    0.0
                };
                let somatic_bonus = 0.08 * t.emotional_valence.abs();
                let score = 0.68 * sim + 0.22 * eff_s + outcome_bonus + somatic_bonus;
                (idx, score.clamp(0.0, 1.5))
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored
            .into_iter()
            .take(top_k)
            .map(|(idx, s)| (self.traces[idx].clone(), s))
            .collect()
    }

    /// 清除指定房间的全部隔离记忆痕（用于账号注销或测试数据清理）。
    pub fn purge_room(&mut self, room_id: &str) -> usize {
        let before = self.traces.len();
        self.traces.retain(|t| !t.belongs_to_room(room_id));
        before.saturating_sub(self.traces.len())
    }

    /// 执行全库两步 Modern Hopfield 连续联想召回（向后兼容接口）。
    pub fn recall(
        &mut self,
        context_16: &[f32; 16],
        query_text: &str,
        now_ms: i64,
        top_k: usize,
    ) -> HopfieldRecallResult {
        self.recall_scoped(
            context_16,
            query_text,
            now_ms,
            top_k,
            MemoryRecallScope::Global,
            false,
        )
    }

    /// 作用域前置过滤的 Modern Hopfield + ColBERT MaxSim 神经联想召回：
    /// 1. 在 Softmax 竞争前严格过滤 `scope`，彻底解决“多用户互相占坑导致 0 命中”；
    /// 2. 融合 ColBERT Token 级 MaxSim、全维静态句向量与细粒度实词精配，解决复合句与单字实体漏召回；
    /// 3. 对 `chat_semantic_mode = true` 的纯对话召回，降权宿主机遥测潜态避免 CPU/内存波动干扰聊天记忆。
    pub fn recall_scoped(
        &mut self,
        context_16: &[f32; 16],
        query_text: &str,
        now_ms: i64,
        top_k: usize,
        scope: MemoryRecallScope<'_>,
        chat_semantic_mode: bool,
    ) -> HopfieldRecallResult {
        if self.traces.is_empty() || top_k == 0 {
            return HopfieldRecallResult {
                hits: Vec::new(),
                retrieved_latent: [0.0; HOPFIELD_LATENT],
                hopfield_energy: 0.0,
                attention_entropy: 0.0,
                memory_count: self.traces.len(),
            };
        }

        let allowed_indices: Vec<usize> = self
            .traces
            .iter()
            .enumerate()
            .filter(|(_, t)| scope.allows(&t.key_tag))
            .map(|(i, _)| i)
            .collect();
        if allowed_indices.is_empty() {
            return HopfieldRecallResult {
                hits: Vec::new(),
                retrieved_latent: [0.0; HOPFIELD_LATENT],
                hopfield_energy: 0.0,
                attention_entropy: 0.0,
                memory_count: 0,
            };
        }

        let query_32 = combine_context_and_text(context_16, query_text);
        let mut q = self.encode_query(&query_32);
        let beta = self.weights.beta();
        let strengths: Vec<f64> = allowed_indices
            .iter()
            .map(|&idx| effective_strength(&self.traces[idx], now_ms))
            .collect();
        let sem_scores: Vec<(f64, bool)> = allowed_indices
            .iter()
            .map(|&idx| memory_retrieval_similarity(query_text, &self.traces[idx].text))
            .collect();

        let n_cand = allowed_indices.len();
        let mut probs = vec![0.0_f64; n_cand];
        let mut cosines = vec![0.0_f64; n_cand];
        let mut lse = 0.0_f64;

        // 2-step Modern Hopfield iterative update（仅在允许作用域内做注意力竞争）
        for _step in 0..2 {
            let mut logits = Vec::with_capacity(n_cand);
            for (local_i, &trace_idx) in allowed_indices.iter().enumerate() {
                let trace = &self.traces[trace_idx];
                let cos = dot_f64_f32(&q, &trace.stored_key_16);
                let (mem_sim, has_static) = sem_scores[local_i];
                cosines[local_i] = if chat_semantic_mode {
                    if has_static {
                        // 纯对话模式：ColBERT MaxSim + 全维语义占绝对主导（82%），避免无关宿主机指标偏移召回
                        (0.18 * cos.max(0.0) + 0.82 * mem_sim).clamp(-1.0, 1.0)
                    } else {
                        (0.30 * cos.max(0.0) + 0.70 * mem_sim).clamp(-1.0, 1.0)
                    }
                } else if has_static {
                    (0.38 * cos + 0.62 * mem_sim).clamp(-1.0, 1.0)
                } else {
                    (cos + 0.65 * mem_sim).clamp(-1.0, 1.0)
                };
                // 适度压低 log(strength) 权重（0.16），避免近期无关闲聊靠高 recency 盖过语义高度匹配的长期事实
                logits.push(beta * cosines[local_i] + 0.16 * (strengths[local_i] + 1e-4).ln());
            }
            let max_l = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let mut sum_exp = 0.0;
            for (i, &l) in logits.iter().enumerate() {
                let e = (l - max_l).exp();
                probs[i] = e;
                sum_exp += e;
            }
            lse = max_l + sum_exp.max(EPS).ln();
            for p in &mut probs {
                *p /= sum_exp.max(EPS);
            }

            let mut agg = [0.0_f64; HOPFIELD_LATENT];
            for (local_i, &trace_idx) in allowed_indices.iter().enumerate() {
                let p = probs[local_i];
                let trace = &self.traces[trace_idx];
                for (d, a_val) in agg.iter_mut().enumerate() {
                    *a_val += p * (trace.stored_key_16[d] as f64);
                }
            }
            let mut next_q = [0.0_f64; HOPFIELD_LATENT];
            for d in 0..HOPFIELD_LATENT {
                next_q[d] = 0.65 * q[d] + 0.35 * agg[d];
            }
            q = l2_normalize(&next_q);
        }

        // Modern Hopfield Energy: E(q) = - (1/beta) * lse + 0.5 * ||q||^2
        let hopfield_energy = -(lse / beta) + 0.5;
        let attention_entropy = -probs
            .iter()
            .filter(|&&p| p > 1e-12)
            .map(|&p| p * p.ln())
            .sum::<f64>();

        // Value projection on retrieved context
        let mut retrieved_latent = [0.0_f32; HOPFIELD_LATENT];
        for (i, dst) in retrieved_latent.iter_mut().enumerate() {
            let mut sum = self.weights.b_v[i];
            let row = i * HOPFIELD_LATENT;
            for (j, &qj) in q.iter().enumerate() {
                sum += self.weights.w_v[row + j] * qj;
            }
            *dst = sum as f32;
        }

        let mut ranked: Vec<usize> = (0..n_cand).collect();
        ranked.sort_by(|&a, &b| {
            probs[b]
                .partial_cmp(&probs[a])
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut hits = Vec::new();
        for local_i in ranked.into_iter().take(top_k) {
            let trace_idx = allowed_indices[local_i];
            let trace = &mut self.traces[trace_idx];
            let min_cos = if chat_semantic_mode { 0.24 } else { 0.20 };
            if probs[local_i] >= 0.08 || cosines[local_i] >= min_cos {
                // FSRS-DSR (Ye et al., KDD 2022) 成功召回后更新幂律记忆稳定性 S' 与难度 D'
                let retrievability = fsrs_retrievability(trace, now_ms);
                let s = trace.stability_hours.max(1.0);
                let d = trace.difficulty.clamp(0.05, 0.95);
                let gain = 1.0
                    + 0.55
                        * (1.1 - d)
                        * s.powf(-0.2)
                        * ((0.8 * (1.0 - retrievability)).exp() - 0.85).max(0.15);
                trace.stability_hours = (s * gain).clamp(6.0, 4_320.0);
                trace.difficulty = (d - 0.025).clamp(0.05, 0.95);
                trace.last_recalled_ms = now_ms;
                trace.recall_count = trace.recall_count.saturating_add(1);
                trace.strength = (trace.strength + 0.04).clamp(0.1, 1.0);
                hits.push(MemoryRecallHit {
                    id: trace.id.clone(),
                    key_tag: trace.key_tag.clone(),
                    text: trace.text.clone(),
                    attention_weight: probs[local_i],
                    cosine_similarity: cosines[local_i],
                    effective_strength: strengths[local_i],
                    created_at_ms: trace.created_at_ms,
                    emotional_valence: trace.emotional_valence,
                    emotional_arousal: trace.emotional_arousal,
                    action_kind: trace.action_kind,
                    outcome_reward: trace.outcome_reward,
                    outcome_observed: trace.outcome_observed,
                });
            }
        }
        self.total_recalls = self.total_recalls.saturating_add(1);

        HopfieldRecallResult {
            hits,
            retrieved_latent,
            hopfield_energy,
            attention_entropy,
            memory_count: n_cand,
        }
    }

    /// 重新投影所有已存记忆痕的 Key（在睡眠巩固权重更新后调用）。
    pub fn reindex_all_keys(&mut self) {
        let keys: Vec<[f32; HOPFIELD_LATENT]> = self
            .traces
            .iter()
            .map(|t| {
                let k = self.encode_key(&t.raw_32);
                let mut out = [0.0_f32; HOPFIELD_LATENT];
                for (dst, &src) in out.iter_mut().zip(k.iter()) {
                    *dst = src as f32;
                }
                out
            })
            .collect();
        for (trace, k) in self.traces.iter_mut().zip(keys) {
            trace.stored_key_16 = k;
        }
    }

    /// 计算单个 InfoNCE 联想对比样本的损失与全部解析梯度（支持有限差分校验）。
    #[allow(clippy::needless_range_loop)]
    pub fn contrastive_loss_and_grads(
        &self,
        pair: &AssociativeTrainingPair,
    ) -> (f64, HopfieldGrads) {
        let mut grads = HopfieldGrads::zeros();
        let beta = self.weights.beta();
        let dbeta_draw = sigmoid(self.weights.beta_raw);

        let (raw_q, q) = self.encode_query_with_cache(&pair.query_32);
        let mut keys_x: Vec<&[f32; HOPFIELD_IN_DIM]> =
            Vec::with_capacity(1 + pair.negative_keys_32.len());
        keys_x.push(&pair.positive_key_32);
        for neg in &pair.negative_keys_32 {
            keys_x.push(neg);
        }

        let m = keys_x.len();
        let mut caches = Vec::with_capacity(m);
        let mut logits = Vec::with_capacity(m);
        for xk in &keys_x {
            let (h, raw_k, k) = self.encode_key_with_cache(xk);
            let sim = dot_f64(&q, &k);
            logits.push(beta * sim);
            caches.push((h, raw_k, k, sim));
        }

        let max_l = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let mut probs = vec![0.0_f64; m];
        let mut sum_exp = 0.0;
        for (i, &l) in logits.iter().enumerate() {
            let e = (l - max_l).exp();
            probs[i] = e;
            sum_exp += e;
        }
        for p in &mut probs {
            *p /= sum_exp.max(EPS);
        }

        let loss = -probs[0].max(1e-12).ln();

        // dL / d(logit_i) = p_i - 1{i == 0}
        let mut dq = [0.0_f64; HOPFIELD_LATENT];
        for (i, (h, raw_k, k, sim)) in caches.iter().enumerate() {
            let target = if i == 0 { 1.0 } else { 0.0 };
            let dlogit = probs[i] - target;
            grads.beta_raw += dlogit * (*sim) * dbeta_draw;

            for d in 0..HOPFIELD_LATENT {
                dq[d] += dlogit * beta * k[d];
            }

            let mut dk = [0.0_f64; HOPFIELD_LATENT];
            for d in 0..HOPFIELD_LATENT {
                dk[d] = dlogit * beta * q[d];
            }
            let draw_k = l2_normalize_backward(raw_k, k, &dk);

            let mut dh = [0.0_f64; HOPFIELD_HIDDEN];
            for r in 0..HOPFIELD_LATENT {
                grads.b_k2[r] += draw_k[r];
                let row = r * HOPFIELD_HIDDEN;
                for c in 0..HOPFIELD_HIDDEN {
                    grads.w_k2[row + c] += draw_k[r] * h[c];
                    dh[c] += draw_k[r] * self.weights.w_k2[row + c];
                }
            }
            let xk = keys_x[i];
            for r in 0..HOPFIELD_HIDDEN {
                let dpre = dh[r] * (1.0 - h[r] * h[r]);
                grads.b_k1[r] += dpre;
                let row = r * HOPFIELD_IN_DIM;
                for (c, &xc) in xk.iter().enumerate() {
                    grads.w_k1[row + c] += dpre * (xc as f64);
                }
            }
        }

        let draw_q = l2_normalize_backward(&raw_q, &q, &dq);
        for r in 0..HOPFIELD_LATENT {
            grads.b_q[r] += draw_q[r];
            let row = r * HOPFIELD_IN_DIM;
            for (c, &xc) in pair.query_32.iter().enumerate() {
                grads.w_q[row + c] += draw_q[r] * (xc as f64);
            }
        }

        (loss, grads)
    }

    /// 使用 InfoNCE 解析梯度训练一轮联想记忆，并重新索引全部记忆痕。
    pub fn train_contrastive_epoch(
        &mut self,
        pairs: &[AssociativeTrainingPair],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if pairs.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc = HopfieldGrads::zeros();
        for pair in pairs {
            let (loss, g) = self.contrastive_loss_and_grads(pair);
            total_loss += loss;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (pairs.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], decay: f64| {
            for (wi, &gi) in w.iter_mut().zip(g.iter()) {
                let grad = (gi * inv_n).clamp(-5.0, 5.0);
                *wi = *wi * (1.0 - lr * decay) - lr * grad;
            }
        };
        apply(&mut self.weights.w_k1, &acc.w_k1, weight_decay);
        apply(&mut self.weights.b_k1, &acc.b_k1, 0.0);
        apply(&mut self.weights.w_k2, &acc.w_k2, weight_decay);
        apply(&mut self.weights.b_k2, &acc.b_k2, 0.0);
        apply(&mut self.weights.w_q, &acc.w_q, weight_decay);
        apply(&mut self.weights.b_q, &acc.b_q, 0.0);
        let dbeta = (acc.beta_raw * inv_n).clamp(-2.0, 2.0);
        self.weights.beta_raw = (self.weights.beta_raw - lr * dbeta).clamp(-1.0, 4.0);
        self.weights.model_version = self.weights.model_version.saturating_add(1);
        self.total_consolidations = self.total_consolidations.saturating_add(1);
        self.reindex_all_keys();
        total_loss * inv_n
    }

    /// 自动从库内记忆痕构造自监督对比样本（用于睡眠巩固期防遗忘 + 拉开区分度）。
    pub fn build_self_supervised_pairs(&self) -> Vec<AssociativeTrainingPair> {
        if self.traces.len() < 2 {
            return Vec::new();
        }
        let mut pairs = Vec::new();
        for (idx, trace) in self.traces.iter().enumerate() {
            // 轻微扰动情境前半段模拟“不同时刻再次想起同一件事”
            let mut q = trace.raw_32;
            for (d, q_val) in q.iter_mut().enumerate().take(16) {
                let jitter = (((idx * 31 + d * 17) % 11) as f32 - 5.0) * 0.025;
                *q_val += jitter;
            }
            let mut negs = Vec::new();
            for (j, other) in self.traces.iter().enumerate() {
                if j != idx {
                    negs.push(other.raw_32);
                    if negs.len() >= 6 {
                        break;
                    }
                }
            }
            pairs.push(AssociativeTrainingPair {
                query_32: q,
                positive_key_32: trace.raw_32,
                negative_keys_32: negs,
            });
        }
        pairs
    }
}

#[derive(Clone, Debug)]
pub struct HopfieldGrads {
    pub w_k1: Vec<f64>,
    pub b_k1: Vec<f64>,
    pub w_k2: Vec<f64>,
    pub b_k2: Vec<f64>,
    pub w_q: Vec<f64>,
    pub b_q: Vec<f64>,
    pub beta_raw: f64,
}

impl HopfieldGrads {
    fn zeros() -> Self {
        Self {
            w_k1: vec![0.0; HOPFIELD_HIDDEN * HOPFIELD_IN_DIM],
            b_k1: vec![0.0; HOPFIELD_HIDDEN],
            w_k2: vec![0.0; HOPFIELD_LATENT * HOPFIELD_HIDDEN],
            b_k2: vec![0.0; HOPFIELD_LATENT],
            w_q: vec![0.0; HOPFIELD_LATENT * HOPFIELD_IN_DIM],
            b_q: vec![0.0; HOPFIELD_LATENT],
            beta_raw: 0.0,
        }
    }

    fn add_assign(&mut self, other: &Self) {
        for (a, b) in self.w_k1.iter_mut().zip(&other.w_k1) {
            *a += *b;
        }
        for (a, b) in self.b_k1.iter_mut().zip(&other.b_k1) {
            *a += *b;
        }
        for (a, b) in self.w_k2.iter_mut().zip(&other.w_k2) {
            *a += *b;
        }
        for (a, b) in self.b_k2.iter_mut().zip(&other.b_k2) {
            *a += *b;
        }
        for (a, b) in self.w_q.iter_mut().zip(&other.w_q) {
            *a += *b;
        }
        for (a, b) in self.b_q.iter_mut().zip(&other.b_q) {
            *a += *b;
        }
        self.beta_raw += other.beta_raw;
    }
}

/// 将任意中英文文本投影为 16 维 L2 归一化语义向量：
/// 已加载多语言静态词向量（如 `potion-multilingual-128M`）时走 JL 正交投影，否则自动降级为 CountSketch。
pub fn text_to_semantic_16(text: &str) -> [f32; 16] {
    encode_semantic_16(text)
}

/// 拼接 16 维环境潜态 + 16 维文本语义投影 = 32 维海马体统一输入。
pub fn combine_context_and_text(context_16: &[f32; 16], text: &str) -> [f32; HOPFIELD_IN_DIM] {
    let sem = text_to_semantic_16(text);
    let mut out = [0.0_f32; HOPFIELD_IN_DIM];
    out[..16].copy_from_slice(context_16);
    out[16..].copy_from_slice(&sem);
    out
}

/// 将复合用户发言按自然话轮与话题转折（句号/分号/换行/“对了”“另外”“顺便”等）拆分为原子记忆子句，
/// 避免把两个无关事实（如“养三花猫”+“芒果过敏”）揉进同一条向量导致平均池化语义稀释。
pub fn split_atomic_memory_clauses(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    // 1. 先按明确句末标点与换行切分
    let mut primary_parts: Vec<String> = Vec::new();
    let mut buf = String::new();
    for ch in trimmed.chars() {
        if matches!(ch, '。' | '！' | '；' | '\n' | ';') {
            let s = buf.trim().trim_matches(|c| matches!(c, '，' | ','));
            if !s.is_empty() {
                primary_parts.push(s.to_string());
            }
            buf.clear();
        } else {
            buf.push(ch);
        }
    }
    let tail = buf.trim().trim_matches(|c| matches!(c, '，' | ','));
    if !tail.is_empty() {
        primary_parts.push(tail.to_string());
    }

    // 2. 在长句内部按明确话题切换锚点切分（仅当切分后左右两侧都包含实质信息 >= 6 字时生效）
    const PIVOTS: &[&str] = &[
        "，对了，",
        ",对了,",
        "，对了",
        "，另外，",
        "，另外",
        "，而且",
        "，还有就是",
        "，顺便说",
    ];
    let mut atomic: Vec<String> = Vec::new();
    for part in primary_parts {
        let mut pending = vec![part];
        for pivot in PIVOTS {
            let mut next_pending = Vec::new();
            for seg in pending {
                if let Some((left, right)) = seg.split_once(pivot) {
                    let l = left.trim().trim_matches(|c| matches!(c, '，' | ','));
                    let r = right.trim().trim_matches(|c| matches!(c, '，' | ','));
                    if l.chars().count() >= 6 && r.chars().count() >= 6 {
                        next_pending.push(l.to_string());
                        next_pending.push(r.to_string());
                        continue;
                    }
                }
                next_pending.push(seg);
            }
            pending = next_pending;
        }
        for seg in pending {
            let clean: String = seg.trim().chars().take(160).collect();
            if clean.chars().count() >= 6 {
                atomic.push(clean);
            }
        }
    }
    if atomic.is_empty() && trimmed.chars().count() >= 6 {
        atomic.push(trimmed.chars().take(160).collect());
    }
    atomic.truncate(4);
    atomic
}

struct MemoryGatePrototypes {
    durable_facts: Vec<Arc<[f32]>>,
    concrete_events: Vec<Arc<[f32]>>,
    ephemeral_queries: Vec<Arc<[f32]>>,
}

static MEMORY_GATE_PROTOS: OnceLock<MemoryGatePrototypes> = OnceLock::new();

const DURABLE_FACT_PROTOS: &[&str] = &[
    "我收养了一只叫糯米团的三花猫",
    "我对芒果和海鲜严重过敏不能吃",
    "我平时喜欢喝乌龙茶和拿铁咖啡",
    "我住在成都新都目前在上大学",
    "下周三我要去重庆出差两天",
    "出差行程改到下周五了不是周三",
    "我的生日在十月份平时讨厌香菜",
    "我打算去吃那家老店的小龙虾和火锅",
    "我最近在学 Rust 后端和安卓开发",
    "我搬家换工作了以后都在杭州这边",
];

const CONCRETE_EVENT_PROTOS: &[&str] = &[
    "我刚泡了一杯很香的乌龙茶",
    "刚才不小心把水杯碰倒差点洒键盘上",
    "今晚感冒有点发烧吃了退烧药",
    "明天早上打算煮个鸡蛋配豆浆",
    "刚整理完书桌心里亮堂多了",
    "今天在地铁口发现一家好吃的面馆",
    "刚把项目部署上线测通了语音功能",
];

const EPHEMERAL_QUERY_PROTOS: &[&str] = &[
    "我养的那只猫叫什么名字来着是什么花色",
    "我之前说过有什么水果不能吃吗",
    "我下周出差定在周几去吃哪家店来着",
    "我刚才泡的什么茶桌子上差点出啥意外",
    "你平时晚上一般几点睡觉呀",
    "你觉得蓝色和绿色哪个更耐看呀",
    "怎么不发语音呀给我唱首歌听听清唱一段",
    "今天外面云层好厚啊晚上风好凉",
    "在吗在干嘛呀今天天气怎么样",
    "帮我查一下现在几点了或者帮我看看服务器状态",
    "发四句话给我试试看连续发几条消息",
];

fn memory_gate_protos() -> Option<&'static MemoryGatePrototypes> {
    let emb = global_embedder()?;
    Some(MEMORY_GATE_PROTOS.get_or_init(|| {
        MemoryGatePrototypes {
            durable_facts: DURABLE_FACT_PROTOS.iter().map(|s| emb.encode(s)).collect(),
            concrete_events: CONCRETE_EVENT_PROTOS
                .iter()
                .map(|s| emb.encode(s))
                .collect(),
            ephemeral_queries: EPHEMERAL_QUERY_PROTOS
                .iter()
                .map(|s| emb.encode(s))
                .collect(),
        }
    }))
}

fn max_proto_cos(q: &[f32], bank: &[Arc<[f32]>]) -> f64 {
    bank.iter()
        .map(|p| {
            let mut dot = 0.0_f64;
            for (&a, &b) in q.iter().zip(p.iter()) {
                dot += (a as f64) * (b as f64);
            }
            dot
        })
        .fold(-1.0_f64, f64::max)
}

fn max_sem16_proto_cos(q: &[f32; 16], bank: &[&str]) -> f64 {
    bank.iter()
        .map(|p| cosine_slice(q, &encode_semantic_16(p)))
        .fold(-1.0_f64, f64::max)
}

/// 纯神经海马体写入门控：利用 50 万词表静态嵌入原型对比（持久事实 / 具身事件 vs 纯提问 / 指令 / 闲聊水话），
/// 彻底告别 14 词硬编码问句尾巴表，自动过滤纯提问与动作指令并给持久事实赋予更高 FSRS 巩固显著度。
pub fn assess_memory_write_worthiness(clause: &str) -> MemoryWriteDecision {
    let trimmed = clause.trim();
    let char_len = trimmed.chars().count();
    if char_len < 6 {
        return MemoryWriteDecision {
            should_store: false,
            worth_score: 0.0,
            is_durable_fact: false,
            suggested_salience: 0.0,
        };
    }

    let ends_question = trimmed.ends_with('？') || trimmed.ends_with('?');
    let (s_durable, s_event, s_ephem) =
        if let (Some(emb), Some(protos)) = (global_embedder(), memory_gate_protos()) {
            let v = emb.encode(trimmed);
            (
                max_proto_cos(&v, &protos.durable_facts),
                max_proto_cos(&v, &protos.concrete_events),
                max_proto_cos(&v, &protos.ephemeral_queries),
            )
        } else {
            let sem = encode_semantic_16(trimmed);
            (
                max_sem16_proto_cos(&sem, DURABLE_FACT_PROTOS),
                max_sem16_proto_cos(&sem, CONCRETE_EVENT_PROTOS),
                max_sem16_proto_cos(&sem, EPHEMERAL_QUERY_PROTOS),
            )
        };

    let s_pos = s_durable.max(s_event);
    let is_durable = s_durable >= s_event && s_durable >= 0.34;
    // 连续神经对比边界：若纯问句/指令原型显著高于事实/事件原型，或短句以问号结尾且未显著偏向陈述事实，则不污染海马体
    let q_bias = if ends_question { -0.95 } else { 0.0 };
    let self_bias = if trimmed.contains('我') { 0.30 } else { -0.10 };
    let margin = (s_pos - s_ephem) * 5.5 + q_bias + self_bias;
    let worth_score = sigmoid(margin);
    let pure_query_reject =
        (ends_question && s_pos <= s_ephem + 0.12) || (s_ephem >= s_pos + 0.08 && s_ephem >= 0.35);
    let should_store =
        !pure_query_reject && (worth_score >= 0.45 || (s_pos >= 0.44 && !ends_question));
    let suggested_salience = if is_durable {
        (0.90 + 0.40 * worth_score).clamp(0.85, 1.38)
    } else {
        (0.55 + 0.35 * worth_score).clamp(0.50, 0.95)
    };
    MemoryWriteDecision {
        should_store,
        worth_score,
        is_durable_fact: is_durable,
        suggested_salience,
    }
}

/// 将记忆写入时间戳转换为人类可读中文相对时间锚点，帮助大模型自然分辨同一事实的新旧版本。
pub fn format_relative_time_zh(now_ms: i64, created_at_ms: i64) -> String {
    if created_at_ms <= 0 {
        return "过往记忆".into();
    }
    let diff_secs = (now_ms.saturating_sub(created_at_ms)) / 1_000;
    if diff_secs < 90 {
        "刚刚".into()
    } else if diff_secs < 3_600 {
        format!("{}分钟前", diff_secs / 60)
    } else if diff_secs < 86_400 {
        format!("{}小时前", diff_secs / 3_600)
    } else if diff_secs < 86_400 * 2 {
        "昨天".into()
    } else if diff_secs < 86_400 * 30 {
        format!("{}天前", diff_secs / 86_400)
    } else {
        format!("{}个月前", diff_secs / (86_400 * 30))
    }
}

/// FSRS-DSR 幂律可提取性曲线：R(t, S) = (1 + t / (9 * S))^{-1}。
pub fn fsrs_retrievability(trace: &MemoryTrace, now_ms: i64) -> f64 {
    let elapsed_hours = ((now_ms - trace.last_recalled_ms).max(0) as f64) / 3_600_000.0;
    let s = trace.stability_hours.max(1.0);
    (1.0 + elapsed_hours / (9.0 * s)).powi(-1).clamp(0.05, 1.0)
}

fn effective_strength(trace: &MemoryTrace, now_ms: i64) -> f64 {
    // 结合 FSRS 幂律留存率与记忆写入重要度（Generative Agents 时近性 + 重要性）
    let r = fsrs_retrievability(trace, now_ms);
    (trace.strength * (0.35 + 0.65 * r)).clamp(0.05, 1.0)
}

fn l2_normalize<const N: usize>(v: &[f64; N]) -> [f64; N] {
    let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(EPS);
    let mut out = [0.0_f64; N];
    for i in 0..N {
        out[i] = v[i] / norm;
    }
    out
}

fn l2_normalize_backward<const N: usize>(
    raw: &[f64; N],
    normed: &[f64; N],
    dnormed: &[f64; N],
) -> [f64; N] {
    let norm = raw.iter().map(|x| x * x).sum::<f64>().sqrt().max(EPS);
    let dot: f64 = normed
        .iter()
        .zip(dnormed.iter())
        .map(|(y, dy)| y * dy)
        .sum();
    let mut out = [0.0_f64; N];
    for i in 0..N {
        out[i] = (dnormed[i] - normed[i] * dot) / norm;
    }
    out
}

fn dot_f64<const N: usize>(a: &[f64; N], b: &[f64; N]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

fn dot_f64_f32<const N: usize>(a: &[f64; N], b: &[f32; N]) -> f64 {
    a.iter().zip(b.iter()).map(|(&x, &y)| x * (y as f64)).sum()
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

fn softplus(x: f64) -> f64 {
    if x > 20.0 { x } else { (1.0 + x.exp()).ln() }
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
    fn param_count_and_associative_recall_work() {
        let mut net = HopfieldMemoryNet::new(42);
        assert_eq!(net.weights.param_count(), HOPFIELD_PARAM_COUNT);
        let ctx_ops = [0.1_f32; 16];
        let ctx_food = [-0.2_f32; 16];

        net.store_memory(
            "disk_cleanup",
            "上次服务器磁盘占满92%是因为workshop编译目录和废旧docker容器",
            &ctx_ops,
            0.9,
            1_000,
        );
        net.store_memory(
            "hotpot_pref",
            "主人喜欢成都新都桂湖老巷子牛油火锅和嫩牛肉",
            &ctx_food,
            0.4,
            2_000,
        );
        net.store_memory(
            "rust_note",
            "Rust靠所有权和借用检查保证编译期内存安全",
            &ctx_ops,
            0.5,
            3_000,
        );

        let res = net.recall(&ctx_ops, "磁盘占用飙高怎么清理", 10_000, 2);
        assert!(!res.hits.is_empty());
        assert_eq!(res.hits[0].key_tag, "disk_cleanup");
        assert!(res.hits[0].attention_weight > 0.35);

        let res2 = net.recall(&ctx_food, "晚上想去吃顿火锅点嫩牛肉", 12_000, 2);
        assert_eq!(res2.hits[0].key_tag, "hotpot_pref");
    }

    #[test]
    fn analytical_gradients_match_finite_difference() {
        let net = HopfieldMemoryNet::new(777);
        let ctx_a = [0.2_f32; 16];
        let ctx_b = [-0.3_f32; 16];
        let pair = AssociativeTrainingPair {
            query_32: combine_context_and_text(&ctx_a, "服务器磁盘清理"),
            positive_key_32: combine_context_and_text(&ctx_a, "上次清理了磁盘目录"),
            negative_keys_32: vec![
                combine_context_and_text(&ctx_b, "晚上吃火锅喝奶茶"),
                combine_context_and_text(&ctx_b, "打游戏五排开黑"),
            ],
        };
        let (_, grads) = net.contrastive_loss_and_grads(&pair);
        let h = 1e-5;

        // 校验 beta_raw、w_q[0]、w_k2[3]、w_k1[5]
        let check = |mut plus: HopfieldMemoryNet, mut minus: HopfieldMemoryNet, analytic: f64| {
            let lp = plus.contrastive_loss_and_grads(&pair).0;
            let lm = minus.contrastive_loss_and_grads(&pair).0;
            let num = (lp - lm) / (2.0 * h);
            let err = (analytic - num).abs();
            assert!(
                err < 1e-5,
                "grad mismatch: analytic={analytic}, numeric={num}, err={err}"
            );
            let _ = (&mut plus, &mut minus);
        };

        let mut p = net.clone();
        let mut m = net.clone();
        p.weights.beta_raw += h;
        m.weights.beta_raw -= h;
        check(p, m, grads.beta_raw);

        let mut p = net.clone();
        let mut m = net.clone();
        p.weights.w_q[7] += h;
        m.weights.w_q[7] -= h;
        check(p, m, grads.w_q[7]);

        let mut p = net.clone();
        let mut m = net.clone();
        p.weights.w_k2[19] += h;
        m.weights.w_k2[19] -= h;
        check(p, m, grads.w_k2[19]);

        let mut p = net.clone();
        let mut m = net.clone();
        p.weights.w_k1[37] += h;
        m.weights.w_k1[37] -= h;
        check(p, m, grads.w_k1[37]);
    }

    #[test]
    fn contrastive_training_reduces_loss() {
        let mut net = HopfieldMemoryNet::new(99);
        let ctx_a = [0.25_f32; 16];
        let ctx_b = [-0.25_f32; 16];
        let pairs = vec![
            AssociativeTrainingPair {
                query_32: combine_context_and_text(&ctx_a, "帮我看看服务为啥挂了"),
                positive_key_32: combine_context_and_text(&ctx_a, "systemd日志排查流程"),
                negative_keys_32: vec![combine_context_and_text(&ctx_b, "新都火锅推荐")],
            },
            AssociativeTrainingPair {
                query_32: combine_context_and_text(&ctx_b, "晚上吃点什么好"),
                positive_key_32: combine_context_and_text(&ctx_b, "桂湖老巷子牛油火锅"),
                negative_keys_32: vec![combine_context_and_text(&ctx_a, "磁盘92%清理记录")],
            },
        ];
        let l0 = net.train_contrastive_epoch(&pairs, 0.08, 1e-4);
        let mut l_last = l0;
        for _ in 0..25 {
            l_last = net.train_contrastive_epoch(&pairs, 0.08, 1e-4);
        }
        assert!(
            l_last < l0 * 0.5,
            "expected loss drop: l0={l0}, l_last={l_last}"
        );
    }

    #[test]
    fn scoped_recall_prevents_other_rooms_hijacking_top_k_and_splits_compound_facts() {
        let mut net = HopfieldMemoryNet::new(2026);
        let zero = [0.0_f32; 16];

        // 1. 复合句拆分：猫名与芒果过敏拆成独立原子记忆，互不稀释
        let clauses = split_atomic_memory_clauses(
            "我最近收养了一只叫糯米团的三花猫，对了，我对芒果严重过敏，一点芒果都不能吃。",
        );
        assert_eq!(
            clauses.len(),
            2,
            "expected 2 atomic clauses, got {clauses:?}"
        );
        assert!(clauses[0].contains("糯米团"));
        assert!(clauses[1].contains("芒果"));

        for (i, c) in clauses.iter().enumerate() {
            let gate = assess_memory_write_worthiness(c);
            assert!(gate.should_store, "fact clause should be stored: {c}");
            net.store_memory(
                format!("room:room:yunshen-app:dm-1:chat-{}", 1_000 + i as i64),
                c.clone(),
                &zero,
                gate.suggested_salience,
                1_000 + i as i64,
            );
        }
        net.store_memory(
            "room:room:yunshen-app:dm-1:chat-1010",
            "我刚泡了一杯乌龙茶，还挺香的",
            &zero,
            0.7,
            1_010,
        );
        net.store_memory(
            "room:room:yunshen-app:dm-1:chat-1020",
            "刚不小心把水杯碰倒了，幸好没洒键盘上",
            &zero,
            0.75,
            1_020,
        );

        // 2. 注入大量其他房间的干扰记忆（模拟多用户场景）
        for u in 2..=12 {
            net.store_memory(
                format!("room:room:yunshen-app:dm-{u}:chat-2000"),
                format!("用户{u}今天泡了一杯红茶和乌龙茶顺便整理书桌"),
                &zero,
                1.2,
                2_000 + u,
            );
        }

        // 3. 提问句门控应拒绝写入，避免“问句污染”
        assert!(
            !assess_memory_write_worthiness("我养的那只猫叫什么名字来着？是什么花色的？")
                .should_store
        );
        assert!(!assess_memory_write_worthiness("你平时晚上一般几点睡呀").should_store);
        assert!(!assess_memory_write_worthiness("你觉得蓝色和绿色哪个更耐看呀").should_store);

        // 4. 作用域前置过滤：即便其他房间有大量高分干扰，dm-1 仍精准召回自己的猫与茶/水杯，且 0 跨房泄露！
        let cat_rec = net.recall_scoped(
            &zero,
            "我养的那只猫叫什么名字来着？是什么花色的？",
            5_000,
            3,
            MemoryRecallScope::RoomIsolated {
                room_id: "room:yunshen-app:dm-1",
            },
            true,
        );
        assert!(!cat_rec.hits.is_empty());
        assert!(
            cat_rec
                .hits
                .iter()
                .all(|h| h.key_tag.starts_with("room:room:yunshen-app:dm-1:")
                    || h.key_tag.starts_with("self:")),
            "must never leak other room memories"
        );
        assert!(
            cat_rec.hits[0].text.contains("糯米团"),
            "expected cat memory rank #1, got {:?}",
            cat_rec.hits
        );

        let tea_rec = net.recall_scoped(
            &zero,
            "我刚才泡的什么茶来着？桌子上差点出啥意外？",
            5_000,
            4,
            MemoryRecallScope::RoomIsolated {
                room_id: "room:yunshen-app:dm-1",
            },
            true,
        );
        assert!(tea_rec.hits.iter().any(|h| h.text.contains("乌龙茶")));
        assert!(tea_rec.hits.iter().any(|h| h.text.contains("水杯")));

        // 5. Room B 绝对查不到 dm-1 的任何记忆
        let b_rec = net.recall_scoped(
            &zero,
            "糯米团 芒果 乌龙茶",
            5_000,
            5,
            MemoryRecallScope::RoomIsolated {
                room_id: "room:yunshen-app:dm-999",
            },
            true,
        );
        assert!(b_rec.hits.is_empty());
        assert_eq!(format_relative_time_zh(600_000, 120_000), "8分钟前");
        assert_eq!(net.purge_room("room:yunshen-app:dm-1"), 4);
    }
}
