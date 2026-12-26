// SPDX-License-Identifier: GPL-3.0-only
//! Layer 1 基底节习惯网（Habit Policy）与 4 条仲裁规则（Arbiter）。
//!
//! 对应 `docs/yunxi-autonomous-agent-architecture-v2.1-scope.md` §2.4：
//! - 从**整个未读窗口聚合**提取结构化特征（修复仅看 `unread.last()` 误杀连发前句的盲区）；
//! - 输出 6 维离散动作分布（沉默、再等几秒、轻度互动、预查记忆、低风险工具、需要开口/理解）、
//!   基于分布熵的自信度，以及基于特征分布距离的情境熟悉度（OOD）；
//! - 4 条仲裁规则统一裁决何时由 Layer 1 毫秒级自主执行、何时升级到 Layer 2 前额叶深思：
//!   1. 首选动作属于“需要开口或深度理解” → 叫 Layer 2；
//!   2. 习惯网不确定（归一化熵高于阈值或熟悉度低于 OOD 阈值）→ 叫 Layer 2；
//!   3. 动作外部后果等级高于自主阈值 → 叫 Layer 2；
//!   4. 独立 PRNG 随机抽 5%–10% 习惯决定交 Layer 2 复评（防习惯过时并沉淀真实漂移指标）。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use yunxi_contracts::identity::{
    FamiliarityTier, GrantScope, PrincipalId, PrincipalRole, RelationshipStore, SpaceId, SpaceKind,
};

use super::action::{ExternalAction, InternalAction, ReactKind, is_stage_direction_or_tool_leak};
use super::scheduler::{SemanticRuleGlance, SpaceRuntimeState};
use super::self_state::GlobalSelfState;
use super::social_crowd::{CrowdAtmosphere, CrowdMessage, SocialCrowdAnalyzer};

pub const HABIT_ACTION_COUNT: usize = 6;
pub const HABIT_FEATURE_DIM: usize = 16;
/// 供给 Layer 1 因果多头自注意力（Vaswani et al. 2017）的每条消息脱敏结构特征维数。
pub const TURN_TOKEN_DIM: usize = 12;
/// Layer 1 因果自注意力窗口最大步长（最近 8 条消息，严格有界，保证亚毫秒推理）。
pub const MAX_TURN_SEQ: usize = 8;
const HOUR_MS: i64 = 3_600_000;
const VOLATILITY_HALF_LIFE_MS: f64 = 2.0 * 3_600_000.0;
const MAX_PROCEDURAL_ENTRIES: usize = 64;
const MAX_DISTILLATION_SAMPLES: usize = 512;

/// Layer 1 基底节习惯网输出的 6 个离散动作槽位。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HabitAction {
    Silent = 0,
    WaitMore = 1,
    React = 2,
    RecallMemory = 3,
    DomainTool = 4,
    NeedSpeakOrUnderstand = 5,
}

impl HabitAction {
    pub const ALL: [Self; HABIT_ACTION_COUNT] = [
        Self::Silent,
        Self::WaitMore,
        Self::React,
        Self::RecallMemory,
        Self::DomainTool,
        Self::NeedSpeakOrUnderstand,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn default_consequence(self) -> ConsequenceLevel {
        match self {
            Self::Silent | Self::WaitMore => ConsequenceLevel::None,
            Self::React | Self::RecallMemory => ConsequenceLevel::Low,
            Self::NeedSpeakOrUnderstand | Self::DomainTool => ConsequenceLevel::Medium,
        }
    }

    /// 将 Layer 2 最终动作映射回 Layer 1 离散槽位，用于 5%–10% 抽检复评一致率统计。
    pub fn from_layer2_outcome(internal: &[InternalAction], external: &ExternalAction) -> Self {
        match external {
            ExternalAction::Say { .. } => Self::NeedSpeakOrUnderstand,
            ExternalAction::React { .. } => Self::React,
            ExternalAction::Wait { .. } => Self::WaitMore,
            ExternalAction::DomainTool { .. } => Self::DomainTool,
            ExternalAction::Silent => {
                if internal
                    .iter()
                    .any(|a| matches!(a, InternalAction::RecallMemory { .. }))
                {
                    Self::RecallMemory
                } else {
                    Self::Silent
                }
            }
        }
    }
}

/// 动作的外部后果等级，用于仲裁规则 3。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsequenceLevel {
    None = 0,
    Low = 1,
    Medium = 2,
    High = 3,
}

/// 从完整未读窗口与全局状态提取的结构化特征（与 WP-B 32 维特征口径同源）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitFeatures {
    pub space_is_group: bool,
    pub is_large_group: bool,
    pub member_count_log: f64,
    pub unread_count: usize,
    pub window_has_question: bool,
    pub window_has_substantive_text: bool,
    pub window_has_affinity_cue: bool,
    pub window_all_low_value_filler: bool,
    pub window_has_reactable_cheer: bool,
    pub latest_looks_dangling: bool,
    pub recent_self_exchange: bool,
    pub familiarity_score: f64,
    pub energy: f64,
    pub mood_threshold_shift: f64,
    pub focus_damping_shift: f64,
    pub unaddressed_speaks_last_hour: u32,
    pub thinks_last_hour: u32,
    pub max_unread_chars: usize,
    pub dense_vector: [f32; HABIT_FEATURE_DIM],
    /// 按时间从旧到新排列的最近 `1..=MAX_TURN_SEQ` 条脱敏消息 token，供因果多头自注意力使用（绝不含原文与用户 ID）。
    #[serde(default)]
    pub turn_sequence: Vec<[f32; TURN_TOKEN_DIM]>,
    /// 多人群聊空气快照（并发话题线、双人互聊、已被群友抢答、刚发言被冷落）。
    #[serde(default)]
    pub crowd: CrowdAtmosphere,
}

impl HabitFeatures {
    /// 基于整个未读窗口提取结构特征，杜绝单看 `unread.last()` 造成的连发前句误杀。
    pub fn extract(
        space_state: &SpaceRuntimeState,
        self_state: &GlobalSelfState,
        relationships: &RelationshipStore,
        now_ms: i64,
        affinity_cues: &[String],
    ) -> Self {
        let unread = space_state.unread_lines();
        let unread_count = unread.len();
        let mut window_has_question = false;
        let mut window_has_substantive_text = false;
        let mut window_has_affinity_cue = false;
        let mut window_all_low_value_filler = !unread.is_empty();
        let mut distress = false;
        let mut max_unread_chars = 0usize;

        for line in &unread {
            let trimmed = line.text.trim();
            let char_len = trimmed.chars().count();
            max_unread_chars = max_unread_chars.max(char_len);
            if trimmed.contains('?') || trimmed.contains('？') {
                window_has_question = true;
            }
            if char_len >= 10 {
                window_has_substantive_text = true;
            }
            if affinity_cues
                .iter()
                .any(|cue| !cue.is_empty() && trimmed.contains(cue.as_str()))
            {
                window_has_affinity_cue = true;
            }
            if !SemanticRuleGlance::is_low_value_filler(trimmed) {
                window_all_low_value_filler = false;
            }
            distress |= signals_distress(trimmed);
        }
        // 表情始终会指向最后一条。不能让先前的喜讯覆盖后来的坏消息或疑问。
        let window_has_reactable_cheer = !distress
            && !window_has_question
            && unread.last().is_some_and(|l| is_reactable_cheer(&l.text));

        let latest_looks_dangling = unread.last().is_some_and(|l| {
            SemanticRuleGlance::looks_dangling(&l.text)
                && now_ms.saturating_sub(l.occurred_at_ms) < super::scheduler::FRAGMENT_WAIT_MS
        });

        let recent_self_exchange = space_state
            .last_self_speak_ms
            .is_some_and(|t| now_ms - t <= 3 * 60_000);

        let familiarity_score = match &space_state.last_actor {
            Some(actor) if actor.role == PrincipalRole::Owner => 1.0,
            Some(actor) => relationships.get(&actor.id).map_or(0.15, |rel| {
                match rel.tier_at(actor.role, now_ms) {
                    FamiliarityTier::Owner => 1.0,
                    FamiliarityTier::Close => 0.85,
                    FamiliarityTier::Friendly => 0.65,
                    FamiliarityTier::Acquaintance => 0.40,
                    FamiliarityTier::Stranger => 0.15,
                }
            }),
            None => 0.25,
        };

        let space_is_group = space_state.space.kind == SpaceKind::Group;
        let member_count = space_state.space.member_count.unwrap_or(0);
        let is_large_group = space_is_group && member_count >= 50;
        let member_count_log = (member_count as f64).ln_1p();

        let energy = self_state.energy_at(now_ms);
        let mood_threshold_shift = self_state.mood.chime_threshold_shift(energy, now_ms);
        let (_, focus_damping_shift) = if space_is_group {
            self_state.focus.casual_group_damping(now_ms)
        } else {
            (1.0, 0.0)
        };
        let unaddressed_speaks_last_hour = space_state.unaddressed_speaks_last_hour();
        let thinks_last_hour = space_state.thinks_last_hour();

        let dense_vector = [
            f32::from(space_is_group),
            if space_is_group {
                ((member_count as f32 - 20.) / 60.).clamp(0., 1.)
            } else {
                0.
            },
            (member_count_log / 8.0).clamp(0.0, 2.0) as f32,
            ((unread_count as f64) / 6.0).clamp(0.0, 4.0) as f32,
            f32::from(window_has_question),
            f32::from(window_has_substantive_text),
            f32::from(window_has_affinity_cue),
            f32::from(window_all_low_value_filler),
            if distress {
                -1.
            } else {
                f32::from(window_has_reactable_cheer)
            },
            f32::from(latest_looks_dangling),
            f32::from(recent_self_exchange),
            familiarity_score as f32,
            energy as f32,
            mood_threshold_shift as f32,
            focus_damping_shift as f32,
            ((max_unread_chars as f64) / 120.0).clamp(0.0, 5.0) as f32,
        ];

        // 构造按时间顺序排列的最近 `<= MAX_TURN_SEQ` 条脱敏消息 token（供 Transformer 因果自注意力捕捉跨轮顺序）。
        let total_recent = space_state.recent_lines.len();
        let skip = total_recent.saturating_sub(MAX_TURN_SEQ);
        let tail_lines: Vec<_> = space_state.recent_lines.iter().skip(skip).collect();
        let speakers: Vec<_> = tail_lines.iter().map(|line| line.speaker_key()).collect();
        let seq_len = tail_lines.len();
        let mut turn_sequence = Vec::with_capacity(seq_len.max(1));
        for (idx, line) in tail_lines.iter().enumerate() {
            let trimmed = line.text.trim();
            let char_len = trimmed.chars().count();
            let same_prev = idx > 0 && speakers[idx - 1] == speakers[idx];
            let same_last = speakers.last() == Some(&speakers[idx]);
            let dt_sec = (now_ms.saturating_sub(line.occurred_at_ms).max(0) as f64) / 1000.0;
            let pos_ratio = if seq_len <= 1 {
                1.0
            } else {
                idx as f32 / (seq_len - 1) as f32
            };
            turn_sequence.push([
                f32::from(line.is_self),
                f32::from(!line.is_self && line.seq > space_state.seen_watermark),
                f32::from(same_prev),
                f32::from(same_last),
                ((char_len as f64).ln_1p() / 5.0).clamp(0.0, 2.0) as f32,
                f32::from(trimmed.contains('?') || trimmed.contains('？')),
                f32::from(
                    affinity_cues
                        .iter()
                        .any(|cue| !cue.is_empty() && trimmed.contains(cue.as_str())),
                ),
                f32::from(SemanticRuleGlance::is_low_value_filler(trimmed)),
                if signals_distress(trimmed) {
                    -1.
                } else {
                    f32::from(is_reactable_cheer(trimmed))
                },
                f32::from(SemanticRuleGlance::looks_dangling(trimmed)),
                (dt_sec.ln_1p() / 8.0).clamp(0.0, 2.0) as f32,
                pos_ratio,
            ]);
        }

        // 构造多人群聊空气快照（仅在群聊中拆分线程与识别抢答/互聊/冷落）。
        let crowd = if space_is_group {
            let crowd_msgs: Vec<CrowdMessage> = space_state
                .recent_lines
                .iter()
                .map(|l| CrowdMessage {
                    seq: l.seq,
                    speaker_id: l.speaker_key(),
                    speaker_name: l.speaker.clone(),
                    text: l.text.clone(),
                    mentioned_self: l.mentioned_self,
                    quoted_self: l.quoted_self,
                    is_self: l.is_self,
                    at_ms: l.occurred_at_ms,
                })
                .collect();
            SocialCrowdAnalyzer::analyze(&crowd_msgs, now_ms, affinity_cues)
        } else {
            CrowdAtmosphere::default()
        };

        Self {
            space_is_group,
            is_large_group,
            member_count_log,
            unread_count,
            window_has_question,
            window_has_substantive_text,
            window_has_affinity_cue,
            window_all_low_value_filler,
            window_has_reactable_cheer,
            latest_looks_dangling,
            recent_self_exchange,
            familiarity_score,
            energy,
            mood_threshold_shift,
            focus_damping_shift,
            unaddressed_speaks_last_hour,
            thinks_last_hour,
            max_unread_chars,
            dense_vector,
            turn_sequence,
            crowd,
        }
    }

    /// 估算情境熟悉度（`0.0..=1.0`）：正常分布内接近 1.0，异常刷屏/超长正文/高密度等 OOD 情境显著下降。
    pub fn estimate_familiarity(&self) -> f64 {
        let mut ood_sq = 0.0f64;
        // 正常聊天单窗口未读一般在 1..=6 条；超量刷屏视为分布外。
        if self.unread_count > 6 {
            let excess = (self.unread_count - 6) as f64 / 4.0;
            ood_sq += excess * excess;
        }
        // 单条消息超过 160 字（例如大段报错栈/长公告）属于高复杂度陌生情境。
        if self.max_unread_chars > 160 {
            let excess = (self.max_unread_chars - 160) as f64 / 120.0;
            ood_sq += excess * excess;
        }
        // 既有未说完标志又混杂长问句，信号冲突降低熟悉度。
        if self.latest_looks_dangling && self.window_has_question && self.unread_count >= 3 {
            ood_sq += 1.2;
        }
        // 超大群（> 500 人）且陌生发言者且有长文，属于陌生高风险语境。
        if self.member_count_log > 6.2
            && self.familiarity_score <= 0.20
            && self.max_unread_chars >= 40
        {
            ood_sq += 1.5;
        }
        (-0.5 * ood_sq).exp().clamp(0.0, 1.0)
    }
}

/// 负值只用于抑制轻率表情，不作为对方拒绝联系的监督标签。
fn signals_distress(s: &str) -> bool {
    [
        "难受",
        "疼",
        "痛",
        "伤心",
        "哭",
        "难过",
        "焦虑",
        "害怕",
        "失眠",
        "生病",
        "住院",
        "去世",
        "压抑",
        "崩溃",
        "失去",
        "失业",
        "分手",
        "受伤",
        "糟糕",
        "抑郁",
        "伤害",
        "难熬",
        "不舒服",
        "救命",
        "过世",
        "自杀",
    ]
    .iter()
    .any(|p| s.contains(p))
}

fn is_reactable_cheer(text: &str) -> bool {
    let raw = text.trim();
    let t = raw
        .strip_prefix("@芸汐")
        .unwrap_or(raw)
        .trim_start()
        .trim_end_matches(['。', '！', '!', '~', '～', '呀', '啊', '哈']);
    if t.is_empty()
        || t.chars().count() > 28
        || signals_distress(t)
        || t.contains([
            '?', '？', '“', '”', '「', '」', '"', '，', ',', '。', '；', ';', '…',
        ])
        || [
            "没",
            "不",
            "未",
            "别",
            "但是",
            "可惜",
            "却",
            "吗",
            "是否",
            "如果",
            "听说",
            "要是",
            "假如",
            "差点",
            "万一",
            "要能",
            "希望",
            "据说",
            "他说",
            "她说",
            "还以为",
            "以为",
            "可能",
            "好像",
            "想象",
            "骗",
            "反讽",
        ]
        .iter()
        .any(|p| t.contains(p))
    {
        return false;
    }
    // 可执行白名单只接受肯定喜讯。模型的高 cheer 预测本身不能授权公开发言。
    matches!(
        t,
        "好耶" | "太棒了" | "恭喜恭喜" | "生日快乐" | "新年快乐" | "yay we finally won"
    ) || [
        "考试通过了",
        "考试过了",
        "考上了",
        "通关了",
        "通关啦",
        "过关了",
        "上岸了",
        "出货了",
        "获奖了",
        "拿到录取通知书了",
        "夺冠了",
        "拿到冠军了",
        "升职了",
        "拿到驾照了",
    ]
    .iter()
    .any(|p| t.ends_with(p))
}

/// Layer 1 基底节习惯网的完整输出：离散动作分布 + 自信度/熵 + 熟悉度 + 低后果载荷。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitOutput {
    pub probs: [f64; HABIT_ACTION_COUNT],
    pub familiarity: f64,
    pub consequence: ConsequenceLevel,
    pub wait_ms: u64,
    pub react_detail: Option<(ReactKind, String)>,
    pub cue_tag: Option<String>,
    pub recall_query: Option<String>,
    pub domain_tool: Option<(String, String, Option<GrantScope>)>,
    pub rationale: String,
}

impl HabitOutput {
    pub fn from_logits(
        logits: [f64; HABIT_ACTION_COUNT],
        familiarity: f64,
        consequence_override: Option<ConsequenceLevel>,
        rationale: impl Into<String>,
    ) -> Self {
        let probs = softmax(logits);
        let (top, _) = argmax(&probs);
        let consequence = consequence_override.unwrap_or_else(|| top.default_consequence());
        Self {
            probs,
            familiarity: familiarity.clamp(0.0, 1.0),
            consequence,
            wait_ms: 8_000,
            react_detail: None,
            cue_tag: None,
            recall_query: None,
            domain_tool: None,
            rationale: rationale.into(),
        }
    }

    pub fn top_action(&self) -> (HabitAction, f64) {
        argmax(&self.probs)
    }

    /// 动作分布香农熵（nats，范围 `0..=ln(6)`）。
    pub fn entropy(&self) -> f64 {
        let mut h = 0.0;
        for &p in &self.probs {
            if p > 1e-12 {
                h -= p * p.ln();
            }
        }
        h.max(0.0)
    }

    /// 归一化熵（`0.0..=1.0`），越高越不确定。
    pub fn normalized_entropy(&self) -> f64 {
        let max_h = (HABIT_ACTION_COUNT as f64).ln();
        (self.entropy() / max_h).clamp(0.0, 1.0)
    }

    /// 习惯网自信度（`0.0..=1.0`），等于 `1 - normalized_entropy`。
    pub fn confidence(&self) -> f64 {
        (1.0 - self.normalized_entropy()).clamp(0.0, 1.0)
    }
}

fn softmax(logits: [f64; HABIT_ACTION_COUNT]) -> [f64; HABIT_ACTION_COUNT] {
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

fn argmax(probs: &[f64; HABIT_ACTION_COUNT]) -> (HabitAction, f64) {
    let mut best_idx = 0usize;
    let mut best_p = probs[0];
    for (i, &p) in probs.iter().enumerate().skip(1) {
        if p > best_p {
            best_p = p;
            best_idx = i;
        }
    }
    (HabitAction::ALL[best_idx], best_p)
}

/// Layer 1 基底节习惯网接口：Phase 1 为可校准规则/线性基线，后续可无缝替换为轻量神经网络。
pub trait HabitPolicy {
    fn affinity_cues(&self) -> &[String];

    fn evaluate(
        &self,
        features: &HabitFeatures,
        space_state: &SpaceRuntimeState,
        self_state: &GlobalSelfState,
        relationships: &RelationshipStore,
        now_ms: i64,
    ) -> HabitOutput;
}

/// Phase 1 默认习惯策略：基于未读窗口聚合特征的可校准规则打分器（毫秒级、零模型开销）。
#[derive(Clone, Debug)]
pub struct CalibratedRuleHabit {
    pub affinity_cues: Vec<String>,
    pub base_threshold: f64,
    pub uncertainty_half_band: f64,
}

impl Default for CalibratedRuleHabit {
    fn default() -> Self {
        Self {
            affinity_cues: vec![
                "成都".into(),
                "新都".into(),
                "MC".into(),
                "Minecraft".into(),
            ],
            base_threshold: 0.55,
            uncertainty_half_band: 0.08,
        }
    }
}

impl HabitPolicy for CalibratedRuleHabit {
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
        let familiarity = f.estimate_familiarity();

        if f.unread_count == 0 {
            return HabitOutput::from_logits(
                [5.0, -2.0, -3.0, -3.0, -4.0, -3.0],
                1.0,
                Some(ConsequenceLevel::None),
                "没有未读新消息，保持沉默",
            );
        }

        // 1. 尾句明显未说完：优先等待对方补完，避免抢话。
        if f.latest_looks_dangling {
            let mut out = HabitOutput::from_logits(
                [-1.5, 4.6, -3.0, -2.5, -4.0, -1.8],
                familiarity,
                Some(ConsequenceLevel::None),
                "对方话还没说完，先等几秒",
            );
            out.wait_ms = 8_000;
            return out;
        }

        // 2. 整个未读窗口全是纯附和水群词（不再误杀「前面提问 + 尾句哈哈」）。
        if f.window_all_low_value_filler {
            return HabitOutput::from_logits(
                [4.8, -2.0, -2.5, -3.0, -4.0, -2.8],
                familiarity,
                Some(ConsequenceLevel::None),
                "未读窗口全为纯附和短句，安静看过去",
            );
        }

        // 2b. 多人群聊空气感知：双人互聊/互喷、问题已被群友抢答、刚发言被冷落 → 主动闭嘴不尬插。
        if f.space_is_group {
            if f.crowd.dyadic_crosstalk {
                return HabitOutput::from_logits(
                    [4.9, -2.0, -3.0, -3.0, -4.0, -3.0],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "群内两位成员正在连续互聊，不打断别人",
                );
            }
            if f.crowd.latest_question_already_answered {
                return HabitOutput::from_logits(
                    [4.7, -2.0, -2.2, -3.0, -4.0, -2.8],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "这个问题刚才已有群友回答完毕，不抢答复读",
                );
            }
            if f.crowd.self_recently_ignored {
                return HabitOutput::from_logits(
                    [4.8, -2.0, -2.8, -3.0, -4.0, -3.0],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "刚发完言大家在聊别的话题，自然收声降温",
                );
            }
            if f.crowd.address_class == super::social_crowd::CrowdAddressClass::ThirdPartyMention {
                return HabitOutput::from_logits(
                    [4.6, -1.8, -2.5, -3.0, -4.0, -2.8],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "群友只是第三人称转述提及，并未直呼自己，不误插话",
                );
            }
            if f.crowd.speaking_share_throttled {
                return HabitOutput::from_logits(
                    [4.4, -1.5, -2.2, -3.0, -4.0, -2.6],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "近期群内发言份额已超公平阈值，主动收声留白",
                );
            }
        }

        // 3. 轻度庆祝/喜讯短句且无提问：熟人/亲近圈里 Layer 1 可直接发轻度表情或程序性缓存短附和，零 LLM 开销。
        if f.window_has_reactable_cheer
            && !f.window_has_question
            && !f.window_has_substantive_text
            && f.familiarity_score >= 0.60
            && f.energy >= 0.35
        {
            let mut out = HabitOutput::from_logits(
                [-1.2, -3.0, 4.2, -2.5, -4.0, -1.0],
                familiarity,
                Some(ConsequenceLevel::Low),
                "熟人分享短喜讯，直接发轻度开心表情或缓存短附和",
            );
            out.react_detail = Some((ReactKind::Sticker, "鼓掌开心".into()));
            out.cue_tag = Some("cheer".into());
            return out;
        }

        // 4. 综合窗口语义信号、关系熟络度、情绪精力与全局注意力焦点打分。
        let mut score = 0.20;
        if f.window_has_question {
            score += 0.25;
        }
        if f.window_has_substantive_text {
            score += 0.12;
        }
        if f.window_has_affinity_cue {
            score += 0.25;
        }
        if f.recent_self_exchange {
            score += 0.22;
        }
        if f.unread_count >= 2 && (f.window_has_question || f.window_has_affinity_cue) {
            score += 0.05;
        }
        // 关系温度偏移
        score += match f.familiarity_score {
            x if x >= 0.95 => 0.22,
            x if x >= 0.80 => 0.20,
            x if x >= 0.60 => 0.10,
            x if x >= 0.35 => 0.03,
            _ => -0.08,
        };

        let threshold = (self.base_threshold + f.mood_threshold_shift + f.focus_damping_shift)
            .clamp(0.40, 0.92);
        let margin = score - threshold;

        if margin >= self.uncertainty_half_band {
            // 明确值得参与：输出 NeedSpeakOrUnderstand，由规则 1 升级 Layer 2。
            HabitOutput::from_logits(
                [-1.0, -2.5, -1.8, -1.2, -3.5, 4.0],
                familiarity,
                Some(ConsequenceLevel::Medium),
                format!("窗口相关度 {score:.2} ≥ 门槛 {threshold:.2}，需深思决定是否开口"),
            )
        } else if margin <= -self.uncertainty_half_band {
            // 明确低于门槛：高置信沉默，由 Layer 1 自主省掉大模型调用。
            HabitOutput::from_logits(
                [4.2, -2.2, -2.2, -2.4, -4.0, -1.4],
                familiarity,
                Some(ConsequenceLevel::None),
                format!("保持沉默（窗口相关度 {score:.2} < 门槛 {threshold:.2}）"),
            )
        } else {
            // 临界犹豫区间：分布熵偏高，触发规则 2（不确定）交由 Layer 2 判断。
            HabitOutput::from_logits(
                [0.45, -0.35, -0.25, -0.30, -1.20, 0.40],
                familiarity,
                Some(ConsequenceLevel::None),
                format!("临界区间犹豫（相关度 {score:.2} ≈ 门槛 {threshold:.2}），高熵交深思"),
            )
        }
    }
}

/// 4 条仲裁规则配置。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArbitrationConfig {
    /// 规则 2：归一化熵超过此上限即视为不确定，升级 Layer 2。
    pub max_normalized_entropy: f64,
    /// 规则 2：情境熟悉度低于此下限即视为分布外（OOD），升级 Layer 2。
    pub min_familiarity: f64,
    /// 规则 3：允许 Layer 1 自主执行的最高外部后果等级（默认 `Low`）。
    pub max_autonomous_consequence: ConsequenceLevel,
    /// 规则 4：随机抽检交 Layer 2 复评比例（默认 `0.08`，对应 5%–10%）。
    pub audit_sample_rate: f64,
    /// 规则 4 独立 PRNG 种子（绝不触碰业务随机数）。
    pub audit_rng_seed: u64,
    /// 漂移告警门槛：复评不一致率超过该值且样本数 ≥ `drift_min_samples` 时触发告警。
    pub drift_disagreement_threshold: f64,
    pub drift_min_samples: u64,
}

impl Default for ArbitrationConfig {
    fn default() -> Self {
        Self {
            max_normalized_entropy: 0.62,
            min_familiarity: 0.45,
            max_autonomous_consequence: ConsequenceLevel::Low,
            audit_sample_rate: 0.08,
            audit_rng_seed: 0x2026_1218_0001_0007,
            drift_disagreement_threshold: 0.25,
            drift_min_samples: 10,
        }
    }
}

/// 触发升级 Layer 2 的明确仲裁规则编号。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationReason {
    /// 规则 1：习惯网输出“需要开口或需要理解”。
    Rule1NeedsSpeechOrUnderstanding,
    /// 规则 2：习惯网不确定（高分布熵或分布外 OOD）。
    Rule2UncertainOrOod {
        normalized_entropy: f64,
        familiarity: f64,
    },
    /// 规则 2（信任失效子分支）：主人明确纠正或高波动率导致当前空间习惯即时失效。
    Rule2HabitInvalidated { volatility: f64, reason: String },
    /// 规则 2（共形预测 + 认知分歧子分支）：APS 预测集含多个合法动作或集成认知分歧超限。
    Rule2ConformalOrEpistemic {
        set_size: usize,
        alpha_t: f64,
        epistemic_disagreement: f64,
    },
    /// 规则 3：拟执行动作外部后果等级高于自主阈值。
    Rule3ConsequenceAboveThreshold {
        action: HabitAction,
        consequence: ConsequenceLevel,
        max_allowed: ConsequenceLevel,
    },
    /// 规则 4：随机抽检 5%–10% 习惯决定交 Layer 2 复评，防习惯过时。
    Rule4RandomAuditSample { proposed_action: HabitAction },
}

impl EscalationReason {
    pub fn label(&self) -> String {
        match self {
            Self::Rule1NeedsSpeechOrUnderstanding => "仲裁规则1：需开口或深度理解".into(),
            Self::Rule2UncertainOrOod {
                normalized_entropy,
                familiarity,
            } => format!(
                "仲裁规则2：习惯不确定或OOD（熵={normalized_entropy:.2}, 熟悉度={familiarity:.2}）"
            ),
            Self::Rule2HabitInvalidated { volatility, reason } => {
                format!("仲裁规则2：习惯已即时失效（波动率={volatility:.2}，原因={reason}）")
            }
            Self::Rule2ConformalOrEpistemic {
                set_size,
                alpha_t,
                epistemic_disagreement,
            } => format!(
                "仲裁规则2：共形预测集歧义或高认知不确定性（|set|={set_size}, α_t={alpha_t:.2}, 分歧={epistemic_disagreement:.3}）"
            ),
            Self::Rule3ConsequenceAboveThreshold { consequence, .. } => {
                format!("仲裁规则3：外部后果等级超限（{consequence:?}）")
            }
            Self::Rule4RandomAuditSample { proposed_action } => {
                format!("仲裁规则4：随机抽检复评（L1拟选 {proposed_action:?}）")
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ArbitrationDecision {
    /// Layer 1 自主执行（毫秒级，0 LLM token）。
    Autonomous {
        action: HabitAction,
        output: HabitOutput,
    },
    /// 升级 Layer 2 前额叶深思。
    Escalate {
        reason: EscalationReason,
        output: HabitOutput,
    },
}

/// 规则 4 抽检复评记录：用于监控习惯漂移与离线标定。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitAuditRecord {
    pub at_ms: i64,
    pub space_id: SpaceId,
    pub habit_action: HabitAction,
    pub habit_confidence: f64,
    pub habit_familiarity: f64,
    pub llm_action: HabitAction,
    pub agreed: bool,
    pub feature_vector: [f32; HABIT_FEATURE_DIM],
}

/// 抽检复评累计统计（随快照持久化，避免重启丢失漂移监测）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HabitAuditStats {
    pub total_samples: u64,
    pub agreements: u64,
    pub disagreements: u64,
}

impl HabitAuditStats {
    pub fn record(&mut self, agreed: bool) {
        self.total_samples = self.total_samples.saturating_add(1);
        if agreed {
            self.agreements = self.agreements.saturating_add(1);
        } else {
            self.disagreements = self.disagreements.saturating_add(1);
        }
    }

    pub fn agreement_rate(&self) -> Option<f64> {
        (self.total_samples > 0).then(|| self.agreements as f64 / self.total_samples as f64)
    }

    pub fn disagreement_rate(&self) -> Option<f64> {
        (self.total_samples > 0).then(|| self.disagreements as f64 / self.total_samples as f64)
    }

    pub fn drift_alert(&self, cfg: &ArbitrationConfig) -> bool {
        self.total_samples >= cfg.drift_min_samples
            && self
                .disagreement_rate()
                .is_some_and(|r| r > cfg.drift_disagreement_threshold)
    }
}

/// 独立 SplitMix64 PRNG（仅用于仲裁规则 4 抽检，绝不共享业务随机数）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditSampler {
    state: u64,
}

impl AuditSampler {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_unit_f64(&mut self) -> f64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        // 53-bit precision uniform float in [0, 1)
        ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    pub fn should_audit(&mut self, rate: f64) -> bool {
        let r = rate.clamp(0.0, 1.0);
        if r <= 0.0 {
            return false;
        }
        if r >= 1.0 {
            return true;
        }
        self.next_unit_f64() < r
    }
}

/// 严格按 4 条仲裁规则裁决 Layer 1 输出是否升级 Layer 2（使用默认零波动信任态）。
pub fn arbitrate(
    output: HabitOutput,
    cfg: &ArbitrationConfig,
    sampler: &mut AuditSampler,
) -> ArbitrationDecision {
    let neutral = HabitTrustState::default();
    arbitrate_with_trust(output, cfg, &neutral, &SpaceId(String::new()), 0, sampler)
}

/// 带环境波动率与主人纠正即时失效的 Daw (2005) 双向不确定性仲裁。
pub fn arbitrate_with_trust(
    output: HabitOutput,
    cfg: &ArbitrationConfig,
    trust: &HabitTrustState,
    space_id: &SpaceId,
    now_ms: i64,
    sampler: &mut AuditSampler,
) -> ArbitrationDecision {
    let (top_action, _) = output.top_action();

    // 规则 1：习惯网输出“需要开口或需要理解” → 叫大模型。
    if top_action == HabitAction::NeedSpeakOrUnderstand {
        return ArbitrationDecision::Escalate {
            reason: EscalationReason::Rule1NeedsSpeechOrUnderstanding,
            output,
        };
    }

    let volatility = trust.volatility_at(space_id, now_ms);

    // 主人明确纠正导致习惯即时失效：除纯静默观察外，所有主动型习惯立即升级 Layer 2（不等重训）。
    if let Some(reason) = trust.active_invalidation(space_id, now_ms)
        && !matches!(top_action, HabitAction::Silent)
    {
        return ArbitrationDecision::Escalate {
            reason: EscalationReason::Rule2HabitInvalidated {
                volatility,
                reason: reason.to_string(),
            },
            output,
        };
    }

    // 规则 2：习惯网不确定（波动率升高会自动收紧熵上限与熟悉度下限，降低对习惯的信任）。
    let eff_max_entropy = (cfg.max_normalized_entropy * (1.0 - 0.45 * volatility)).clamp(0.18, 1.0);
    let eff_min_familiarity = (cfg.min_familiarity + 0.35 * volatility).clamp(0.0, 0.96);
    let norm_h = output.normalized_entropy();
    if norm_h > eff_max_entropy || output.familiarity < eff_min_familiarity {
        return ArbitrationDecision::Escalate {
            reason: EscalationReason::Rule2UncertainOrOod {
                normalized_entropy: norm_h,
                familiarity: output.familiarity,
            },
            output,
        };
    }

    // 规则 3：动作外部后果等级高于阈值 → 叫大模型。
    if output.consequence > cfg.max_autonomous_consequence {
        return ArbitrationDecision::Escalate {
            reason: EscalationReason::Rule3ConsequenceAboveThreshold {
                action: top_action,
                consequence: output.consequence,
                max_allowed: cfg.max_autonomous_consequence,
            },
            output,
        };
    }

    // 规则 4：随机抽 5%–10% 习惯决定交大模型复评（防习惯过时）。
    if sampler.should_audit(cfg.audit_sample_rate) {
        return ArbitrationDecision::Escalate {
            reason: EscalationReason::Rule4RandomAuditSample {
                proposed_action: top_action,
            },
            output,
        };
    }

    ArbitrationDecision::Autonomous {
        action: top_action,
        output,
    }
}

/// 共形预测（APS + Online ACI）+ 集成分歧认知不确定性增强版仲裁（WP-Q）：
/// 先检查规则 1 / 信任失效 / 规则 3（不可妥协硬线），再用共形预测集 `|set| != 1` 与
/// 认知分歧替代拍脑袋 softmax 阈值，决定是否升级 Layer 2。
#[allow(clippy::too_many_arguments)]
pub fn arbitrate_with_conformal(
    output: HabitOutput,
    cfg: &ArbitrationConfig,
    trust: &HabitTrustState,
    space_id: &SpaceId,
    now_ms: i64,
    calibrator: &mut super::conformal::AdaptiveConformalCalibrator,
    epistemic_disagreement: f64,
    high_epistemic: bool,
    sampler: &mut AuditSampler,
) -> (
    ArbitrationDecision,
    super::conformal::ConformalPredictionSet,
) {
    let pred_set = calibrator.predict_set(&output.probs);
    let (top_action, _) = output.top_action();

    if top_action == HabitAction::NeedSpeakOrUnderstand {
        return (
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule1NeedsSpeechOrUnderstanding,
                output,
            },
            pred_set,
        );
    }

    let volatility = trust.volatility_at(space_id, now_ms);
    if let Some(reason) = trust.active_invalidation(space_id, now_ms)
        && !matches!(top_action, HabitAction::Silent)
    {
        return (
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule2HabitInvalidated {
                    volatility,
                    reason: reason.to_string(),
                },
                output,
            },
            pred_set,
        );
    }

    // 规则 2（统计保证升级版）：共形预测集含多个合法动作 / 空集，或认知分歧显著偏高
    if pred_set.should_escalate || high_epistemic {
        return (
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule2ConformalOrEpistemic {
                    set_size: pred_set.set_size,
                    alpha_t: pred_set.alpha_t,
                    epistemic_disagreement,
                },
                output,
            },
            pred_set,
        );
    }

    if output.consequence > cfg.max_autonomous_consequence {
        return (
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule3ConsequenceAboveThreshold {
                    action: top_action,
                    consequence: output.consequence,
                    max_allowed: cfg.max_autonomous_consequence,
                },
                output,
            },
            pred_set,
        );
    }

    if sampler.should_audit(cfg.audit_sample_rate) {
        return (
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule4RandomAuditSample {
                    proposed_action: top_action,
                },
                output,
            },
            pred_set,
        );
    }

    (
        ArbitrationDecision::Autonomous {
            action: top_action,
            output,
        },
        pred_set,
    )
}

// ============================================================================
// 1) 程序性记忆缓存（表情 + 历史缓存固定短附和，绝不生成新文本）
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProceduralKind {
    Sticker,
    ShortAck,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProceduralEntry {
    pub id: u64,
    /// 旧快照没有来源，保留记录但不允许被命中。
    #[serde(default)]
    pub source_space: Option<SpaceId>,
    #[serde(default)]
    pub source_speaker: Option<PrincipalId>,
    /// 仅新的、通过校验的生成结果可刷新寿命，缓存命中不续期。
    #[serde(default)]
    pub learned_at_ms: Option<i64>,
    pub cue_tag: String,
    pub kind: ProceduralKind,
    pub content: String,
    pub usage_count: u32,
    pub last_used_ms: Option<i64>,
    pub invalidated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProceduralCacheConfig {
    /// 同房同人的短附和最长复用时间。缺来源、过期或时钟倒退均回落普通动作。
    pub entry_ttl_ms: i64,
    /// 是否允许 Layer 1 直接发出历史缓存短附和（2026-12-18 拍板：表情 + 历史缓存固定短附和）。
    pub allow_cached_short_ack: bool,
    /// 允许沉淀进程序性记忆的最大字符数（确保仅为短附和，不缓存长文本/新内容）。
    pub max_cached_chars: usize,
    /// 单群每小时通过程序性记忆直出的硬上限，防止单调复读。
    pub max_cached_outputs_per_space_per_hour: u32,
    /// 同条目在同一空间内的防重复冷却时间（默认 15 分钟）。
    pub entry_repeat_cooldown_ms: i64,
}

impl Default for ProceduralCacheConfig {
    fn default() -> Self {
        Self {
            entry_ttl_ms: 24 * HOUR_MS,
            allow_cached_short_ack: true,
            max_cached_chars: 12,
            max_cached_outputs_per_space_per_hour: 2,
            entry_repeat_cooldown_ms: 15 * 60_000,
        }
    }
}

/// 程序性记忆缓存：只从芸汐自己过去经 Layer 2 发出且通过 Layer 0 的短附和/表情沉淀。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProceduralMemoryCache {
    pub next_id: u64,
    pub entries: Vec<ProceduralEntry>,
    /// 每空间最近 1 小时内使用缓存直出的时间戳。
    pub space_usage_timestamps: BTreeMap<SpaceId, VecDeque<i64>>,
    /// `(space_id, entry_id) -> last_used_ms`，避免同群短期复读同一句。
    // JSON 不能编码复合对象键。旧版唯一可写出的空表 {} 仍能直接加载。
    #[serde(default)]
    pub space_entry_last_used: BTreeMap<SpaceId, BTreeMap<u64, i64>>,
}

impl ProceduralMemoryCache {
    /// 从芸汐自己过去真实发出的输出中沉淀短附和或表情；拒绝长句、问句、URL 与舞台说明。
    #[allow(clippy::too_many_arguments)]
    pub fn learn_from_self_output(
        &mut self,
        space_id: &SpaceId,
        speaker_id: &PrincipalId,
        cue_tag: &str,
        kind: ProceduralKind,
        content: &str,
        now_ms: i64,
        cfg: &ProceduralCacheConfig,
    ) -> bool {
        let trimmed = content.trim();
        if trimmed.is_empty()
            || cue_tag.trim().is_empty()
            || trimmed.chars().count() > cfg.max_cached_chars
            || is_stage_direction_or_tool_leak(trimmed)
            || trimmed.contains('?')
            || trimmed.contains('？')
            || trimmed.contains("http://")
            || trimmed.contains("https://")
        {
            return false;
        }
        if let Some(existing) = self.entries.iter_mut().find(|e| {
            e.source_space.as_ref() == Some(space_id)
                && e.source_speaker.as_ref() == Some(speaker_id)
                && e.cue_tag == cue_tag
                && e.kind == kind
                && e.content == trimmed
        }) {
            // 若曾被主人明确纠正作废，不静默复活。
            if existing.invalidated {
                return false;
            }
            existing.learned_at_ms = Some(now_ms);
            return true;
        }
        if self.entries.len() >= MAX_PROCEDURAL_ENTRIES {
            // 优先淘汰已失效、无来源或过期的条目。
            let pos = self
                .entries
                .iter()
                .position(|e| {
                    e.invalidated
                        || e.source_space.is_none()
                        || e.source_speaker.is_none()
                        || e.learned_at_ms
                            .is_none_or(|at| now_ms.saturating_sub(at) >= cfg.entry_ttl_ms)
                })
                .unwrap_or(0);
            let evicted = self.entries.remove(pos);
            if let Some(room) = evicted.source_space
                && let Some(cooldowns) = self.space_entry_last_used.get_mut(&room)
            {
                cooldowns.remove(&evicted.id);
                if cooldowns.is_empty() {
                    self.space_entry_last_used.remove(&room);
                }
            }
        }
        self.next_id = self.next_id.saturating_add(1);
        self.entries.push(ProceduralEntry {
            id: self.next_id,
            source_space: Some(space_id.clone()),
            source_speaker: Some(speaker_id.clone()),
            learned_at_ms: Some(now_ms),
            cue_tag: cue_tag.to_string(),
            kind,
            content: trimmed.to_string(),
            usage_count: 0,
            last_used_ms: None,
            invalidated: false,
        });
        true
    }

    /// 挑选一条当前空间可用、未失效、未超每小时上限且未在防重复冷却期的缓存短附和。
    pub fn pick_short_ack(
        &mut self,
        cue_tag: &str,
        space_id: &SpaceId,
        speaker_id: &PrincipalId,
        now_ms: i64,
        cfg: &ProceduralCacheConfig,
    ) -> Option<ProceduralEntry> {
        if !cfg.allow_cached_short_ack {
            return None;
        }
        if cfg.max_cached_outputs_per_space_per_hour == 0 {
            return None;
        }
        if let Some(history) = self.space_usage_timestamps.get_mut(space_id) {
            while history
                .front()
                .is_some_and(|t| now_ms.saturating_sub(*t) >= HOUR_MS)
            {
                history.pop_front();
            }
            if history.len() as u32 >= cfg.max_cached_outputs_per_space_per_hour {
                return None;
            }
        }

        // 选择匹配 cue_tag 且最久未用、不在防重复冷却期内的条目。
        let chosen_idx = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                !e.invalidated
                    && e.learned_at_ms.is_some_and(|at| {
                        now_ms >= at && now_ms.saturating_sub(at) < cfg.entry_ttl_ms
                    })
                    && e.source_space.as_ref() == Some(space_id)
                    && e.source_speaker.as_ref() == Some(speaker_id)
                    && e.kind == ProceduralKind::ShortAck
                    && e.cue_tag == cue_tag
                    && self
                        .space_entry_last_used
                        .get(space_id)
                        .and_then(|cooldowns| cooldowns.get(&e.id))
                        .is_none_or(|&t| now_ms.saturating_sub(t) >= cfg.entry_repeat_cooldown_ms)
            })
            .min_by_key(|(_, e)| (e.last_used_ms.unwrap_or(i64::MIN), e.usage_count))
            .map(|(idx, _)| idx)?;

        let entry = &mut self.entries[chosen_idx];
        entry.usage_count = entry.usage_count.saturating_add(1);
        entry.last_used_ms = Some(now_ms);
        let cloned = entry.clone();
        self.space_usage_timestamps
            .entry(space_id.clone())
            .or_default()
            .push_back(now_ms);
        self.space_entry_last_used
            .entry(space_id.clone())
            .or_default()
            .insert(cloned.id, now_ms);
        Some(cloned)
    }

    /// 擦除房间时一并清理可复用的文字与限频记录。
    pub fn purge_space(&mut self, space: &SpaceId) {
        self.entries
            .retain(|e| e.source_space.as_ref() != Some(space));
        self.space_usage_timestamps.remove(space);
        self.space_entry_last_used.remove(space);
    }

    /// 主人纠正或被嫌吵时，立即令指定线索（或全部短附和）缓存失效。
    pub fn invalidate(&mut self, space: Option<&SpaceId>, cue_tag: Option<&str>) -> usize {
        let mut count = 0usize;
        for e in &mut self.entries {
            if !e.invalidated
                && space.is_none_or(|s| e.source_space.as_ref() == Some(s))
                && cue_tag.is_none_or(|tag| e.cue_tag == tag)
            {
                e.invalidated = true;
                count += 1;
            }
        }
        count
    }
}

// ============================================================================
// 2) 环境波动率与主人纠正即时失效（HabitTrustState）
// ============================================================================

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpaceTrustRecord {
    pub volatility: f64,
    pub updated_at_ms: i64,
    pub invalidated_until_ms: Option<i64>,
    pub invalidation_reason: Option<String>,
}

/// 跨空间习惯信任状态：波动率平滑衰减 + 主人明确纠正立即触发失效窗。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HabitTrustState {
    pub spaces: BTreeMap<SpaceId, SpaceTrustRecord>,
    pub global_invalidated_until_ms: Option<i64>,
    pub global_invalidation_reason: Option<String>,
}

impl HabitTrustState {
    fn decayed(val: f64, dt_ms: i64) -> f64 {
        if dt_ms <= 0 {
            val.clamp(0.0, 1.0)
        } else {
            (val * (-(dt_ms as f64) / VOLATILITY_HALF_LIFE_MS).exp2()).clamp(0.0, 1.0)
        }
    }

    pub fn volatility_at(&self, space_id: &SpaceId, now_ms: i64) -> f64 {
        self.spaces.get(space_id).map_or(0.0, |rec| {
            Self::decayed(rec.volatility, now_ms.saturating_sub(rec.updated_at_ms))
        })
    }

    pub fn bump_volatility(&mut self, space_id: &SpaceId, delta: f64, now_ms: i64) {
        let rec = self.spaces.entry(space_id.clone()).or_default();
        let cur = Self::decayed(rec.volatility, now_ms.saturating_sub(rec.updated_at_ms));
        rec.volatility = (cur + delta).clamp(0.0, 1.0);
        rec.updated_at_ms = now_ms;
    }

    pub fn calm_volatility(&mut self, space_id: &SpaceId, factor: f64, now_ms: i64) {
        let rec = self.spaces.entry(space_id.clone()).or_default();
        let cur = Self::decayed(rec.volatility, now_ms.saturating_sub(rec.updated_at_ms));
        rec.volatility = (cur * factor.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        rec.updated_at_ms = now_ms;
    }

    /// 主人明确纠正：立即令指定空间（或全局）的自主习惯失效 `cooldown_ms` 并拉高波动率。
    pub fn invalidate_immediately(
        &mut self,
        space_id: Option<&SpaceId>,
        reason: impl Into<String>,
        cooldown_ms: i64,
        now_ms: i64,
    ) {
        let reason_s = reason.into();
        let until = now_ms.saturating_add(cooldown_ms.max(60_000));
        match space_id {
            Some(sid) => {
                let rec = self.spaces.entry(sid.clone()).or_default();
                let cur = Self::decayed(rec.volatility, now_ms.saturating_sub(rec.updated_at_ms));
                rec.volatility = cur.max(0.85);
                rec.updated_at_ms = now_ms;
                rec.invalidated_until_ms = Some(until);
                rec.invalidation_reason = Some(reason_s);
            }
            None => {
                self.global_invalidated_until_ms = Some(until);
                self.global_invalidation_reason = Some(reason_s);
            }
        }
    }

    pub fn active_invalidation(&self, space_id: &SpaceId, now_ms: i64) -> Option<&str> {
        if let Some(until) = self.global_invalidated_until_ms
            && now_ms < until
        {
            return self
                .global_invalidation_reason
                .as_deref()
                .or(Some("主人纠正全局习惯失效"));
        }
        if let Some(rec) = self.spaces.get(space_id)
            && let Some(until) = rec.invalidated_until_ms
            && now_ms < until
        {
            return rec
                .invalidation_reason
                .as_deref()
                .or(Some("主人纠正该空间习惯失效"));
        }
        None
    }
}

// ============================================================================
// 3) 全量 Layer 2 自蒸馏样本流 + 后续回执/被嫌吵自动纠偏（严格脱敏、按许可采集）
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistillationSource {
    /// WP-F / WP-G 离线合成回放与隔离影子对拍。
    SyntheticOrShadow,
    /// 真实 QQ 事件流（必须命中逐群显式许可名单才允许记录）。
    LiveAuthorized,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DistillationConsent {
    pub allow_synthetic_and_shadow: bool,
    /// 结构化蒸馏与决策概率采集许可，不包含正文或在线学习。
    pub allowed_live_spaces: BTreeSet<SpaceId>,
    /// 正文偏好（SFT / KTO / DPO）存储许可。
    pub allowed_content_spaces: BTreeSet<SpaceId>,
    /// 允许在线更新和回放，含正文的训练还须有正文许可。
    pub allowed_online_spaces: BTreeSet<SpaceId>,
    /// 导出还要检查对应的采集许可和样本来源。
    pub allowed_export_spaces: BTreeSet<SpaceId>,
}

impl Default for DistillationConsent {
    fn default() -> Self {
        Self {
            allow_synthetic_and_shadow: true,
            allowed_live_spaces: BTreeSet::new(),
            allowed_content_spaces: BTreeSet::new(),
            allowed_online_spaces: BTreeSet::new(),
            allowed_export_spaces: BTreeSet::new(),
        }
    }
}

impl DistillationConsent {
    pub fn allows_content(&self, space: &SpaceId) -> bool {
        self.allowed_content_spaces.contains(space)
    }

    pub fn allows_online(&self, space: &SpaceId) -> bool {
        self.allowed_online_spaces.contains(space)
    }

    pub fn allows_text_training(&self, space: &SpaceId) -> bool {
        self.allows_content(space) && self.allows_online(space)
    }

    pub fn allows_export(&self, space: &SpaceId) -> bool {
        self.allowed_export_spaces.contains(space)
    }

    pub fn allows(&self, source: DistillationSource, space_id: &SpaceId) -> bool {
        match source {
            DistillationSource::SyntheticOrShadow => self.allow_synthetic_and_shadow,
            DistillationSource::LiveAuthorized => self.allowed_live_spaces.contains(space_id),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistillationFeedback {
    Pending,
    PositiveReciprocal,
    ReceiptFailed,
    ToldTooNoisy,
    OwnerCorrected,
}

/// 脱敏自蒸馏训练样本：只保存结构特征、脱敏逐轮 token 序列、动作标签与后续回执纠偏，绝不存消息正文与原始用户 ID。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SelfDistillationSample {
    pub sample_id: u64,
    pub at_ms: i64,
    pub space_tag_hash: u64,
    /// 只有明确记录情境与参与者分组的离线数据才可用于隔离评估。
    /// 不从原文、昵称或线上账号反推缺失分组。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_group: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participant_group: Option<u64>,
    pub source: DistillationSource,
    pub feature_vector: [f32; HABIT_FEATURE_DIM],
    #[serde(default)]
    pub turn_sequence: Vec<[f32; TURN_TOKEN_DIM]>,
    pub layer1_probs: Option<[f64; HABIT_ACTION_COUNT]>,
    pub layer2_action: HabitAction,
    pub was_audit_sample: bool,
    pub feedback: DistillationFeedback,
    pub feedback_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SelfDistillationBuffer {
    pub next_id: u64,
    pub recorded_total: u64,
    pub feedback_backfilled_total: u64,
    pub samples: VecDeque<SelfDistillationSample>,
    /// 记录每空间最近一条待纠偏样本 `(sample_id, at_ms)`，用于 5 分钟内回填回执/被嫌吵。
    pub latest_by_space: BTreeMap<SpaceId, (u64, i64)>,
}

impl SelfDistillationBuffer {
    pub fn purge_space(&mut self, space: &SpaceId) {
        let hash = hash_space_tag(&space.0);
        self.samples.retain(|s| s.space_tag_hash != hash);
        self.latest_by_space.remove(space);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        space_id: &SpaceId,
        source: DistillationSource,
        consent: &DistillationConsent,
        feature_vector: [f32; HABIT_FEATURE_DIM],
        layer1_probs: Option<[f64; HABIT_ACTION_COUNT]>,
        layer2_action: HabitAction,
        was_audit_sample: bool,
        at_ms: i64,
    ) -> Option<u64> {
        if !consent.allows(source, space_id) {
            return None;
        }
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.recorded_total = self.recorded_total.saturating_add(1);
        if self.samples.len() >= MAX_DISTILLATION_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(SelfDistillationSample {
            sample_id: id,
            at_ms,
            space_tag_hash: hash_space_tag(&space_id.0),
            scene_group: None,
            participant_group: None,
            source,
            feature_vector,
            turn_sequence: Vec::new(),
            layer1_probs,
            layer2_action,
            was_audit_sample,
            feedback: DistillationFeedback::Pending,
            feedback_at_ms: None,
        });
        self.latest_by_space.insert(space_id.clone(), (id, at_ms));
        Some(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_with_sequence(
        &mut self,
        space_id: &SpaceId,
        source: DistillationSource,
        consent: &DistillationConsent,
        feature_vector: [f32; HABIT_FEATURE_DIM],
        turn_sequence: Vec<[f32; TURN_TOKEN_DIM]>,
        layer1_probs: Option<[f64; HABIT_ACTION_COUNT]>,
        layer2_action: HabitAction,
        was_audit_sample: bool,
        at_ms: i64,
    ) -> Option<u64> {
        let id = self.record(
            space_id,
            source,
            consent,
            feature_vector,
            layer1_probs,
            layer2_action,
            was_audit_sample,
            at_ms,
        )?;
        if let Some(last) = self.samples.back_mut()
            && last.sample_id == id
        {
            last.turn_sequence = turn_sequence;
        }
        Some(id)
    }

    /// 在 5 分钟关联窗内为该空间最近一条 Layer 2 决策样本回填真实反馈（双向接话/失败回执/被嫌吵/主人纠正）。
    pub fn backfill_feedback(
        &mut self,
        space_id: &SpaceId,
        feedback: DistillationFeedback,
        now_ms: i64,
        source: DistillationSource,
        consent: &DistillationConsent,
    ) -> bool {
        if !consent.allows(source, space_id) {
            return false;
        }
        let Some(&(sample_id, recorded_at)) = self.latest_by_space.get(space_id) else {
            return false;
        };
        if now_ms < recorded_at || now_ms - recorded_at > 5 * 60_000 {
            return false;
        }
        if let Some(sample) = self
            .samples
            .iter_mut()
            .rev()
            .find(|s| s.sample_id == sample_id && s.source == source)
        {
            // 负面纠正可覆盖先前的 Pending/Positive，正面只覆盖 Pending。
            let can_update = sample.feedback == DistillationFeedback::Pending
                || !matches!(feedback, DistillationFeedback::PositiveReciprocal);
            if can_update {
                if sample.feedback == DistillationFeedback::Pending {
                    self.feedback_backfilled_total =
                        self.feedback_backfilled_total.saturating_add(1);
                }
                sample.feedback = feedback;
                sample.feedback_at_ms = Some(now_ms);
                return true;
            }
        }
        false
    }
}

fn hash_space_tag(space_key: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in space_key.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arbitration_enforces_all_four_rules_in_order() {
        let cfg = ArbitrationConfig {
            audit_sample_rate: 0.0,
            ..ArbitrationConfig::default()
        };
        let mut sampler = AuditSampler::new(42);

        // Rule 1: NeedSpeakOrUnderstand
        let out1 = HabitOutput::from_logits([-1.0, -2.0, -2.0, -2.0, -3.0, 4.5], 0.95, None, "r1");
        assert!(matches!(
            arbitrate(out1, &cfg, &mut sampler),
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule1NeedsSpeechOrUnderstanding,
                ..
            }
        ));

        // Rule 2a: high entropy
        let out2a = HabitOutput::from_logits([0.2, 0.1, 0.1, 0.1, 0.0, 0.1], 0.95, None, "r2a");
        assert!(matches!(
            arbitrate(out2a, &cfg, &mut sampler),
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule2UncertainOrOod { .. },
                ..
            }
        ));

        // Rule 2b: OOD low familiarity
        let out2b =
            HabitOutput::from_logits([5.0, -2.0, -2.0, -2.0, -3.0, -2.0], 0.20, None, "r2b");
        assert!(matches!(
            arbitrate(out2b, &cfg, &mut sampler),
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule2UncertainOrOod { .. },
                ..
            }
        ));

        // Rule 3: consequence above threshold (DomainTool defaults to Medium > Low)
        let out3 = HabitOutput::from_logits([-2.0, -2.0, -2.0, -2.0, 5.0, -2.0], 0.95, None, "r3");
        assert!(matches!(
            arbitrate(out3, &cfg, &mut sampler),
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule3ConsequenceAboveThreshold {
                    consequence: ConsequenceLevel::Medium,
                    ..
                },
                ..
            }
        ));

        // Rule 4: random audit sampling
        let cfg_audit = ArbitrationConfig {
            audit_sample_rate: 1.0,
            ..ArbitrationConfig::default()
        };
        let out4 = HabitOutput::from_logits([5.0, -2.0, -2.0, -2.0, -3.0, -2.0], 0.95, None, "r4");
        assert!(matches!(
            arbitrate(out4, &cfg_audit, &mut sampler),
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule4RandomAuditSample {
                    proposed_action: HabitAction::Silent
                },
                ..
            }
        ));
    }

    #[test]
    fn audit_sampler_hits_expected_5_to_10_percent_band() {
        let mut sampler = AuditSampler::new(20261218);
        let n = 10_000;
        let hits = (0..n).filter(|_| sampler.should_audit(0.08)).count();
        let rate = hits as f64 / n as f64;
        assert!(
            (0.065..=0.095).contains(&rate),
            "expected ~0.08 audit rate, got {rate:.4}"
        );
    }
}
