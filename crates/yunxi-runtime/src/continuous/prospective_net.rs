// SPDX-License-Identifier: GPL-3.0-only
//! #21 嘴侧前额叶前瞻记忆与时间脉冲网（`NeuralProspectiveIntentNet`，3,236 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Brodmann Area 10（Rostral PFC 前瞻记忆，Prospective Memory）**：
//!   在对方随口提到未来待发生事件（如「明天大汇报」「下周五去重庆吃小龙虾」「一会儿吃退烧药」）时，
//!   无需人工设提醒或写死日期正则，由神经网络直接识别“值得日后惦记的事”并回归出连续对数回访窗口；
//! - **Attention Is All You Need（Vaswani et al., 2017）**：
//!   复用 4 头自注意力 `TransformerEncoderBlock`（2,176 参数）在 `potion-multilingual-128M` 逐 Token 序列上
//!   做上下文编码，捕捉“已经做完 vs 即将去做”的语序与语义差异；
//! - **海马体时间细胞高斯脉冲（Hippocampal Time Cells）**：
//!   对挂起的前瞻槽位计算对数时间高斯激活 $a_i(t) = w_i \exp\left(-\frac{(\ln \Delta t - \mu_i)^2}{2\sigma_i^2}\right)$，
//!   自然涌现“到点后刚好想起并追问结果”，直接接入 `#20 DMN` 4 头交叉注意力与 `∅` 空槽竞争；
//! - **在线自监督校准**：
//!   当对方事后提及事件结果时，真实时间差 $\ln \Delta t_{\text{true}}$ 反向传播更新 $\mu_\tau, \sigma_\tau$ 与 Transformer 权重。

#![allow(clippy::needless_range_loop)]

use super::attention_core::{ATTN_D_MODEL, TransformerBlockGrads, TransformerEncoderBlock};
use super::initiative_net::MemorySparkCandidate;
use super::semantic_embed::{
    encode_semantic_tokens_16, global_embedder, memory_retrieval_similarity,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

pub const PROSPECTIVE_AUX_DIM: usize = 12;
pub const PROSPECTIVE_IN_DIM: usize = ATTN_D_MODEL + PROSPECTIVE_AUX_DIM; // 28
pub const PROSPECTIVE_HIDDEN: usize = 32;
pub const PROSPECTIVE_OUT_DIM: usize = 4; // [future_logit, mu_log_hours, sigma_raw, stake_logit]
pub const PROSPECTIVE_HEAD_PARAMS: usize = PROSPECTIVE_HIDDEN * PROSPECTIVE_IN_DIM
    + PROSPECTIVE_HIDDEN
    + PROSPECTIVE_OUT_DIM * PROSPECTIVE_HIDDEN
    + PROSPECTIVE_OUT_DIM; // 896 + 32 + 128 + 4 = 1,060
pub const PROSPECTIVE_NET_PARAM_COUNT: usize =
    super::attention_core::TRANSFORMER_BLOCK_PARAM_COUNT + PROSPECTIVE_HEAD_PARAMS; // 2176 + 1060 = 3,236

pub const PROSPECTIVE_SCHEMA_VERSION: u32 = 2;
const MAX_SLOTS_PER_ROOM: usize = 16;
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

#[inline]
fn softplus(x: f64) -> f64 {
    if x > 20.0 { x } else { (1.0 + x.exp()).ln() }
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

fn cst_hour_and_dow(now_ms: i64) -> (f64, f64) {
    let secs = now_ms.div_euclid(1_000) + 8 * 3_600;
    let day_secs = secs.rem_euclid(86_400) as f64;
    let hour = day_secs / 3_600.0;
    // 1970-01-01 为周四 (3)
    let dow = ((secs.div_euclid(86_400) + 3).rem_euclid(7)) as f64;
    (hour, dow)
}

const PROSP_NEAR_PROTOS: &[&str] = &[
    "一会儿吃退烧药看看退不退烧",
    "待会儿要面试有点紧张",
    "等雨停了出去跑一圈",
    "今晚要加班赶项目发布",
    "马上开会汇报方案",
];
const PROSP_NEXT_PROTOS: &[&str] = &[
    "明天上午有个大汇报好紧张",
    "明天要去医院复查身体",
    "明早赶高铁出差去外地",
    "明天考试希望能顺利过关",
];
const PROSP_MULTI_PROTOS: &[&str] = &[
    "下周五要去重庆出差两天吃老甘家小龙虾",
    "过几天周末打算回家看外婆",
    "下周三要参加毕业答辩",
    "这周末准备搬新家收拾屋子",
];
const PROSP_FLAT_PROTOS: &[&str] = &[
    "昨天看了一部老电影挺好看的",
    "今天下午外面云层好厚啊",
    "刚整理完书桌舒服多了",
    "你觉得蓝色和绿色哪个更耐看呀",
    "平时喜欢喝乌龙茶和拿铁",
];
const PROSP_STAKES_PROTOS: &[&str] = &[
    "重要汇报答辩面试考试好紧张",
    "发烧感冒生病去医院复查吃药",
    "赶高铁出差搬新家签合同手术",
    "线上发布加班怕出事故有点忐忑",
];

struct ProspectiveProtoBank {
    near_future: Vec<Arc<[f32]>>,
    next_day: Vec<Arc<[f32]>>,
    multi_day: Vec<Arc<[f32]>>,
    past_or_flat: Vec<Arc<[f32]>>,
    high_stakes: Vec<Arc<[f32]>>,
}

static PROSPECTIVE_PROTOS: OnceLock<ProspectiveProtoBank> = OnceLock::new();

fn prospective_protos() -> Option<&'static ProspectiveProtoBank> {
    let emb = global_embedder()?;
    Some(PROSPECTIVE_PROTOS.get_or_init(|| {
        let enc = |list: &[&str]| list.iter().map(|s| emb.encode(s)).collect::<Vec<_>>();
        ProspectiveProtoBank {
            near_future: enc(PROSP_NEAR_PROTOS),
            next_day: enc(PROSP_NEXT_PROTOS),
            multi_day: enc(PROSP_MULTI_PROTOS),
            past_or_flat: enc(PROSP_FLAT_PROTOS),
            high_stakes: enc(PROSP_STAKES_PROTOS),
        }
    }))
}

fn max_cos_bank(v: &[f32], bank: &[Arc<[f32]>]) -> f64 {
    bank.iter()
        .map(|p| {
            v.iter()
                .zip(p.iter())
                .map(|(&a, &b)| (a as f64) * (b as f64))
                .sum::<f64>()
        })
        .fold(0.0_f64, f64::max)
}

fn max_offline_proto_sim(text: &str, protos: &[&str]) -> f64 {
    protos
        .iter()
        .map(|s| memory_retrieval_similarity(text, s).0)
        .fold(0.0_f64, f64::max)
}

/// 提取前瞻记忆 12 维纯神经连续辅助特征（周期时间编码 + 50 万词表时间尺度与重要性语义原型响应 + 话轮形态，零关键词表）。
pub fn extract_prospective_aux(text: &str, now_ms: i64) -> [f64; PROSPECTIVE_AUX_DIM] {
    let trimmed = text.trim();
    let (hour, dow) = cst_hour_and_dow(now_ms);
    let h_rad = 2.0 * std::f64::consts::PI * hour / 24.0;
    let d_rad = 2.0 * std::f64::consts::PI * dow / 7.0;

    let (sim_near, sim_next, sim_multi, sim_flat, emotional_urgency) =
        if let (Some(emb), Some(bank)) = (global_embedder(), prospective_protos()) {
            let v = emb.encode(trimmed);
            (
                max_cos_bank(&v, &bank.near_future),
                max_cos_bank(&v, &bank.next_day),
                max_cos_bank(&v, &bank.multi_day),
                max_cos_bank(&v, &bank.past_or_flat),
                ((max_cos_bank(&v, &bank.high_stakes) - 0.25) / 0.55).clamp(0.0, 1.0),
            )
        } else {
            (
                max_offline_proto_sim(trimmed, PROSP_NEAR_PROTOS),
                max_offline_proto_sim(trimmed, PROSP_NEXT_PROTOS),
                max_offline_proto_sim(trimmed, PROSP_MULTI_PROTOS),
                max_offline_proto_sim(trimmed, PROSP_FLAT_PROTOS),
                (max_offline_proto_sim(trimmed, PROSP_STAKES_PROTOS) * 1.4).clamp(0.0, 1.0),
            )
        };

    let char_len_norm = (trimmed.chars().count() as f64 / 48.0).clamp(0.0, 1.5);
    let is_question = if trimmed.ends_with('？') || trimmed.ends_with('?') {
        1.0
    } else {
        0.0
    };
    let has_first_person = if trimmed.contains('我') || trimmed.contains('咱') {
        1.0
    } else {
        0.0
    };

    // 相对过去/静态原型的对比语义边际，避免高维静态嵌入基线余弦淹没“未来 vs 过去/平淡”判别信号
    let near_margin = ((sim_near - sim_flat * 0.85) * 2.2).clamp(-1.0, 1.5);
    let next_margin = ((sim_next - sim_flat * 0.85) * 2.2).clamp(-1.0, 1.5);
    let multi_margin = ((sim_multi - sim_flat * 0.85) * 2.2).clamp(-1.0, 1.5);
    let flat_margin =
        ((sim_flat - sim_near.max(sim_next).max(sim_multi) * 0.85) * 2.2).clamp(-1.0, 1.5);

    [
        h_rad.sin(),
        h_rad.cos(),
        d_rad.sin(),
        d_rad.cos(),
        near_margin,
        next_margin,
        multi_margin,
        flat_margin,
        char_len_norm,
        is_question,
        has_first_person,
        emotional_urgency,
    ]
}

fn encode_token_seq(text: &str) -> Vec<[f64; ATTN_D_MODEL]> {
    encode_semantic_tokens_16(text, 20)
        .into_iter()
        .map(|v| {
            let mut out = [0.0_f64; ATTN_D_MODEL];
            for d in 0..ATTN_D_MODEL {
                out[d] = f64::from(v[d]);
            }
            out
        })
        .collect()
}

/// 单次前瞻记忆评估输出。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProspectivePrediction {
    /// 该句包含值得日后回访的未来事件概率 `0..1`
    pub future_prob: f64,
    /// 预测最佳回访等待时长（小时，连续值 `0.5..180.0`）
    pub predicted_horizon_hours: f64,
    /// 对数回访时长均值 $\mu_\tau$
    pub mu_log_hours: f64,
    /// 对数回访时长标准差 $\sigma_\tau$
    pub sigma_log_hours: f64,
    /// 情感重要性权重 `0..1`
    pub emotional_stakes: f64,
}

/// 挂在房间里的单个待回访前瞻记忆槽位（严格按房间隔离）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProspectiveSlot {
    /// 待回访只代表运行记忆。正文校准要求创建时和反馈时都允许训练。
    #[serde(default)]
    pub training_allowed: bool,
    pub id: String,
    pub room_id: String,
    pub summary: String,
    pub created_at_ms: i64,
    pub mu_log_hours: f64,
    pub sigma_log_hours: f64,
    pub emotional_stakes: f64,
    pub followed_up: bool,
    pub followed_up_at_ms: Option<i64>,
}

impl ProspectiveSlot {
    /// 计算海马体时间细胞高斯脉冲激活度 $a(t) \in [0, 1]$。
    pub fn pulse_activation(&self, now_ms: i64) -> f64 {
        if self.followed_up {
            return 0.0;
        }
        let elapsed_hours = ((now_ms - self.created_at_ms).max(60_000) as f64) / 3_600_000.0;
        let expected_h = self.mu_log_hours.exp().clamp(0.5, 180.0);
        // 至少过了预期窗口的 40% 才开始进入回访激活区，避免刚说完 2 分钟就追问“明天汇报怎么样了”
        if elapsed_hours < (expected_h * 0.40).max(0.35) {
            return 0.0;
        }
        let z = (elapsed_hours.ln() - self.mu_log_hours) / self.sigma_log_hours.max(0.25);
        let gauss = (-0.5 * z * z).exp();
        (self.emotional_stakes.clamp(0.25, 1.0) * gauss).clamp(0.0, 1.0)
    }
}

/// 供引导训练与在线/睡眠巩固使用的样本。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProspectiveTrainingSample {
    pub text: String,
    pub at_ms: i64,
    pub is_future: f64,
    /// 仅当 `is_future > 0.5` 时监督对数回访时长目标 `ln(hours)`
    pub target_log_hours: f64,
    pub target_stakes: f64,
}

/// #21 嘴侧前额叶前瞻记忆与时间脉冲网（3,236 参数，支持精确解析梯度与睡眠巩固）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralProspectiveIntentNet {
    pub model_version: u64,
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub token_encoder: TransformerEncoderBlock,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    #[serde(default)]
    pub room_slots: BTreeMap<String, Vec<ProspectiveSlot>>,
    #[serde(default)]
    pub online_samples: Vec<ProspectiveTrainingSample>,
    #[serde(default)]
    pub total_observations: u64,
    #[serde(default)]
    pub total_slots_created: u64,
    #[serde(default)]
    pub total_online_calibrations: u64,
    #[serde(default)]
    pub bootstrapped_with_static_embed: bool,
}

fn default_schema_version() -> u32 {
    PROSPECTIVE_SCHEMA_VERSION
}

impl Default for NeuralProspectiveIntentNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1221)
    }
}

impl NeuralProspectiveIntentNet {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = seed ^ 0x5052_4f53_5045_4354;
        let s1 = (2.0 / (PROSPECTIVE_IN_DIM + PROSPECTIVE_HIDDEN) as f64).sqrt();
        let s2 = (2.0 / (PROSPECTIVE_HIDDEN + PROSPECTIVE_OUT_DIM) as f64).sqrt();
        let w1 = (0..PROSPECTIVE_HIDDEN * PROSPECTIVE_IN_DIM)
            .map(|_| next_rand_signed(&mut rng) * s1)
            .collect();
        let w2 = (0..PROSPECTIVE_OUT_DIM * PROSPECTIVE_HIDDEN)
            .map(|_| next_rand_signed(&mut rng) * s2)
            .collect();
        Self {
            model_version: 1,
            schema_version: PROSPECTIVE_SCHEMA_VERSION,
            token_encoder: TransformerEncoderBlock::init_seeded(seed.wrapping_add(73)),
            w1,
            b1: vec![0.0; PROSPECTIVE_HIDDEN],
            w2,
            b2: vec![-0.2, 2.0, 0.3, 0.0],
            room_slots: BTreeMap::new(),
            online_samples: Vec::new(),
            total_observations: 0,
            total_slots_created: 0,
            total_online_calibrations: 0,
            bootstrapped_with_static_embed: global_embedder().is_some(),
        }
    }

    pub fn param_count(&self) -> usize {
        self.token_encoder.param_count()
            + self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_prospective_dataset();
        for ep in 0..220 {
            let lr = if ep < 110 { 0.10 } else { 0.045 };
            net.train_epoch(&data, lr, 1.2e-3);
        }
        net.model_version = 1;
        net.schema_version = PROSPECTIVE_SCHEMA_VERSION;
        net.bootstrapped_with_static_embed = global_embedder().is_some();
        net
    }

    pub fn rebootstrap_with_current_embedder(&mut self) {
        let existing_slots = std::mem::take(&mut self.room_slots);
        let existing_online = std::mem::take(&mut self.online_samples);
        let obs = self.total_observations;
        let created = self.total_slots_created;
        let cal = self.total_online_calibrations;
        let mut fresh = Self::bootstrapped(2026_1221);
        if !existing_online.is_empty() {
            for _ in 0..12 {
                fresh.train_epoch(&existing_online, 0.02, 1e-4);
            }
        }
        fresh.room_slots = existing_slots;
        fresh.online_samples = existing_online;
        fresh.total_observations = obs;
        fresh.total_slots_created = created;
        fresh.total_online_calibrations = cal;
        fresh.bootstrapped_with_static_embed = global_embedder().is_some();
        *self = fresh;
    }

    fn forward_from_input(
        &self,
        x: &[f64; PROSPECTIVE_IN_DIM],
    ) -> (
        [f64; PROSPECTIVE_HIDDEN],
        [f64; PROSPECTIVE_HIDDEN],
        [f64; PROSPECTIVE_OUT_DIM],
    ) {
        let mut pre = [0.0_f64; PROSPECTIVE_HIDDEN];
        let mut h = [0.0_f64; PROSPECTIVE_HIDDEN];
        for r in 0..PROSPECTIVE_HIDDEN {
            let mut sum = self.b1[r];
            let row = r * PROSPECTIVE_IN_DIM;
            for c in 0..PROSPECTIVE_IN_DIM {
                sum += self.w1[row + c] * x[c];
            }
            pre[r] = sum;
            h[r] = silu(sum);
        }
        let mut out = [0.0_f64; PROSPECTIVE_OUT_DIM];
        for k in 0..PROSPECTIVE_OUT_DIM {
            let mut sum = self.b2[k];
            let row = k * PROSPECTIVE_HIDDEN;
            for r in 0..PROSPECTIVE_HIDDEN {
                sum += self.w2[row + r] * h[r];
            }
            out[k] = sum;
        }
        (pre, h, out)
    }

    /// 前向预测单句话的前瞻记忆意图、连续回访时长与情感重要性。
    pub fn predict(&self, text: &str, now_ms: i64) -> ProspectivePrediction {
        let toks = encode_token_seq(text);
        let pooled = self.token_encoder.encode_pooled(&toks, true, false, false);
        let aux = extract_prospective_aux(text, now_ms);
        let mut x = [0.0_f64; PROSPECTIVE_IN_DIM];
        x[..ATTN_D_MODEL].copy_from_slice(&pooled);
        x[ATTN_D_MODEL..].copy_from_slice(&aux);
        let (_, _, out) = self.forward_from_input(&x);
        let future_prob = sigmoid(out[0]);
        let mu_log_hours = out[1].clamp(-0.7, 5.2);
        let sigma_log_hours = (softplus(out[2]) + 0.25).clamp(0.25, 2.0);
        let emotional_stakes = sigmoid(out[3]);
        ProspectivePrediction {
            future_prob,
            predicted_horizon_hours: mu_log_hours.exp().clamp(0.5, 180.0),
            mu_log_hours,
            sigma_log_hours,
            emotional_stakes,
        }
    }

    /// 观察用户的一条私聊消息：
    /// 1) 若与房间内已有待回访前瞻槽位语义高度匹配且过了合理时间，自动标记完成并用真实间隔校准时间回归头；
    /// 2) 若神经网络判定该句包含新的高价值未来事件，自动挂入该房间的隔离前瞻槽位池。
    pub fn observe_room_message(
        &mut self,
        room_id: &str,
        text: &str,
        now_ms: i64,
    ) -> Option<ProspectiveSlot> {
        self.observe_room_message_with_learning(room_id, text, now_ms, true)
    }

    pub fn observe_room_message_with_learning(
        &mut self,
        room_id: &str,
        text: &str,
        now_ms: i64,
        training_allowed: bool,
    ) -> Option<ProspectiveSlot> {
        let trimmed = text.trim();
        if trimmed.chars().count() < 6 {
            return None;
        }
        self.total_observations = self.total_observations.saturating_add(1);

        // 1. 检查是否是对既有待回访事件的自然回报（在线自监督校准真实回访时长！）
        let mut calibrated: Option<(String, i64, f64, f64)> = None;
        if let Some(slots) = self.room_slots.get_mut(room_id) {
            for slot in slots.iter_mut() {
                if slot.followed_up {
                    continue;
                }
                let elapsed_h = ((now_ms - slot.created_at_ms).max(0) as f64) / 3_600_000.0;
                if elapsed_h < 0.30 {
                    continue;
                }
                let (sim, _) = memory_retrieval_similarity(trimmed, &slot.summary);
                if sim >= 0.44 {
                    slot.followed_up = true;
                    slot.followed_up_at_ms = Some(now_ms);
                    if !training_allowed || !slot.training_allowed {
                        break;
                    }
                    calibrated = Some((
                        slot.summary.clone(),
                        slot.created_at_ms,
                        elapsed_h.clamp(0.5, 180.0).ln(),
                        slot.emotional_stakes,
                    ));
                    break;
                }
            }
        }
        if let Some((orig_text, orig_ms, true_log_h, stakes)) = calibrated {
            let sample = ProspectiveTrainingSample {
                text: orig_text,
                at_ms: orig_ms,
                is_future: 1.0,
                target_log_hours: true_log_h,
                target_stakes: stakes,
            };
            self.train_epoch(std::slice::from_ref(&sample), 0.015, 1e-4);
            if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
                self.online_samples.remove(0);
            }
            self.online_samples.push(sample);
            self.total_online_calibrations = self.total_online_calibrations.saturating_add(1);
        }

        // 2. 预测是否埋入新的未来待回访事件
        let pred = self.predict(trimmed, now_ms);
        if pred.future_prob < 0.62 {
            return None;
        }
        let slots = self.room_slots.entry(room_id.to_string()).or_default();
        // 同房间高相似未来事件原地更新（如“周三去重庆”改口“周五去重庆”）
        if let Some(existing) = slots
            .iter_mut()
            .find(|s| !s.followed_up && memory_retrieval_similarity(trimmed, &s.summary).0 >= 0.56)
        {
            existing.summary = trimmed.chars().take(120).collect();
            existing.created_at_ms = now_ms;
            existing.mu_log_hours = pred.mu_log_hours;
            existing.training_allowed &= training_allowed;
            existing.sigma_log_hours = pred.sigma_log_hours;
            existing.emotional_stakes = existing.emotional_stakes.max(pred.emotional_stakes);
            return Some(existing.clone());
        }

        let slot = ProspectiveSlot {
            training_allowed,
            id: format!("prosp-{now_ms}-{}", slots.len() + 1),
            room_id: room_id.to_string(),
            summary: trimmed.chars().take(120).collect(),
            created_at_ms: now_ms,
            mu_log_hours: pred.mu_log_hours,
            sigma_log_hours: pred.sigma_log_hours,
            emotional_stakes: pred.emotional_stakes,
            followed_up: false,
            followed_up_at_ms: None,
        };
        if slots.len() >= MAX_SLOTS_PER_ROOM {
            if let Some(done_idx) = slots.iter().position(|s| s.followed_up) {
                slots.remove(done_idx);
            } else {
                slots.remove(0);
            }
        }
        slots.push(slot.clone());
        self.total_slots_created = self.total_slots_created.saturating_add(1);
        Some(slot)
    }

    /// 统计当前全系统挂起待回访的前瞻槽位总数。
    pub fn active_slot_count(&self) -> usize {
        self.room_slots
            .values()
            .flat_map(|v| v.iter())
            .filter(|s| !s.followed_up)
            .count()
    }

    /// 清理指定房间的全部前瞻记忆槽位。
    pub fn purge_room(&mut self, room_id: &str) -> usize {
        self.room_slots
            .remove(room_id)
            .map(|v| v.len())
            .unwrap_or(0)
    }

    /// 为 `#20 DMN` 交叉注意力收集当前房间进入高斯时间脉冲激活区的前瞻记忆火花。
    pub fn active_sparks_for_room(&self, room_id: &str, now_ms: i64) -> Vec<MemorySparkCandidate> {
        let Some(slots) = self.room_slots.get(room_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for slot in slots {
            let act = slot.pulse_activation(now_ms);
            if act >= 0.28 {
                let age_hours = ((now_ms - slot.created_at_ms).max(0) as f64) / 3_600_000.0;
                let freshness = (-age_hours / 96.0).exp().clamp(0.15, 1.0);
                out.push(MemorySparkCandidate {
                    key_tag: format!("prospective:{}", slot.id),
                    source_kind: "prospective_intent".into(),
                    text: format!(
                        "之前对方提到过即将发生的事（该关心进展了）：{}",
                        slot.summary
                    ),
                    salience: (0.72 + 0.55 * act).clamp(0.5, 1.0),
                    freshness,
                    emotional_intensity: (0.45 + 0.48 * slot.emotional_stakes).clamp(0.3, 1.0),
                    unfinished_thread: true,
                    is_user_post: false,
                    novelty: (0.55 + 0.42 * act).clamp(0.3, 1.0),
                });
            }
        }
        out
    }

    /// 标记已通过 DMN 主动追问过的前瞻槽位，防止重复追问。
    pub fn mark_followed_up(&mut self, room_id: &str, key_tag: &str, now_ms: i64) {
        let Some(slot_id) = key_tag.strip_prefix("prospective:") else {
            return;
        };
        if let Some(slots) = self.room_slots.get_mut(room_id)
            && let Some(s) = slots.iter_mut().find(|s| s.id == slot_id)
        {
            s.followed_up = true;
            s.followed_up_at_ms = Some(now_ms);
        }
    }

    /// 精确计算单个训练样本的损失与全参数解析梯度（含 `TransformerEncoderBlock` 端到端反传，支持有限差分校验）。
    pub fn loss_and_grads(
        &self,
        sample: &ProspectiveTrainingSample,
    ) -> (
        f64,
        TransformerBlockGrads,
        Vec<f64>,
        Vec<f64>,
        Vec<f64>,
        Vec<f64>,
    ) {
        let toks = encode_token_seq(&sample.text);
        let tf_cache = self
            .token_encoder
            .forward_with_cache(&toks, true, false, false);
        let aux = extract_prospective_aux(&sample.text, sample.at_ms);
        let mut x = [0.0_f64; PROSPECTIVE_IN_DIM];
        x[..ATTN_D_MODEL].copy_from_slice(&tf_cache.pooled);
        x[ATTN_D_MODEL..].copy_from_slice(&aux);

        let (pre, h, out) = self.forward_from_input(&x);
        let p_fut = sigmoid(out[0]);
        let y_fut = sample.is_future.clamp(0.0, 1.0);
        let loss_fut = -(y_fut * (p_fut + 1e-9).ln() + (1.0 - y_fut) * (1.0 - p_fut + 1e-9).ln());

        let mut dout = [0.0_f64; PROSPECTIVE_OUT_DIM];
        dout[0] = p_fut - y_fut;

        let mut loss_nll = 0.0;
        let mut loss_stake = 0.0;
        if y_fut > 0.5 {
            // 高斯对数时长负对数似然（异方差回归，自动学习每类事件的时间不确定度 sigma）
            let mu = out[1];
            let sigma = softplus(out[2]) + 0.25;
            let diff = mu - sample.target_log_hours;
            let inv_var = 1.0 / (sigma * sigma);
            loss_nll = 0.5 * (diff * diff * inv_var + 2.0 * sigma.ln()) * 0.35;
            dout[1] = 0.35 * diff * inv_var;
            let dloss_dsigma = 0.35 * (1.0 / sigma - diff * diff / (sigma * sigma * sigma));
            dout[2] = dloss_dsigma * sigmoid(out[2]);

            let p_stake = sigmoid(out[3]);
            let ys = sample.target_stakes.clamp(0.0, 1.0);
            loss_stake =
                0.45 * -(ys * (p_stake + 1e-9).ln() + (1.0 - ys) * (1.0 - p_stake + 1e-9).ln());
            dout[3] = 0.45 * (p_stake - ys);
        }

        let loss = loss_fut + loss_nll + loss_stake;

        let mut gw2 = vec![0.0; self.w2.len()];
        let mut gb2 = vec![0.0; PROSPECTIVE_OUT_DIM];
        let mut dh = [0.0_f64; PROSPECTIVE_HIDDEN];
        for k in 0..PROSPECTIVE_OUT_DIM {
            gb2[k] = dout[k];
            let row = k * PROSPECTIVE_HIDDEN;
            for r in 0..PROSPECTIVE_HIDDEN {
                gw2[row + r] = dout[k] * h[r];
                dh[r] += dout[k] * self.w2[row + r];
            }
        }

        let mut gw1 = vec![0.0; self.w1.len()];
        let mut gb1 = vec![0.0; PROSPECTIVE_HIDDEN];
        let mut dx_pool = [0.0_f64; ATTN_D_MODEL];
        for r in 0..PROSPECTIVE_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            gb1[r] = dpre;
            let row = r * PROSPECTIVE_IN_DIM;
            for c in 0..PROSPECTIVE_IN_DIM {
                gw1[row + c] = dpre * x[c];
                if c < ATTN_D_MODEL {
                    dx_pool[c] += dpre * self.w1[row + c];
                }
            }
        }

        let mut tf_grads = TransformerBlockGrads::zeros();
        self.token_encoder
            .backward_from_pooled_grad(&tf_cache, &dx_pool, &mut tf_grads);

        (loss, tf_grads, gw1, gb1, gw2, gb2)
    }

    pub fn eval_loss(&self, samples: &[ProspectiveTrainingSample]) -> f64 {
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
        samples: &[ProspectiveTrainingSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc_tf = TransformerBlockGrads::zeros();
        let mut acc_w1 = vec![0.0; self.w1.len()];
        let mut acc_b1 = vec![0.0; self.b1.len()];
        let mut acc_w2 = vec![0.0; self.w2.len()];
        let mut acc_b2 = vec![0.0; self.b2.len()];

        for s in samples {
            let (l, gtf, gw1, gb1, gw2, gb2) = self.loss_and_grads(s);
            total_loss += l;
            acc_tf.add_assign(&gtf);
            for (a, b) in acc_w1.iter_mut().zip(&gw1) {
                *a += *b;
            }
            for (a, b) in acc_b1.iter_mut().zip(&gb1) {
                *a += *b;
            }
            for (a, b) in acc_w2.iter_mut().zip(&gw2) {
                *a += *b;
            }
            for (a, b) in acc_b2.iter_mut().zip(&gb2) {
                *a += *b;
            }
        }

        let inv_n = 1.0 / (samples.len() as f64);
        acc_tf.scale(inv_n);
        self.token_encoder
            .apply_grads(&acc_tf, lr * 0.25, weight_decay * 3.0);

        let update = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                let grad = (gi * inv_n).clamp(-4.0, 4.0);
                *wi = *wi * (1.0 - lr * wd) - lr * grad;
            }
        };
        update(&mut self.w1, &acc_w1, weight_decay);
        update(&mut self.b1, &acc_b1, 0.0);
        update(&mut self.w2, &acc_w2, weight_decay);
        update(&mut self.b2, &acc_b2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total_loss * inv_n
    }
}

pub fn bootstrap_prospective_dataset() -> Vec<ProspectiveTrainingSample> {
    let base_ms: i64 = 1_797_680_000_000;
    let items: &[(&str, f64, f64, f64)] = &[
        // (text, is_future, target_hours, target_stakes)
        ("一会儿吃颗退烧药躺会儿，头好晕", 1.0, 2.5, 0.90),
        ("待会儿下午三点要技术面试，手心全是汗", 1.0, 3.0, 0.92),
        ("今晚要加班上线新版本，希望别出事故", 1.0, 6.0, 0.85),
        ("等雨停了打算去公园跑五公里", 1.0, 3.0, 0.55),
        ("明天上午有个大汇报，好紧张啊", 1.0, 20.0, 0.92),
        ("明天要去医院复查一下胃镜结果", 1.0, 22.0, 0.94),
        ("明早八点赶高铁去深圳出差", 1.0, 18.0, 0.78),
        ("明天考科目三，祝我一把过", 1.0, 20.0, 0.88),
        ("明天要和客户谈合作签合同有点忐忑", 1.0, 20.0, 0.88),
        (
            "下周五要去重庆出差两天，顺便去吃老甘家的小龙虾",
            1.0,
            96.0,
            0.80,
        ),
        ("下周三毕业答辩，PPT 还没改完", 1.0, 72.0, 0.95),
        ("这周末打算回家看外婆，顺便带点水果", 1.0, 60.0, 0.76),
        ("过几天准备搬新家到西湖边", 1.0, 72.0, 0.82),
        // 非前瞻事件（过去已发生 / 静态背景 / 纯提问 / 当下聊天指令 / 天气水话）
        ("昨天看了一部老电影挺感人的", 0.0, 1.0, 0.1),
        ("我最近收养了一只叫糯米团的三花猫", 0.0, 1.0, 0.1),
        ("我对芒果严重过敏一点不能吃", 0.0, 1.0, 0.1),
        ("刚才不小心把水杯碰倒了幸好没洒键盘上", 0.0, 1.0, 0.1),
        ("今天下午外面云层好厚啊", 0.0, 1.0, 0.1),
        ("我刚泡了一杯乌龙茶还挺香的", 0.0, 1.0, 0.1),
        ("你平时晚上一般几点睡呀", 0.0, 1.0, 0.1),
        ("你觉得蓝色和绿色哪个更耐看呀", 0.0, 1.0, 0.1),
        ("我养的那只猫叫什么名字来着？", 0.0, 1.0, 0.1),
        ("刚刚整理了下书桌舒服多了", 0.0, 1.0, 0.1),
        ("以前一直在成都高新区上班", 0.0, 1.0, 0.1),
        ("楼下便利店新出的饭团还挺好吃的", 0.0, 1.0, 0.1),
        ("给我讲四句今晚的天气或者随便聊聊吧", 0.0, 1.0, 0.1),
    ];
    items
        .iter()
        .enumerate()
        .map(|(i, &(txt, fut, hours, stakes))| {
            // 正负样本覆盖相同昼夜时段，防止网络学到“按时钟小时数偷懒判正负”的伪相关
            let hour_slot = ((i % 13) as i64) * 2;
            ProspectiveTrainingSample {
                text: txt.to_string(),
                at_ms: base_ms + hour_slot * 3_600_000,
                is_future: fut,
                target_log_hours: hours.max(0.5).ln(),
                target_stakes: stakes,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prospective_analytical_gradients_match_finite_differences() {
        let net = NeuralProspectiveIntentNet::init_seeded(42);
        assert_eq!(net.param_count(), PROSPECTIVE_NET_PARAM_COUNT);
        let sample = ProspectiveTrainingSample {
            text: "明天上午有个大汇报好紧张".into(),
            at_ms: 1_797_680_000_000,
            is_future: 1.0,
            target_log_hours: 20.0_f64.ln(),
            target_stakes: 0.9,
        };
        let (_, gtf, gw1, gb1, gw2, gb2) = net.loss_and_grads(&sample);
        let eps = 1e-5;

        // 校验 MLP w1/w2/b2 及 TransformerEncoderBlock w_q/w_ff2 解析梯度
        for idx in [0usize, 17, 250, gw1.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (gw1[idx] - num).abs() < 1e-5,
                "w1[{idx}] mismatch: analytic={} num={num}",
                gw1[idx]
            );
        }
        for idx in [0usize, 15, gw2.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (gw2[idx] - num).abs() < 1e-5,
                "w2[{idx}] mismatch: analytic={} num={num}",
                gw2[idx]
            );
        }
        for idx in [0usize, 1, 2, 3] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.b2[idx] += eps;
            m.b2[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!((gb2[idx] - num).abs() < 1e-5);
        }
        for idx in [0usize, 9, 31] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.b1[idx] += eps;
            m.b1[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!((gb1[idx] - num).abs() < 1e-5);
        }
        for idx in [0usize, 42, 120] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.token_encoder.w_q[idx] += eps;
            m.token_encoder.w_q[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (gtf.w_q[idx] - num).abs() < 1e-5,
                "tf.w_q[{idx}] mismatch: analytic={} num={num}",
                gtf.w_q[idx]
            );
        }
    }

    #[test]
    fn prospective_separates_future_events_orders_horizons_and_fires_time_pulse() {
        let mut net = NeuralProspectiveIntentNet::bootstrapped(2026_1221);
        let t0: i64 = 1_797_680_000_000;

        let p_soon = net.predict("一会儿吃颗退烧药躺会儿，头好晕", t0);
        let p_tmr = net.predict("明天上午有个大汇报好紧张", t0);
        let p_unseen = net.predict("我明天有个重要签约好紧张", t0);
        let p_week = net.predict("下周五要去重庆出差两天，顺便去吃老甘家的小龙虾", t0);
        let p_flat = net.predict("今天下午外面云层好厚啊", t0);
        let p_past = net.predict("昨天看了一部老电影挺感人的", t0);
        let p_cmd = net.predict("连发四句话聊聊今晚的天气吧", t0);

        assert!(p_soon.future_prob > 0.65, "soon={p_soon:?}");
        assert!(p_tmr.future_prob > 0.70, "tmr={p_tmr:?}");
        assert!(p_unseen.future_prob > 0.65, "unseen={p_unseen:?}");
        assert!(p_week.future_prob > 0.70, "week={p_week:?}");
        assert!(p_flat.future_prob < 0.35, "flat={p_flat:?}");
        assert!(p_past.future_prob < 0.35, "past={p_past:?}");
        assert!(p_cmd.future_prob < 0.35, "cmd={p_cmd:?}");
        assert!(
            p_soon.predicted_horizon_hours < p_tmr.predicted_horizon_hours
                && p_tmr.predicted_horizon_hours < p_week.predicted_horizon_hours,
            "expected monotonic horizon ordering: soon={} tmr={} week={}",
            p_soon.predicted_horizon_hours,
            p_tmr.predicted_horizon_hours,
            p_week.predicted_horizon_hours
        );

        // 挂载前瞻槽位：刚说完 5 分钟激活为 0；到了预期回访窗口触发高斯脉冲火花！
        let slot = net
            .observe_room_message("room:test:1", "明天上午有个大汇报好紧张", t0)
            .expect("should register prospective slot");
        assert!(
            net.active_sparks_for_room("room:test:1", t0 + 5 * 60_000)
                .is_empty()
        );
        let peak_ms = t0 + (slot.mu_log_hours.exp() * 3_600_000.0) as i64;
        let sparks = net.active_sparks_for_room("room:test:1", peak_ms);
        assert_eq!(sparks.len(), 1);
        assert!(sparks[0].text.contains("大汇报"));
    }
}
