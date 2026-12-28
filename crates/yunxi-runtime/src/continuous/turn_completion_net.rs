// SPDX-License-Identifier: GPL-3.0-only
//! 第 14 个纯 Rust 神经网络：语义话轮完结预测网（`NeuralTurnCompletionNet`）。
//!
//! 脑科学与对话系统对齐：
//! - **VAP（Voice Activity Projection, Ekstedt & Skantze）与 Semantic EOU（End-of-Utterance）**：
//!   不写死「字数 ≤ 5 就等 1.6 秒」的机械规则，而是用轻量神经网络联合输入：
//!   1. `0..16`：`potion-multilingual-128M` 50 万词表多语言语义向量（当前气泡 + 合并未读窗）；
//!   2. `16..24`：8 维连续时间/节奏动力学（句间时间差、同人连发条数、平滑长度、句末标点与停顿信号、
//!      以及**该发言人个性化的历史连发间隔 EMA 与连发习惯概率**）。
//! - **零人工标注在线自监督**：
//!   - 如果预测完结并等待期间，同一发言人紧接着又补发了下一句 → 自动生成 `y_complete = 0.0` 与
//!     真实间隔目标 `y_wait`，立即在线反向传播更新权重并更新该用户的打字节奏 EMA；
//!   - 如果等待期满对方确实没再发 → 自动生成 `y_complete = 1.0` 正样本并沉淀进回放缓冲，
//!     供夜间 `SleepConsolidation` 验证门禁巩固！

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

use super::attention_core::{
    ATTN_D_MODEL, TRANSFORMER_BLOCK_PARAM_COUNT, TransformerBlockGrads, TransformerEncoderBlock,
    continuous_time_encoding,
};
use super::hopfield_memory::text_to_semantic_16;

pub const TURN_EOU_IN_DIM: usize = 24;
pub const TURN_EOU_HIDDEN: usize = 36;
pub const TURN_EOU_OUT_DIM: usize = 2;
pub const TURN_EOU_MLP_PARAM_COUNT: usize = TURN_EOU_IN_DIM * TURN_EOU_HIDDEN
    + TURN_EOU_HIDDEN
    + TURN_EOU_HIDDEN * TURN_EOU_OUT_DIM
    + TURN_EOU_OUT_DIM;
pub const TURN_EOU_PARAM_COUNT: usize = TURN_EOU_MLP_PARAM_COUNT + TRANSFORMER_BLOCK_PARAM_COUNT;
pub const TURN_EOU_SCHEMA_VERSION: u32 = 2;

pub const MIN_WAIT_MS: f64 = 380.0;
pub const MAX_WAIT_MS: f64 = 3_200.0;
const BURST_CONTINUATION_WINDOW_MS: i64 = 4_800;
const MAX_BURST_CHUNKS: usize = 8;
const MAX_REPLAY_SAMPLES: usize = 512;
const MAX_SPEAKER_PROFILES: usize = 256;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnCompletionSample {
    #[serde(default)]
    pub source_profile: Option<String>,
    pub feat: [f64; TURN_EOU_IN_DIM],
    pub y_complete: f64,
    pub y_wait_norm: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingTurnPrediction {
    pub feat: [f64; TURN_EOU_IN_DIM],
    pub predicted_at_ms: i64,
    pub predicted_wait_ms: u64,
}

/// 每个发言人的个性化打字节奏在线画像（EMA + 有序连发碎句轨迹，供因果自注意力 Transformer 逐片回看）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeakerRhythmProfile {
    pub burst_gap_ema_ms: f64,
    pub burst_prob_ema: f64,
    pub last_msg_at_ms: i64,
    pub observations: u64,
    #[serde(default)]
    pub pending: Option<PendingTurnPrediction>,
    #[serde(default)]
    pub burst_chunks: VecDeque<(String, i64)>,
}

impl Default for SpeakerRhythmProfile {
    fn default() -> Self {
        Self {
            burst_gap_ema_ms: 950.0,
            burst_prob_ema: 0.35,
            last_msg_at_ms: 0,
            observations: 0,
            pending: None,
            burst_chunks: VecDeque::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnCompletionPrediction {
    /// 语义+节奏联合预测的「对方已经说完」概率（`0.0..=1.0`）。
    pub p_complete: f64,
    /// 神经网络连续输出的自适应等待时长（`380..=3200 ms`）。
    pub predicted_wait_ms: u64,
    /// 是否预测对方还在打下一句。
    pub likely_continuing: bool,
    /// 本次是否触发了自监督在线纠偏更新（上一句刚被同一发言人的新句打断）。
    pub online_updated: bool,
}

/// 原始预测留给诊断和自监督。排期与时间线使用本次输入的同一份决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct TurnPacing {
    pub complete_direct_message: bool,
    pub wait_ms: u64,
    pub eou_incomplete: bool,
}

impl TurnCompletionPrediction {
    pub fn pacing(
        &self,
        text: &str,
        direct_message: bool,
        same_speaker_streak: usize,
    ) -> TurnPacing {
        // 预留约 100 ms 供唤醒和领工。网络本来更快时，不人为拖慢。
        const COMPLETE_DM_WAIT_MS: u64 = 700;
        let complete = direct_message && same_speaker_streak == 1 && clear_request_end(text);
        TurnPacing {
            complete_direct_message: complete,
            wait_ms: if complete {
                self.predicted_wait_ms.min(COMPLETE_DM_WAIT_MS)
            } else {
                self.predicted_wait_ms
            },
            eou_incomplete: !complete && self.p_complete < 0.45,
        }
    }
}

fn utterance_body(text: &str) -> &str {
    text.trim()
        .trim_end_matches(['。', '.', '！', '!', '？', '?', '~', '～'])
        .trim_end()
}

fn last_clause(body: &str) -> &str {
    body.rsplit(['，', ',', '。', '！', '!', '？', '?', '；', ';', '\n'])
        .next()
        .unwrap_or_default()
        .trim()
}

const PAUSE_CUES: &[&str] = &[
    "还没说完",
    "没打完",
    "没发完",
    "先别回",
    "先别答",
    "等我一下",
    "先听我说完",
    "等我说完",
    "下条再说",
];

fn unfinished_clause(last: &str) -> bool {
    matches!(
        last,
        "我想说"
            | "我想问"
            | "我想问一下"
            | "我想说的是"
            | "至于"
            | "我还想"
            | "我觉得"
            | "如果"
            | "假如"
            | "因为"
    )
}

/// 放弃快速排期只需弱信号。继续等下一条需要明确的半句或独立的暂停请求，
/// 转述里的“等我一下”和“然后呢？”这类追问不能因此被吞掉。
pub(super) fn holds_floor(text: &str) -> bool {
    let last = last_clause(utterance_body(text));
    let stem = wait_stem(last);
    let request = ["请你", "麻烦你", "可以", "你", "我", "请", "先"]
        .iter()
        .find_map(|p| stem.strip_prefix(p))
        .unwrap_or(stem);
    PAUSE_CUES.contains(&stem)
        || PAUSE_CUES.contains(&request)
        || WAIT_REQUESTS.contains(&stem)
        || WAIT_REQUESTS.contains(&request)
        || (!text.trim_end().ends_with(['?', '？']) && unfinished_clause(last))
}

/// 只认明确结束的问句和带宾语的请求。转述、半句话和邀请对方等候时交还原模型。
fn clear_request_end(text: &str) -> bool {
    use super::scheduler::SemanticRuleGlance;
    let text = text.trim();
    let body = utterance_body(text);
    let last = last_clause(body);
    if last.is_empty()
        || SemanticRuleGlance::looks_dangling(text)
        || SemanticRuleGlance::looks_dangling(body)
        || super::social_perception_net::explicit_stop_request(text)
        || PAUSE_CUES.iter().any(|s| body.contains(s))
        || unfinished_clause(last)
        || last == "然后呢"
        || asks_to_wait(last)
    {
        return false;
    }
    // 将回答格式与真正的提问分别检查。不能把“请只说物品和”当成独立的完整命令。
    if let Some((question, tail)) = body.rsplit_once(['?', '？'])
        && let Some(complete) = answer_format_end(tail.trim())
    {
        let question = question.trim();
        return complete
            && !question.is_empty()
            && !SemanticRuleGlance::looks_dangling(question)
            && !asks_to_wait(question)
            && !super::social_perception_net::explicit_stop_request(question);
    }
    if text.ends_with(['?', '？'])
        || (last.ends_with('吗') && last != "吗")
        || [
            "这是什么",
            "那是什么",
            "这是哪",
            "那是哪",
            "现在几点",
            "你觉得呢",
            "你怎么看",
        ]
        .iter()
        .any(|p| last.starts_with(p))
    {
        return true;
    }
    complete_imperative(last)
}

fn strip_polite_prefix(s: &str) -> Option<&str> {
    ["麻烦你", "请你", "请"]
        .iter()
        .find_map(|p| s.strip_prefix(p))
}

// None 表示不是回答格式，仍走普通请求判断。Some(false) 表示格式本身还没说完。
fn answer_format_end(tail: &str) -> Option<bool> {
    let t = strip_polite_prefix(tail)
        .map(|s| s.trim_start_matches(['，', ',', ' ']))
        .unwrap_or(tail);
    let closed = ["就好", "即可", "就行"]
        .iter()
        .find_map(|end| t.strip_suffix(end));
    let body = closed.unwrap_or(t).trim_end();
    if let Some(fields) = ["只说", "只答", "只回答", "仅说"]
        .iter()
        .find_map(|p| body.strip_prefix(p))
    {
        // 只接受短字段或字段列表，分隔符后必须还有内容。
        return Some(
            fields.chars().count() <= 24
                && fields
                    .split(['和', '与', '、', '及'])
                    .map(str::trim)
                    .all(|field| {
                        (1..=10).contains(&field.chars().count())
                            && field.chars().all(char::is_alphanumeric)
                            && !field.ends_with([
                                '的', '把', '或', '还', '要', '再', '在', '先', '第', '给', '跟',
                                '去',
                            ])
                            && ![
                                "或者", "关于", "一个", "一下", "那个", "这个", "还有", "然后",
                                "比如", "因为", "如果",
                            ]
                            .iter()
                            .any(|end| field.ends_with(end))
                    }),
        );
    }
    let instruction = ["用一句话", "一句话", "简单", "简短", "直接"]
        .iter()
        .find_map(|p| body.strip_prefix(p))?
        .trim_start();
    Some(
        matches!(
            instruction,
            "回答" | "概括" | "说明" | "回复" | "说" | "说一下"
        ) || (closed.is_some() && instruction.is_empty()),
    )
}

const WAIT_REQUESTS: &[&str] = &[
    "等一下",
    "等等",
    "等会儿",
    "等一会",
    "稍候",
    "稍候片刻",
    "稍等",
    "等我发完",
    "等我讲完",
    "听我讲完",
    "让我讲完",
    "让我说完",
    "让我把话说完",
    "别急着回答",
    "先别说话",
];

fn wait_stem(last: &str) -> &str {
    let stem = last.trim_end_matches(['吗', '么', '吧', '呢', '呀', '啊']);
    let stem = ["好不好", "行不行", "可以", "好", "行"]
        .iter()
        .find_map(|part| stem.strip_suffix(part))
        .unwrap_or(stem);
    ["再回答", "再回复", "再答", "再回"]
        .iter()
        .find_map(|part| stem.strip_suffix(part))
        .unwrap_or(stem)
}

// 问号也可能是在争取继续说话的时间。只剥掉句尾语气词，避免把
// “怎么让程序等一下再执行？”之类询问等待方法的完整问题一起挡住。
fn asks_to_wait(last: &str) -> bool {
    let stem = wait_stem(last);
    if WAIT_REQUESTS.iter().any(|p| stem.ends_with(p)) {
        return true;
    }
    stem.split_once('问').is_some_and(|(_, rest)| {
        let rest = rest.strip_prefix('你').unwrap_or(rest);
        let rest = rest.strip_prefix('一').unwrap_or(rest);
        matches!(rest, "个问题" | "个小问题" | "点事" | "件事")
    })
}

fn complete_imperative(last: &str) -> bool {
    // 允许组合的礼貌前缀，如“请帮我…”。只剩动词或未补全的宾语时仍等待。
    let polite = strip_polite_prefix(last);
    let action = polite.unwrap_or(last).trim_start();
    let directed = ["帮我", "帮忙", "给我", "替我", "用一句话"]
        .iter()
        .find_map(|p| action.strip_prefix(p));
    if polite.is_none()
        && directed.is_none()
        && !["告诉我", "解释一下", "查一下", "说说", "讲个", "翻译一下"]
            .iter()
            .any(|p| action.starts_with(p))
    {
        return false;
    }
    let request = directed
        .unwrap_or(action)
        .trim()
        .trim_end_matches(['吧', '呀', '啊', '哦'])
        .trim_end();
    let request = request.strip_suffix("一下").unwrap_or(request);
    // 有明确动作和单字宾语的短命令也可以完整。重叠词和“查下”仍然等待。
    let mut chars = request.chars();
    if let (Some(verb @ ('开' | '关' | '查' | '读' | '看' | '听' | '背')), Some(noun), None) =
        (chars.next(), chars.next(), chars.next())
    {
        return verb != noun && !matches!(noun, '个' | '下' | '一' | '看' | '的' | '着');
    }
    if request.chars().count() < 3
        || request == "告诉我"
        || request.ends_with(['把', '和'])
        || ["或者", "一条", "一个", "关于", "的那个"]
            .iter()
            .any(|s| request.ends_with(s))
    {
        return false;
    }
    // “把刚刚的”缺少宾语，“解释为什么天是蓝色的”已有完整谓语。
    !request.ends_with('的')
        || request
            .rsplit_once('是')
            .is_some_and(|(_, tail)| tail != "的")
}

fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x.clamp(-24.0, 24.0)).exp())
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

fn wait_ms_to_norm(ms: f64) -> f64 {
    ((ms - MIN_WAIT_MS) / (MAX_WAIT_MS - MIN_WAIT_MS)).clamp(0.0, 1.0)
}

fn norm_to_wait_ms(norm: f64) -> u64 {
    (MIN_WAIT_MS + norm.clamp(0.0, 1.0) * (MAX_WAIT_MS - MIN_WAIT_MS)).round() as u64
}

/// 提取 24 维连续语义+节奏特征（`0..16` 来自 `potion-multilingual-128M` 语义嵌入，`16..24` 为连续节奏动力学）。
pub fn extract_turn_eou_features(
    latest_text: &str,
    merged_text: &str,
    inter_msg_dt_ms: Option<i64>,
    same_speaker_streak: usize,
    profile: &SpeakerRhythmProfile,
) -> [f64; TURN_EOU_IN_DIM] {
    let trimmed = latest_text.trim();
    let merged = merged_text.trim();
    let sem_latest = text_to_semantic_16(trimmed);
    let sem_merged = text_to_semantic_16(merged);

    let mut x = [0.0_f64; TURN_EOU_IN_DIM];
    for i in 0..16 {
        x[i] = 0.72 * f64::from(sem_latest[i]) + 0.28 * f64::from(sem_merged[i]);
    }

    let dt_norm = match inter_msg_dt_ms {
        Some(dt) if dt >= 0 => (dt as f64 / 3_000.0).clamp(0.0, 1.0),
        _ => 1.0,
    };
    let streak_norm = (same_speaker_streak.saturating_sub(1) as f64 / 4.0).clamp(0.0, 1.0);
    let latest_chars = trimmed.chars().count() as f64;
    let merged_chars = merged.chars().count() as f64;
    let latest_len_norm = (latest_chars.ln_1p() / 3.5).clamp(0.0, 1.0);
    let merged_len_norm = (merged_chars.ln_1p() / 4.0).clamp(0.0, 1.0);

    let has_terminal_punct = if trimmed.ends_with('?')
        || trimmed.ends_with('？')
        || trimmed.ends_with('!')
        || trimmed.ends_with('！')
        || trimmed.ends_with('。')
    {
        1.0
    } else {
        0.0
    };
    let has_suspension = if trimmed.ends_with('…')
        || trimmed.ends_with("...")
        || trimmed.ends_with("——")
        || trimmed.ends_with('，')
        || trimmed.ends_with(',')
        || trimmed.ends_with('、')
    {
        1.0
    } else {
        0.0
    };

    x[16] = dt_norm;
    x[17] = streak_norm;
    x[18] = latest_len_norm;
    x[19] = merged_len_norm;
    x[20] = has_terminal_punct;
    x[21] = has_suspension;
    x[22] = wait_ms_to_norm(profile.burst_gap_ema_ms);
    x[23] = profile.burst_prob_ema.clamp(0.0, 1.0);
    x
}

/// 把有序连发碎句序列 `[(chunk_text, at_ms)]` 编码为带连续 Δt 正弦时间编码的 16 维序列张量。
pub fn encode_burst_sequence_tokens(chunks: &[(String, i64)]) -> Vec<[f64; ATTN_D_MODEL]> {
    if chunks.is_empty() {
        return vec![[0.0_f64; ATTN_D_MODEL]];
    }
    chunks
        .iter()
        .enumerate()
        .map(|(i, (txt, ts))| {
            let sem = text_to_semantic_16(txt.trim());
            let dt_sec = if i == 0 {
                0.0
            } else {
                ((*ts - chunks[i - 1].1).max(0) as f64) / 1_000.0
            };
            let te = continuous_time_encoding(dt_sec);
            let mut v = [0.0_f64; ATTN_D_MODEL];
            for d in 0..ATTN_D_MODEL {
                v[d] = f64::from(sem[d]) + 0.25 * te[d];
            }
            v
        })
        .collect()
}

fn blend_causal_burst_feat(
    base: &[f64; TURN_EOU_IN_DIM],
    h_causal: &[f64; ATTN_D_MODEL],
) -> [f64; TURN_EOU_IN_DIM] {
    let mut out = *base;
    for d in 0..ATTN_D_MODEL {
        out[d] = 0.25 * h_causal[d] + 0.75 * base[d];
    }
    out
}

/// 3,150 参数纯 Rust 因果碎句 Transformer + 语义话轮完结预测网
///（4 头 Masked Multi-Head Self-Attention + Δt 正弦编码 2,176 参数 + 24 → 36 tanh → 2 sigmoid 974 参数）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NeuralTurnCompletionNet {
    #[serde(default)]
    pub burst_transformer: TransformerEncoderBlock,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub model_version: u64,
    pub total_predictions: u64,
    pub total_online_updates: u64,
    /// 记录引导训练时是否已加载静态多语言词向量，避免词向量切换导致语义空间错位。
    #[serde(default)]
    pub bootstrapped_with_static_embed: bool,
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub speaker_profiles: BTreeMap<String, SpeakerRhythmProfile>,
    #[serde(default)]
    pub replay_buffer: VecDeque<TurnCompletionSample>,
}

impl Default for NeuralTurnCompletionNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1219)
    }
}

impl NeuralTurnCompletionNet {
    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed.max(1);
        let scale1 = (2.0 / (TURN_EOU_IN_DIM + TURN_EOU_HIDDEN) as f64).sqrt();
        let scale2 = (2.0 / (TURN_EOU_HIDDEN + TURN_EOU_OUT_DIM) as f64).sqrt();
        let w1 = (0..TURN_EOU_IN_DIM * TURN_EOU_HIDDEN)
            .map(|_| next_rand_signed(&mut s) * scale1)
            .collect();
        let b1 = vec![0.0; TURN_EOU_HIDDEN];
        let w2 = (0..TURN_EOU_HIDDEN * TURN_EOU_OUT_DIM)
            .map(|_| next_rand_signed(&mut s) * scale2)
            .collect();
        let b2 = vec![0.0; TURN_EOU_OUT_DIM];
        Self {
            burst_transformer: TransformerEncoderBlock::init_seeded(seed.wrapping_add(59)),
            w1,
            b1,
            w2,
            b2,
            model_version: 0,
            total_predictions: 0,
            total_online_updates: 0,
            bootstrapped_with_static_embed: false,
            schema_version: TURN_EOU_SCHEMA_VERSION,
            speaker_profiles: BTreeMap::new(),
            replay_buffer: VecDeque::new(),
        }
    }

    pub fn param_count(&self) -> usize {
        self.burst_transformer.param_count()
            + self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
    }

    /// 用当前全局词向量（如已挂载的 `potion-multilingual-128M`）做冷启动语义话轮完结预训练。
    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        net.rebootstrap_with_current_embedder();
        net
    }

    /// 在静态多语言词向量加载后对齐语义空间（联合端到端训练因果碎句 Transformer + 下游预测头，保留说话人画像）。
    pub fn rebootstrap_with_current_embedder(&mut self) {
        let fresh = Self::init_seeded(2026_1219);
        self.burst_transformer = fresh.burst_transformer;
        self.w1 = fresh.w1;
        self.b1 = fresh.b1;
        self.w2 = fresh.w2;
        self.b2 = fresh.b2;

        let trajectories = synthetic_bootstrap_trajectories();
        // Phase 1: 端到端联合反向传播训练 Causal Burst Transformer + 预测头（18 轮）
        for epoch in 0..18 {
            let lr_tf = 0.016 * (1.0 - (epoch as f64) / 26.0);
            let lr_head = 0.08 * (1.0 - (epoch as f64) / 26.0);
            let mut tf_grads = TransformerBlockGrads::zeros();
            let mut acc = 0usize;
            for (toks, base_feat, yc, yw) in &trajectories {
                let cache = self
                    .burst_transformer
                    .forward_with_cache(toks, true, true, true);
                let feat = blend_causal_burst_feat(base_feat, &cache.pooled);
                let (_, dx16) = self.train_step_and_dx16(&feat, *yc, *yw, lr_head);
                let mut dz = [0.0_f64; ATTN_D_MODEL];
                for d in 0..ATTN_D_MODEL {
                    dz[d] = 0.25 * dx16[d];
                }
                self.burst_transformer
                    .backward_from_pooled_grad(&cache, &dz, &mut tf_grads);
                acc += 1;
                if acc >= 8 {
                    self.burst_transformer.apply_grads(&tf_grads, lr_tf, 2e-4);
                    tf_grads = TransformerBlockGrads::zeros();
                    acc = 0;
                }
            }
            if acc > 0 {
                self.burst_transformer.apply_grads(&tf_grads, lr_tf, 2e-4);
            }
        }

        // Phase 2: 缓存因果 Transformer 末态表示，精调预测头（65 轮）
        let dataset: Vec<TurnCompletionSample> = trajectories
            .iter()
            .map(|(toks, base_feat, yc, yw)| {
                let h = self.burst_transformer.encode_pooled(toks, true, true, true);
                TurnCompletionSample {
                    source_profile: None,
                    feat: blend_causal_burst_feat(base_feat, &h),
                    y_complete: *yc,
                    y_wait_norm: *yw,
                }
            })
            .collect();
        for epoch in 0..65 {
            let lr = 0.08 * (1.0 - (epoch as f64) / 95.0);
            for sample in &dataset {
                let _ = self.train_step(&sample.feat, sample.y_complete, sample.y_wait_norm, lr);
            }
        }
        // 若已有真实在线回放样本，再轻量回放巩固，不丢真实习惯
        let real_samples: Vec<_> = self.replay_buffer.iter().cloned().collect();
        for _ in 0..6 {
            for sample in &real_samples {
                let _ = self.train_step(&sample.feat, sample.y_complete, sample.y_wait_norm, 0.03);
            }
        }
        self.model_version = self.model_version.max(1);
        self.bootstrapped_with_static_embed =
            super::semantic_embed::semantic_engine_status().backend == "static_model2vec_mmap";
        self.schema_version = TURN_EOU_SCHEMA_VERSION;
    }

    pub fn forward(&self, x: &[f64; TURN_EOU_IN_DIM]) -> (f64, f64) {
        let mut h = [0.0_f64; TURN_EOU_HIDDEN];
        for (j, hj) in h.iter_mut().enumerate() {
            let mut sum = self.b1[j];
            let base = j * TURN_EOU_IN_DIM;
            for (i, &xi) in x.iter().enumerate() {
                sum += self.w1[base + i] * xi;
            }
            *hj = sum.tanh();
        }
        let mut out = [0.0_f64; TURN_EOU_OUT_DIM];
        for (k, ok) in out.iter_mut().enumerate() {
            let mut sum = self.b2[k];
            let base = k * TURN_EOU_HIDDEN;
            for (j, &hj) in h.iter().enumerate() {
                sum += self.w2[base + j] * hj;
            }
            *ok = sigmoid(sum);
        }
        (out[0], out[1])
    }

    /// 解析损失（BCE on `p_complete` + 0.8 * MSE on `wait_norm`）与精确反向传播梯度。
    pub fn loss_and_grads(
        &self,
        x: &[f64; TURN_EOU_IN_DIM],
        y_complete: f64,
        y_wait_norm: f64,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut h = [0.0_f64; TURN_EOU_HIDDEN];
        for (j, hj) in h.iter_mut().enumerate() {
            let mut sum = self.b1[j];
            let base = j * TURN_EOU_IN_DIM;
            for (i, &xi) in x.iter().enumerate() {
                sum += self.w1[base + i] * xi;
            }
            *hj = sum.tanh();
        }

        let mut z2 = [0.0_f64; TURN_EOU_OUT_DIM];
        let mut a2 = [0.0_f64; TURN_EOU_OUT_DIM];
        for k in 0..TURN_EOU_OUT_DIM {
            let mut sum = self.b2[k];
            let base = k * TURN_EOU_HIDDEN;
            for (j, &hj) in h.iter().enumerate() {
                sum += self.w2[base + j] * hj;
            }
            z2[k] = sum;
            a2[k] = sigmoid(sum);
        }

        let yc = y_complete.clamp(0.0, 1.0);
        let yw = y_wait_norm.clamp(0.0, 1.0);
        let p = a2[0].clamp(1e-7, 1.0 - 1e-7);
        let w = a2[1];

        let bce = -(yc * p.ln() + (1.0 - yc) * (1.0 - p).ln());
        let mse = 0.8 * 0.5 * (w - yw) * (w - yw);
        let loss = bce + mse;

        // dL/dz2
        let dz2_0 = a2[0] - yc;
        let dz2_1 = 0.8 * (w - yw) * w * (1.0 - w);
        let dz2 = [dz2_0, dz2_1];

        let mut gw2 = vec![0.0; self.w2.len()];
        let mut gb2 = vec![0.0; self.b2.len()];
        let mut dh = [0.0_f64; TURN_EOU_HIDDEN];

        for k in 0..TURN_EOU_OUT_DIM {
            gb2[k] = dz2[k];
            let base = k * TURN_EOU_HIDDEN;
            for j in 0..TURN_EOU_HIDDEN {
                gw2[base + j] = dz2[k] * h[j];
                dh[j] += dz2[k] * self.w2[base + j];
            }
        }

        let mut gw1 = vec![0.0; self.w1.len()];
        let mut gb1 = vec![0.0; self.b1.len()];
        for j in 0..TURN_EOU_HIDDEN {
            let dz1 = dh[j] * (1.0 - h[j] * h[j]);
            gb1[j] = dz1;
            let base = j * TURN_EOU_IN_DIM;
            for (i, &xi) in x.iter().enumerate() {
                gw1[base + i] = dz1 * xi;
            }
        }

        (loss, gw1, gb1, gw2, gb2)
    }

    pub fn train_step(
        &mut self,
        x: &[f64; TURN_EOU_IN_DIM],
        y_complete: f64,
        y_wait_norm: f64,
        lr: f64,
    ) -> f64 {
        let (loss, gw1, gb1, gw2, gb2) = self.loss_and_grads(x, y_complete, y_wait_norm);
        let wd = 1e-4;
        for (w, g) in self.w1.iter_mut().zip(&gw1) {
            *w -= lr * (g + wd * *w);
        }
        for (b, g) in self.b1.iter_mut().zip(&gb1) {
            *b -= lr * g;
        }
        for (w, g) in self.w2.iter_mut().zip(&gw2) {
            *w -= lr * (g + wd * *w);
        }
        for (b, g) in self.b2.iter_mut().zip(&gb2) {
            *b -= lr * g;
        }
        loss
    }

    fn train_step_and_dx16(
        &mut self,
        x: &[f64; TURN_EOU_IN_DIM],
        y_complete: f64,
        y_wait_norm: f64,
        lr: f64,
    ) -> (f64, [f64; ATTN_D_MODEL]) {
        let mut h = [0.0_f64; TURN_EOU_HIDDEN];
        for (j, hj) in h.iter_mut().enumerate() {
            let mut sum = self.b1[j];
            let base = j * TURN_EOU_IN_DIM;
            for (i, &xi) in x.iter().enumerate() {
                sum += self.w1[base + i] * xi;
            }
            *hj = sum.tanh();
        }
        let mut a2 = [0.0_f64; TURN_EOU_OUT_DIM];
        for (k, ak) in a2.iter_mut().enumerate() {
            let mut sum = self.b2[k];
            let base = k * TURN_EOU_HIDDEN;
            for (j, &hj) in h.iter().enumerate() {
                sum += self.w2[base + j] * hj;
            }
            *ak = sigmoid(sum);
        }
        let yc = y_complete.clamp(0.0, 1.0);
        let yw = y_wait_norm.clamp(0.0, 1.0);
        let p = a2[0].clamp(1e-7, 1.0 - 1e-7);
        let w = a2[1];
        let loss = -(yc * p.ln() + (1.0 - yc) * (1.0 - p).ln()) + 0.4 * (w - yw) * (w - yw);
        let dz2 = [a2[0] - yc, 0.8 * (w - yw) * w * (1.0 - w)];

        let mut gw2 = vec![0.0; self.w2.len()];
        let mut gb2 = vec![0.0; self.b2.len()];
        let mut dh = [0.0_f64; TURN_EOU_HIDDEN];
        for k in 0..TURN_EOU_OUT_DIM {
            gb2[k] = dz2[k];
            let base = k * TURN_EOU_HIDDEN;
            for j in 0..TURN_EOU_HIDDEN {
                gw2[base + j] = dz2[k] * h[j];
                dh[j] += dz2[k] * self.w2[base + j];
            }
        }
        let mut gw1 = vec![0.0; self.w1.len()];
        let mut gb1 = vec![0.0; self.b1.len()];
        let mut dx16 = [0.0_f64; ATTN_D_MODEL];
        for j in 0..TURN_EOU_HIDDEN {
            let dz1 = dh[j] * (1.0 - h[j] * h[j]);
            gb1[j] = dz1;
            let base = j * TURN_EOU_IN_DIM;
            for (i, &xi) in x.iter().enumerate() {
                gw1[base + i] = dz1 * xi;
                if i < ATTN_D_MODEL {
                    dx16[i] += dz1 * self.w1[base + i];
                }
            }
        }
        let wd = 1e-4;
        for (wi, g) in self.w1.iter_mut().zip(&gw1) {
            *wi -= lr * (g + wd * *wi);
        }
        for (bi, g) in self.b1.iter_mut().zip(&gb1) {
            *bi -= lr * g;
        }
        for (wi, g) in self.w2.iter_mut().zip(&gw2) {
            *wi -= lr * (g + wd * *wi);
        }
        for (bi, g) in self.b2.iter_mut().zip(&gb2) {
            *bi -= lr * g;
        }
        (loss, dx16)
    }

    fn push_replay(&mut self, sample: TurnCompletionSample) {
        if self.replay_buffer.len() >= MAX_REPLAY_SAMPLES {
            self.replay_buffer.pop_front();
        }
        self.replay_buffer.push_back(sample);
    }

    /// 收到一条新消息时调用：
    /// 1. 若同一发言人在连发窗口内接续了上一条未结预测 → 自动生成 `y_complete=0` 自监督样本并在线纠偏；
    /// 2. 用神经网络输出当前这一句的 `p_complete` 与自适应等待时长 `predicted_wait_ms`。
    pub fn observe_and_predict(
        &mut self,
        speaker_id: &str,
        latest_text: &str,
        merged_text: &str,
        same_speaker_streak: usize,
        now_ms: i64,
    ) -> TurnCompletionPrediction {
        if self.speaker_profiles.len() >= MAX_SPEAKER_PROFILES
            && !self.speaker_profiles.contains_key(speaker_id)
            && let Some(oldest_key) = self
                .speaker_profiles
                .iter()
                .min_by_key(|(_, p)| p.last_msg_at_ms)
                .map(|(k, _)| k.clone())
        {
            self.speaker_profiles.remove(&oldest_key);
        }

        let (inter_msg_dt_ms, interrupted_sample, profile_snapshot) = {
            let prof = self
                .speaker_profiles
                .entry(speaker_id.to_string())
                .or_default();
            let dt = if prof.last_msg_at_ms > 0 && now_ms >= prof.last_msg_at_ms {
                let diff = now_ms - prof.last_msg_at_ms;
                (diff <= BURST_CONTINUATION_WINDOW_MS).then_some(diff)
            } else {
                None
            };
            let mut interrupted = None;
            if let Some(actual_dt) = dt {
                // 更新该说话人的个性化连发间隔与连发倾向 EMA
                let dt_f = (actual_dt as f64).clamp(150.0, 4_000.0);
                prof.burst_gap_ema_ms = 0.72 * prof.burst_gap_ema_ms + 0.28 * dt_f;
                prof.burst_prob_ema = (0.78 * prof.burst_prob_ema + 0.22 * 1.0).clamp(0.05, 0.98);
                if let Some(prev) = prof.pending.take() {
                    // 目标等待时长应稳稳覆盖该用户真实句间间隔（实际间隔 + 550ms 缓冲）
                    let target_wait = wait_ms_to_norm((actual_dt as f64) + 550.0);
                    interrupted = Some(TurnCompletionSample {
                        source_profile: Some(speaker_id.into()),
                        feat: prev.feat,
                        y_complete: 0.0,
                        y_wait_norm: target_wait.max(0.25),
                    });
                }
            } else {
                prof.pending = None;
                prof.burst_chunks.clear();
            }
            if prof.burst_chunks.len() >= MAX_BURST_CHUNKS {
                prof.burst_chunks.pop_front();
            }
            prof.burst_chunks
                .push_back((latest_text.trim().to_string(), now_ms));
            prof.last_msg_at_ms = now_ms;
            prof.observations = prof.observations.saturating_add(1);
            (dt, interrupted, prof.clone())
        };

        let mut online_updated = false;
        if let Some(sample) = interrupted_sample {
            let _ = self.train_step(&sample.feat, sample.y_complete, sample.y_wait_norm, 0.045);
            self.push_replay(sample);
            self.total_online_updates = self.total_online_updates.saturating_add(1);
            online_updated = true;
        }

        let (feat, mut prediction) = self.predict_with_profile(
            latest_text,
            merged_text,
            inter_msg_dt_ms,
            same_speaker_streak,
            &profile_snapshot,
        );
        prediction.online_updated = online_updated;
        self.total_predictions = self.total_predictions.saturating_add(1);
        if let Some(prof) = self.speaker_profiles.get_mut(speaker_id) {
            prof.pending = Some(PendingTurnPrediction {
                feat,
                predicted_at_ms: now_ms,
                predicted_wait_ms: prediction.predicted_wait_ms,
            });
        }
        prediction
    }

    /// 未获学习许可时只用当前输入推理，不留原文、待标注样本或个性化画像。
    pub fn predict_only(
        &self,
        latest_text: &str,
        merged_text: &str,
        same_speaker_streak: usize,
        now_ms: i64,
    ) -> TurnCompletionPrediction {
        let mut profile = SpeakerRhythmProfile::default();
        profile
            .burst_chunks
            .push_back((latest_text.trim().to_string(), now_ms));
        self.predict_with_profile(
            latest_text,
            merged_text,
            None,
            same_speaker_streak,
            &profile,
        )
        .1
    }

    fn predict_with_profile(
        &self,
        latest_text: &str,
        merged_text: &str,
        inter_msg_dt_ms: Option<i64>,
        same_speaker_streak: usize,
        profile_snapshot: &SpeakerRhythmProfile,
    ) -> ([f64; TURN_EOU_IN_DIM], TurnCompletionPrediction) {
        let base_feat = extract_turn_eou_features(
            latest_text,
            merged_text,
            inter_msg_dt_ms,
            same_speaker_streak,
            profile_snapshot,
        );
        let chunks_vec: Vec<(String, i64)> =
            profile_snapshot.burst_chunks.iter().cloned().collect();
        let seq_toks = encode_burst_sequence_tokens(&chunks_vec);
        let h_causal = self
            .burst_transformer
            .encode_pooled(&seq_toks, true, true, true);
        let feat = blend_causal_burst_feat(&base_feat, &h_causal);
        let (p_complete, raw_wait_norm) = self.forward(&feat);

        // 若神经网络预测对方还在继续输入（p_complete < 0.55），平滑融合该用户的真实连发节奏下限
        let mut predicted_wait_ms = norm_to_wait_ms(raw_wait_norm);
        if p_complete < 0.55 {
            let rhythm_floor = (profile_snapshot.burst_gap_ema_ms * 1.45 + 400.0)
                .clamp(1_150.0, MAX_WAIT_MS) as u64;
            predicted_wait_ms = predicted_wait_ms.max(rhythm_floor);
        }

        (
            feat,
            TurnCompletionPrediction {
                p_complete,
                predicted_wait_ms,
                likely_continuing: p_complete < 0.52,
                online_updated: false,
            },
        )
    }

    /// 话轮真正落定（等待期满且该发言人没有补发下一句）时调用：自动沉淀 `y_complete = 1.0` 正样本。
    pub fn confirm_turn_completed(&mut self, speaker_id: &str, was_single_bubble: bool) {
        let pending = self.speaker_profiles.get_mut(speaker_id).and_then(|prof| {
            if was_single_bubble {
                prof.burst_prob_ema = (0.90 * prof.burst_prob_ema + 0.10 * 0.0).clamp(0.05, 0.98);
            }
            prof.burst_chunks.clear();
            prof.pending.take()
        });
        if let Some(prev) = pending {
            let target_wait = if was_single_bubble { 0.10 } else { 0.18 };
            let sample = TurnCompletionSample {
                source_profile: Some(speaker_id.into()),
                feat: prev.feat,
                y_complete: 1.0,
                y_wait_norm: target_wait,
            };
            let _ = self.train_step(&sample.feat, sample.y_complete, sample.y_wait_norm, 0.02);
            self.push_replay(sample);
            self.total_online_updates = self.total_online_updates.saturating_add(1);
        }
    }
}

type BurstBootstrapRow = (Vec<[f64; ATTN_D_MODEL]>, [f64; TURN_EOU_IN_DIM], f64, f64);
type BurstCaseSpec = (&'static [(&'static str, i64)], &'static str, Option<i64>);

fn synthetic_bootstrap_trajectories() -> Vec<BurstBootstrapRow> {
    let default_prof = SpeakerRhythmProfile::default();
    let slow_burst_prof = SpeakerRhythmProfile {
        burst_gap_ema_ms: 1_050.0,
        burst_prob_ema: 0.72,
        last_msg_at_ms: 0,
        observations: 5,
        pending: None,
        burst_chunks: VecDeque::new(),
    };

    // 明显话未说完的半截语义碎句轨迹（含多片连发序列，供因果自注意力学习主谓宾补全过程）
    let incomplete_cases: &[BurstCaseSpec] = &[
        (&[("你帮", 0)], "你帮", None),
        (&[("你帮", 0), ("我看看", 600)], "你帮 我看看", Some(600)),
        (
            &[("你帮", 0), ("我看看", 600), ("服务器", 1_350)],
            "你帮 我看看 服务器",
            Some(750),
        ),
        (
            &[
                ("你帮", 0),
                ("我看看", 600),
                ("服务器", 1_350),
                ("现在", 2_150),
            ],
            "你帮 我看看 服务器 现在",
            Some(800),
        ),
        (&[("我想问", 0)], "我想问", None),
        (
            &[("我想问个事", 0), ("那个", 600)],
            "我想问个事 那个",
            Some(600),
        ),
        (&[("帮我查", 0)], "帮我查", None),
        (&[("那个", 0)], "那个", None),
        (&[("等一下", 0)], "等一下", None),
        (
            &[("芸汐，等一下那个路口……", 0)],
            "芸汐，等一下那个路口……",
            None,
        ),
        (
            &[("刚才那个", 0), ("就是", 500)],
            "刚才那个 就是",
            Some(500),
        ),
        (
            &[("我刚看到", 0), ("然后", 700)],
            "我刚看到 然后",
            Some(700),
        ),
        (&[("今天", 0)], "今天", None),
        (&[("刚刚", 0)], "刚刚", None),
        (&[("还有一件事", 0)], "还有一件事", None),
        (&[("我跟你说", 0)], "我跟你说", None),
        (
            &[("对了", 0), ("顺便问下", 500)],
            "对了 顺便问下",
            Some(500),
        ),
        (&[("能帮我", 0)], "能帮我", None),
        (&[("关于那个", 0)], "关于那个", Some(600)),
        (&[("could you", 0)], "could you", None),
        (&[("wait a sec", 0)], "wait a sec", None),
        (
            &[("could you", 0), ("check the", 700)],
            "could you check the",
            Some(700),
        ),
    ];

    // 语义完整、可直接回应的话轮（包含单句与多片连发最终补全句）
    let complete_cases: &[BurstCaseSpec] = &[
        (&[("在吗", 0)], "在吗", None),
        (&[("在吗？", 0)], "在吗？", None),
        (&[("好的", 0)], "好的", None),
        (&[("行吧", 0)], "行吧", None),
        (&[("谢谢", 0)], "谢谢", None),
        (&[("吃啥", 0)], "吃啥", None),
        (
            &[
                ("你帮", 0),
                ("我看看", 600),
                ("服务器", 1_350),
                ("现在", 2_150),
                ("怎么样了", 2_850),
            ],
            "你帮 我看看 服务器 现在 怎么样了",
            Some(700),
        ),
        (
            &[
                ("你帮", 0),
                ("我看看", 600),
                ("服务器", 1_350),
                ("现在", 2_150),
                ("怎么样了？", 2_850),
            ],
            "你帮 我看看 服务器 现在 怎么样了？",
            Some(700),
        ),
        (
            &[("我想问个事", 0), ("那个", 600), ("明天几点开会？", 1_400)],
            "我想问个事 那个 明天几点开会？",
            Some(800),
        ),
        (
            &[("宿主机", 0), ("现在", 550), ("稳不稳", 1_150)],
            "宿主机 现在 稳不稳",
            Some(600),
        ),
        (
            &[("帮我看下服务器现在怎么样了", 0)],
            "帮我看下服务器现在怎么样了",
            None,
        ),
        (
            &[("帮我看一眼宿主机现在稳不稳？", 0)],
            "帮我看一眼宿主机现在稳不稳？",
            None,
        ),
        (
            &[("帮我记个提醒十分钟后喝水", 0)],
            "帮我记个提醒十分钟后喝水",
            None,
        ),
        (
            &[("刚刚想问下", 0), ("现在内存占用高不高？", 800)],
            "刚刚想问下 现在内存占用高不高？",
            Some(800),
        ),
        (&[("晚安", 0)], "晚安", None),
        (&[("哈哈好耶！", 0)], "哈哈好耶！", None),
        (&[("你平时住哪啊？", 0)], "你平时住哪啊？", None),
        (&[("没啥事了", 0)], "没啥事了", None),
        (&[("how is the server?", 0)], "how is the server?", None),
        (&[("looks good thanks!", 0)], "looks good thanks!", None),
    ];

    let mut out = Vec::new();
    for &(chunks, merged, dt) in incomplete_cases {
        let owned: Vec<(String, i64)> = chunks.iter().map(|&(s, t)| (s.to_string(), t)).collect();
        let toks = encode_burst_sequence_tokens(&owned);
        let latest = chunks.last().map(|c| c.0).unwrap_or(merged);
        let streak = chunks.len().max(1);
        out.push((
            toks.clone(),
            extract_turn_eou_features(latest, merged, dt, streak, &default_prof),
            0.0,
            wait_ms_to_norm(1_850.0),
        ));
        out.push((
            toks,
            extract_turn_eou_features(latest, merged, dt, streak, &slow_burst_prof),
            0.0,
            wait_ms_to_norm(2_200.0),
        ));
    }
    for &(chunks, merged, dt) in complete_cases {
        let owned: Vec<(String, i64)> = chunks.iter().map(|&(s, t)| (s.to_string(), t)).collect();
        let toks = encode_burst_sequence_tokens(&owned);
        let latest = chunks.last().map(|c| c.0).unwrap_or(merged);
        let streak = chunks.len().max(1);
        out.push((
            toks.clone(),
            extract_turn_eou_features(latest, merged, dt, streak, &default_prof),
            1.0,
            wait_ms_to_norm(480.0),
        ));
        out.push((
            toks,
            extract_turn_eou_features(latest, merged, dt, streak, &slow_burst_prof),
            1.0,
            wait_ms_to_norm(620.0),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_finished_dm_can_cap_a_slow_prediction() {
        let mut slow = TurnCompletionPrediction {
            p_complete: 0.0045,
            predicted_wait_ms: 2713,
            likely_continuing: true,
            online_updated: false,
        };
        for text in [
            "雨还没停，小猫叼着一朵雏菊在书店门口等人。你猜它在等谁？",
            "你记得小猫叫什么名字、在等谁吗？一句话就好。",
            "这是什么节目",
            "帮我查一下今天成都的天气。",
            "请给我讲个小故事。",
            "用一句话解释为什么天是蓝色的。",
            "请帮我查一下公交车到站时间。",
            "有时间吗",
            "请开灯。",
            "请帮我读诗。",
            "怎么让程序等一下再执行？",
            "请解释“稍等一下”的意思。",
            "Could you explain this in one sentence?",
        ] {
            let dm = slow.pacing(text, true, 1);
            assert!(dm.complete_direct_message && !dm.eou_incomplete, "{text}");
            assert_eq!(dm.wait_ms, 700);
            for (direct, streak) in [(false, 1), (true, 2), (true, 0)] {
                let unchanged = slow.pacing(text, direct, streak);
                assert!(!unchanged.complete_direct_message && unchanged.eou_incomplete);
                assert_eq!(unchanged.wait_ms, 2713);
            }
        }
        assert!(slow.likely_continuing && slow.predicted_wait_ms == 2713);
        slow.predicted_wait_ms = 480;
        assert_eq!(slow.pacing("你在吗？", true, 1).wait_ms, 480);
    }

    #[test]
    fn finished_question_accepts_polite_format_and_short_answer_fields() {
        let mut raw = TurnCompletionPrediction {
            p_complete: 0.53,
            predicted_wait_ms: 1777,
            likely_continuing: false,
            online_updated: false,
        };
        for t in [
            "如果有家小花店，窗边放什么？请用一句话回答",
            "你会选哪种花？请你用一句话回答。",
            "你会选哪种花? 麻烦你，简单概括！",
            "明天去哪儿？请简短回答即可。",
            "这是什么动物？只说名字和颜色",
            "哪个最便宜？请只说型号与价格",
            "刚才图里是什么？只说物品和颜色。",
            "你选中谁了？只说名字",
            "什么时候见面？只说日期、地点和时间就好。",
        ] {
            let actual = raw.pacing(t, true, 1);
            assert!(
                actual.complete_direct_message && !actual.eou_incomplete,
                "{t}"
            );
            assert_eq!(actual.wait_ms, 700, "{t}");
            for (dm, n) in [(false, 1), (true, 2), (true, 0)] {
                assert_eq!(raw.pacing(t, dm, n).wait_ms, 1777, "{t}");
            }
        }
        raw.predicted_wait_ms = 440;
        assert_eq!(raw.pacing("什么花？请用一句话回答", true, 1).wait_ms, 440);
    }

    #[test]
    fn a_format_suffix_cannot_complete_a_pause_or_an_unfinished_request() {
        let raw = TurnCompletionPrediction {
            p_complete: 0.1,
            predicted_wait_ms: 2555,
            likely_continuing: true,
            online_updated: false,
        };
        for t in [
            "？请用一句话回答",
            "请用一句话回答",
            "能等一下吗？请用一句话回答",
            "你知道吗？只说物品和颜色",
            "你猜？请用一句话",
            "还有谁？先别回，等我一下",
            "问题是？只说",
            "谁来了？只说名字和",
            "这段话什么意思？请只说关于",
            "是哪位？只说你看到的",
            "你知道吗？先别答，只说名字就好",
            "什么名字？下一条还没发完，只说名字",
            "她问“说什么？”只说名字",
            "你看到了什么？请只说物品和颜色然后",
            "你会选什么？只说名字、",
            "你看到了什么？只说物品和颜色，等一下",
            "你会选什么？只说物品和颜色或者",
        ] {
            let pace = raw.pacing(t, true, 1);
            assert!(!pace.complete_direct_message && pace.eou_incomplete, "{t}");
            assert_eq!(pace.wait_ms, 2555);
        }
    }

    #[test]
    fn fragments_and_pause_requests_keep_the_learned_wait() {
        let slow = TurnCompletionPrediction {
            p_complete: 0.20,
            predicted_wait_ms: 2388,
            likely_continuing: true,
            online_updated: false,
        };
        for msg in [
            "我想问你一下，",
            "对了",
            "你知道吗？",
            "你刚才说什么？还有……",
            "我还没说完，能等我一下吗？",
            "你知道那个……",
            "请帮我",
            "帮我查一下",
            "帮我把刚刚的",
            "请帮我查一下",
            "麻烦你帮我看看",
            "请告诉我",
            "我能问个问题吗？",
            "我可以问你一个问题吗？",
            "能先问你点事吗？",
            "请帮我查下",
            "我还有一句没发，可以等一下吗？",
            "等我发完再回答好吗？",
            "麻烦你听我讲完。",
            "先别说话行吗？",
            "请稍候片刻。",
            "先别答，后面还有。",
            "[图片]",
            "？",
            "她问我“你吃饭了吗？”",
            "不用回我。",
        ] {
            let pacing = slow.pacing(msg, true, 1);
            assert!(!pacing.complete_direct_message, "{msg}");
            assert!(pacing.eou_incomplete);
            assert_eq!(pacing.wait_ms, 2388);
        }
    }

    #[test]
    fn turn_eou_analytical_gradients_match_finite_differences() {
        let net = NeuralTurnCompletionNet::init_seeded(12345);
        assert_eq!(net.param_count(), TURN_EOU_PARAM_COUNT);
        let prof = SpeakerRhythmProfile::default();
        let x = extract_turn_eou_features("你帮", "你帮", None, 1, &prof);
        let (_, gw1, gb1, gw2, gb2) = net.loss_and_grads(&x, 0.0, 0.65);

        let eps = 1e-5;
        for idx in [0usize, 17, 123, 500, TURN_EOU_IN_DIM * TURN_EOU_HIDDEN - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads(&x, 0.0, 0.65).0 - m.loss_and_grads(&x, 0.0, 0.65).0)
                / (2.0 * eps);
            assert!(
                (gw1[idx] - num).abs() < 1e-5,
                "w1[{idx}]: analytical={} numeric={num}",
                gw1[idx]
            );
        }
        for idx in [0usize, 10, TURN_EOU_HIDDEN - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.b1[idx] += eps;
            m.b1[idx] -= eps;
            let num = (p.loss_and_grads(&x, 0.0, 0.65).0 - m.loss_and_grads(&x, 0.0, 0.65).0)
                / (2.0 * eps);
            assert!((gb1[idx] - num).abs() < 1e-5);
        }
        for idx in [0usize, 15, TURN_EOU_HIDDEN, TURN_EOU_HIDDEN * 2 - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(&x, 0.0, 0.65).0 - m.loss_and_grads(&x, 0.0, 0.65).0)
                / (2.0 * eps);
            assert!((gw2[idx] - num).abs() < 1e-5);
        }
        for (idx, &grad) in gb2.iter().enumerate().take(TURN_EOU_OUT_DIM) {
            let mut p = net.clone();
            let mut m = net.clone();
            p.b2[idx] += eps;
            m.b2[idx] -= eps;
            let num = (p.loss_and_grads(&x, 0.0, 0.65).0 - m.loss_and_grads(&x, 0.0, 0.65).0)
                / (2.0 * eps);
            assert!((grad - num).abs() < 1e-5);
        }
    }

    #[test]
    fn turn_eou_separates_incomplete_fragments_from_complete_short_utterances_and_adapts_online() {
        let mut net = NeuralTurnCompletionNet::default();

        // 短完整句“在吗” vs 短半截句“你帮”：不靠字数硬规则，靠语义+节奏区分！
        let p_zma = net.observe_and_predict("u_a", "在吗", "在吗", 1, 10_000);
        let p_frag = net.observe_and_predict("u_b", "你帮", "你帮", 1, 10_000);
        assert!(
            p_zma.p_complete > 0.65 && p_frag.p_complete < 0.45,
            "expected complete > incomplete: 在吗={:?}, 你帮={:?}",
            p_zma,
            p_frag
        );
        assert!(
            p_frag.predicted_wait_ms >= 1_200 && p_zma.predicted_wait_ms <= 900,
            "expected adaptive wait separation: frag={}ms vs complete={}ms",
            p_frag.predicted_wait_ms,
            p_zma.predicted_wait_ms
        );

        // 0.8s 慢打字连发 5 句：每条未完都预测继续等待 + 触发在线自监督更新，最后一句“怎么样了”判为完结！
        let p2 = net.observe_and_predict("u_b", "我看看", "你帮 我看看", 2, 10_800);
        assert!(p2.online_updated);
        assert!(p2.predicted_wait_ms >= 1_200);

        let p3 = net.observe_and_predict("u_b", "服务器", "你帮 我看看 服务器", 3, 11_600);
        assert!(p3.online_updated);
        assert!(p3.predicted_wait_ms >= 1_200);

        let p4 = net.observe_and_predict("u_b", "现在", "你帮 我看看 服务器 现在", 4, 12_400);
        assert!(p4.online_updated);
        assert!(p4.predicted_wait_ms >= 1_200);

        let p5 = net.observe_and_predict(
            "u_b",
            "怎么样了",
            "你帮 我看看 服务器 现在 怎么样了",
            5,
            13_200,
        );
        assert!(p5.online_updated);
        assert!(
            p5.p_complete > 0.60,
            "final chunk '怎么样了' should complete the turn: {:?}",
            p5
        );
        assert!(net.total_online_updates >= 4);
    }

    #[test]
    fn causal_burst_transformer_tracks_multi_chunk_trajectory() {
        let mut net = NeuralTurnCompletionNet::default();
        let p1 = net.observe_and_predict("u_c", "我想问个事", "我想问个事", 1, 20_000);
        let p2 = net.observe_and_predict("u_c", "那个", "我想问个事 那个", 2, 20_600);
        let p3 = net.observe_and_predict(
            "u_c",
            "明天几点开会？",
            "我想问个事 那个 明天几点开会？",
            3,
            21_400,
        );
        assert!(
            p1.p_complete < 0.45 && p2.p_complete < 0.45 && p3.p_complete > 0.70,
            "expected progressive burst completion: p1={p1:?}, p2={p2:?}, p3={p3:?}"
        );
    }
}
