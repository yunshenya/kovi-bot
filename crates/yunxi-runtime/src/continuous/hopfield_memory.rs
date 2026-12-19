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

use super::semantic_embed::{encode_semantic_16, hybrid_semantic_similarity};
use serde::{Deserialize, Serialize};

pub const HOPFIELD_IN_DIM: usize = 32;
pub const HOPFIELD_HIDDEN: usize = 48;
pub const HOPFIELD_LATENT: usize = 16;
pub const HOPFIELD_PARAM_COUNT: usize = (HOPFIELD_HIDDEN * HOPFIELD_IN_DIM + HOPFIELD_HIDDEN)
    + (HOPFIELD_LATENT * HOPFIELD_HIDDEN + HOPFIELD_LATENT)
    + (HOPFIELD_LATENT * HOPFIELD_IN_DIM + HOPFIELD_LATENT)
    + (HOPFIELD_LATENT * HOPFIELD_LATENT + HOPFIELD_LATENT)
    + (HOPFIELD_IN_DIM + 1)
    + 1; // 1584 + 784 + 528 + 272 + 33 + 1 = 3,202

const MAX_MEMORY_TRACES: usize = 160;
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

/// 单条海马体情景记忆痕（Memory Trace，含 FSRS-DSR 稳定性与难度参数）。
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
        self.surprise_momentum =
            0.65 * self.surprise_momentum + 0.35 * surprise.clamp(0.0, 2.0);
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

        if self.traces.len() >= MAX_MEMORY_TRACES {
            // 淘汰 FSRS 留存率最低的记忆痕
            if let Some((weakest_idx, _)) = self
                .traces
                .iter()
                .enumerate()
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
        });
        id
    }

    /// 执行两步 Modern Hopfield 连续联想召回，并强化命中记忆痕。
    pub fn recall(
        &mut self,
        context_16: &[f32; 16],
        query_text: &str,
        now_ms: i64,
        top_k: usize,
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

        let query_32 = combine_context_and_text(context_16, query_text);
        let mut q = self.encode_query(&query_32);
        let beta = self.weights.beta();
        let strengths: Vec<f64> = self
            .traces
            .iter()
            .map(|t| effective_strength(t, now_ms))
            .collect();

        let mut probs = vec![0.0_f64; self.traces.len()];
        let mut cosines = vec![0.0_f64; self.traces.len()];
        let mut lse = 0.0_f64;

        // 2-step Modern Hopfield iterative update（已加载多语言静态词向量时叠加全维精确余弦相似度）
        for _step in 0..2 {
            let mut logits = Vec::with_capacity(self.traces.len());
            for (idx, trace) in self.traces.iter().enumerate() {
                let cos = dot_f64_f32(&q, &trace.stored_key_16);
                let (hyb, has_static) = hybrid_semantic_similarity(query_text, &trace.text);
                cosines[idx] = if has_static {
                    (0.45 * cos + 0.55 * hyb).clamp(-1.0, 1.0)
                } else {
                    let lex = char_bigram_overlap(query_text, &trace.text);
                    (cos + 0.65 * lex).clamp(-1.0, 1.0)
                };
                logits.push(beta * cosines[idx] + 0.25 * (strengths[idx] + 1e-4).ln());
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
            for (i, trace) in self.traces.iter().enumerate() {
                let p = probs[i];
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

        let mut ranked: Vec<usize> = (0..self.traces.len()).collect();
        ranked.sort_by(|&a, &b| {
            probs[b]
                .partial_cmp(&probs[a])
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut hits = Vec::new();
        for idx in ranked.into_iter().take(top_k) {
            let trace = &mut self.traces[idx];
            if probs[idx] >= 0.08 || cosines[idx] >= 0.20 {
                // FSRS-DSR (Ye et al., KDD 2022) 成功召回后更新幂律记忆稳定性 S' 与难度 D'
                let retrievability = fsrs_retrievability(trace, now_ms);
                let s = trace.stability_hours.max(1.0);
                let d = trace.difficulty.clamp(0.05, 0.95);
                let gain = 1.0 + 0.55 * (1.1 - d) * s.powf(-0.2) * ((0.8 * (1.0 - retrievability)).exp() - 0.85).max(0.15);
                trace.stability_hours = (s * gain).clamp(6.0, 4_320.0);
                trace.difficulty = (d - 0.025).clamp(0.05, 0.95);
                trace.last_recalled_ms = now_ms;
                trace.recall_count = trace.recall_count.saturating_add(1);
                trace.strength = (trace.strength + 0.04).clamp(0.1, 1.0);
                hits.push(MemoryRecallHit {
                    id: trace.id.clone(),
                    key_tag: trace.key_tag.clone(),
                    text: trace.text.clone(),
                    attention_weight: probs[idx],
                    cosine_similarity: cosines[idx],
                    effective_strength: strengths[idx],
                });
            }
        }
        self.total_recalls = self.total_recalls.saturating_add(1);

        HopfieldRecallResult {
            hits,
            retrieved_latent,
            hopfield_energy,
            attention_entropy,
            memory_count: self.traces.len(),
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

fn char_bigram_overlap(a: &str, b: &str) -> f64 {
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
    if x > 20.0 {
        x
    } else {
        (1.0 + x.exp()).ln()
    }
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
        assert!(l_last < l0 * 0.5, "expected loss drop: l0={l0}, l_last={l_last}");
    }
}
