//! 表达冲动与"说不说、什么时候说"的判定。
//!
//! **这是本次演进里最重要的一条边界**：`yunxi-core` 决定她**是否表达**，
//! 模型只决定**如何表达**。在它之前，一次入站消息要不要回话，最终是由模型
//! 在 `DecisionDisposition` 里自己填的；Core 只提供一条"基线"，模型可以不听。
//! 那等于把"她想不想说话"外包给了语言模型。
//!
//! 本模块把这件事拿回来，做成一条可测、可解释、可配置的判定：
//!
//! ```text
//! Event → Attention → Appraisal（六项冲动 + 社交风险）→ Decision
//!                                                      ├─ Speak → 才调用模型
//!                                                      ├─ Wait  → 落成未结之事
//!                                                      └─ Silence → 模型一次都不调用
//! ```
//!
//! ## 三种"不说话"必须分得开
//!
//! 把三者压成 `impulse < threshold` 是这套设计最容易犯的错：
//!
//! 1. [`ExpressionSilenceReason::NoImpulse`]——**她压根没想说什么**（"哈哈哈"）；
//! 2. [`ExpressionSilenceReason::Suppressed`]——**她很想说，但现在的场合不适合**；
//! 3. [`ExpressionWaitReason`]——**她想说，而且会说，只是不是现在**，于是它变成
//!    一件未结之事，在未来的某个时刻重新回到她眼前。
//!
//! 三种情况的后续行为完全不同：第一种应当尽快忘掉，第三种必须跨时间活下来。
//!
//! ## 冲动不是一个神秘总分
//!
//! [`ExpressionDrive`] 的六项各自有明确的来源（情绪 / 关系 / 未结之事 / 知觉），
//! 它们怎么合成冲动由 [`ExpressionWeights`] 决定，而每个数字都在
//! [`CognitiveParameters`] 里有名字和口径。散在各处的 `score += 0.17` 才是要避免的东西。

use crate::attention::AttentionResult;
use crate::executive::ExpectationId;
use crate::goal::Goal;
use crate::identity::{ConversationId, EventId, OpenLoopId, PersonId};
use crate::memory::EncodingTuning;
use crate::open_loop::{OpenLoopActivation, OpenLoopTuning};
use crate::planner::{AffectState, AffectTuning, RelationState};
use crate::prediction::ExpectationTuning;
use crate::working_state::ConversationSnapshot;
use crate::{SelfModelSnapshot, TraitName};
use crate::{SpeakTarget, WorldEvent, WorldEventKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

/// 一次判定里最多带几条"她本来就想提的事"。
pub const MAX_BRIEF_MUST_ADDRESS: usize = 3;
/// 每条最多这么多个字符。
pub const MAX_BRIEF_LINE_CHARS: usize = 160;

/// 她开口的理由。平台无关，且与 [`crate::ProactiveMotive`] 共用同一套词汇。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionMotive {
    /// 回应当前这条消息。
    Reply,
    /// 把一件未结之事接上（"你昨天说的那件事"）。
    FollowUp,
    /// 主动关心。
    CheckIn,
    /// 分享。
    Share,
    /// 对刚发生的事作出反应。
    React,
    /// 好奇。
    Curiosity,
}

impl ExpressionMotive {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reply => "reply",
            Self::FollowUp => "follow_up",
            Self::CheckIn => "check_in",
            Self::Share => "share",
            Self::React => "react",
            Self::Curiosity => "curiosity",
        }
    }

    /// 主动接触的那几种动机折成已有的动机词汇；纯粹回应没有对应项。
    #[must_use]
    pub const fn proactive_motive(self) -> Option<crate::ProactiveMotive> {
        match self {
            Self::Reply => None,
            Self::FollowUp => Some(crate::ProactiveMotive::FollowUp),
            Self::CheckIn => Some(crate::ProactiveMotive::CheckIn),
            Self::Share => Some(crate::ProactiveMotive::Share),
            Self::React => Some(crate::ProactiveMotive::React),
            Self::Curiosity => Some(crate::ProactiveMotive::Curiosity),
        }
    }

    /// 中文口径，给提示词里的"她为什么想说"用。
    ///
    /// 放在 Core 而不是宿主：这七种动机是 Core 的**封闭词汇**，换一个宿主不该换
    /// 一套说法。宿主只负责把它放进自己的措辞里（与 `profile_lines` 同一条分工）。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reply => "回应她刚看到的这条消息",
            Self::FollowUp => "接上一件没说完的事",
            Self::CheckIn => "关心一下对方",
            Self::Share => "想分享点什么",
            Self::React => "对刚发生的事作出反应",
            Self::Curiosity => "好奇",
        }
    }
}

/// 表达要满足的语气约束。它是**从她自己的状态折出来的**，不是提示词里的形容词：
/// 关系冷淡与关系亲近说同一句话，措辞不该一样。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpressionTone {
    /// 亲密度：关系里的好感与舒适度。
    pub warmth: f32,
    /// 克制：张力与社交风险越高，越少说、越轻说。
    pub restraint: f32,
    /// 能量：唤醒度与社交电量。
    pub energy: f32,
}

impl ExpressionTone {
    #[must_use]
    pub fn validate(self) -> bool {
        [self.warmth, self.restraint, self.energy]
            .into_iter()
            .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
    }
}

/// Core 交给模型的那张"发言单"。
///
/// **它是约束，不是建议。** Core 已经决定了她要开口、对谁说、因为什么、
/// 必须提到什么；模型只负责把这些变成她真正会说的那句话。
///
/// # 这份契约的强度（**不要顺手改成"更严"**）
///
/// 绑定是**单向**的，两个方向强度不同，这是 2026-09-19 定下的：
///
/// - [`ExpressionDecision::Silence`] / [`ExpressionDecision::Wait`] → **硬保证**：
///   模型一次都不会被调用。Core 说不需要她说话，就没有"再问一句模型"这回事。
/// - `Speak` → **入场券，不是命令**：模型拿到这张发言单，仍然可以在计划里返回
///   `Noop`。它可以这么做，因为它看得见比本判定更多的东西（记忆召回、心智快照、
///   工具结果）；表达闸门读的是有界的当下状态，不是全部上下文。
///
/// 但"Core 说她要开口、而计划里一个字都没有"这处矛盾**必须留下痕迹**：runtime
/// 会把它记成 [`crate::ExecutiveReasonTag::ExpressionDropped`]。所以它是被容忍的
/// 分歧，不是被忽略的分歧。
///
/// 什么时候才该把它升级成硬约束（Core 判了开口就不接受空计划）：当统计显示
/// `ExpressionDropped` 频繁出现、且逐条看下来模型都判错了的时候。在那之前，
/// 强制执行会把一个"模型知道得更多"的正确判断变成一次静默失败。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpressionBrief {
    motive: ExpressionMotive,
    target: SpeakTarget,
    urgency: f32,
    impulse: f32,
    tone: ExpressionTone,
    must_address: Vec<String>,
}

impl ExpressionBrief {
    #[must_use]
    pub const fn motive(&self) -> ExpressionMotive {
        self.motive
    }

    #[must_use]
    pub const fn target(&self) -> SpeakTarget {
        self.target
    }

    #[must_use]
    pub const fn urgency(&self) -> f32 {
        self.urgency
    }

    /// 她此刻有多想说（`0..=1`）。不是"应该说"，是"想说"。
    #[must_use]
    pub const fn impulse(&self) -> f32 {
        self.impulse
    }

    #[must_use]
    pub const fn tone(&self) -> ExpressionTone {
        self.tone
    }

    /// 这一轮她本来就打算提的事（未结之事 / 刚被打中的预测误差），有界。
    #[must_use]
    pub fn must_address(&self) -> &[String] {
        &self.must_address
    }

    #[must_use]
    pub const fn conversation_id(&self) -> Option<ConversationId> {
        match self.target {
            SpeakTarget::Conversation(id) => Some(id),
            SpeakTarget::Person(_) => None,
        }
    }

    #[must_use]
    pub const fn person_id(&self) -> Option<PersonId> {
        match self.target {
            SpeakTarget::Conversation(_) => None,
            SpeakTarget::Person(id) => Some(id),
        }
    }

    /// 把这张发言单渲染成**有界的约束行**，供提示词使用。
    ///
    /// # 它是什么，不是什么（照抄本类型的契约，别在这里加码）
    ///
    /// 这是**约束**，不是替模型做决定：Core 已经定了她要说、对谁说、因为什么、
    /// 必须提到什么；模型只负责把这些变成她真正会说的那句话，**并且仍然可以在
    /// 计划里返回 `Noop`**——发言单是入场券，不是命令。所以下面每一行都只描述
    /// "真要说的时候要满足什么"，没有一行能读成"必须开口"。
    ///
    /// 形状由 Core 定（几条、每条多长），宿主只负责加自己的措辞——与
    /// [`crate::memory::profile_lines`] 同一条分工。这也是这张单子以前**生产零读者**
    /// 的修法：不是把它降级成审计字段，而是让宿主真的把它念给模型听。
    ///
    /// 行数上界：3 条固定行 + `must_address`（本身已在 [`Self`] 构造时有界）。
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(3 + self.must_address.len());
        lines.push(format!("动机：{}", self.motive.label()));
        lines.push(format!(
            "想说的程度：想说 {:.2}、该说 {:.2}（都是 0..1，不是必须开口）",
            self.impulse.clamp(0.0, 1.0),
            self.urgency.clamp(0.0, 1.0),
        ));
        lines.push(format!(
            "语气：亲近 {:.2}、克制 {:.2}、精神 {:.2}（都是 0..1）",
            self.tone.warmth.clamp(0.0, 1.0),
            self.tone.restraint.clamp(0.0, 1.0),
            self.tone.energy.clamp(0.0, 1.0),
        ));
        for item in &self.must_address {
            let line = bounded_line(item);
            if !line.is_empty() {
                lines.push(format!("本来就想提：{line}"));
            }
        }
        lines
    }
}

/// 表达冲动的六个来源。每一项都在 `0..=1`。
///
/// 分开写而不是直接给一个总分，是为了让"她为什么想说"永远能回答：
/// 是社交电量满了（`social_need`）、好奇（`curiosity`）、情绪上来了
/// （`emotional_pressure`）、这话确实是对她说的（`relevance`）、
/// 还是有一件没闭合的事在拽她（`unresolved`）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpressionDrive {
    pub social_need: f32,
    pub curiosity: f32,
    pub emotional_pressure: f32,
    pub relevance: f32,
    pub unresolved: f32,
    pub expected_value: f32,
}

impl ExpressionDrive {
    #[must_use]
    pub fn validate(self) -> bool {
        [
            self.social_need,
            self.curiosity,
            self.emotional_pressure,
            self.relevance,
            self.unresolved,
            self.expected_value,
        ]
        .into_iter()
        .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
    }

    /// 按权重折成冲动。权重由调用方给出，本类型不藏默认值。
    #[must_use]
    pub fn impulse(self, weights: ExpressionWeights) -> f32 {
        if !self.validate() || !weights.validate() {
            return 0.0;
        }
        (self.social_need * weights.social_need
            + self.curiosity * weights.curiosity
            + self.emotional_pressure * weights.emotional_pressure
            + self.relevance * weights.relevance
            + self.unresolved * weights.unresolved
            + self.expected_value * weights.expected_value)
            .clamp(0.0, 1.0)
    }
}

/// 六项冲动因子的权重。**和必须是 1**，否则"冲动落在 `0..=1`"只是碰巧成立。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpressionWeights {
    pub social_need: f32,
    pub curiosity: f32,
    pub emotional_pressure: f32,
    pub relevance: f32,
    pub unresolved: f32,
    pub expected_value: f32,
}

impl Default for ExpressionWeights {
    /// 口径：**"这话是不是对她说的"最重，其次才是她自己的状态。**
    ///
    /// 一个社交电量满格、情绪高涨但她根本没被搭理的场合，不该比一句
    /// 直接冲她来的平淡问话更容易让她开口。所以 `relevance` 占 0.28；
    /// 六项里的三项状态量（社交 / 情绪 / 未结）合计 0.52，构成"她自己的
    /// 推力"；`expected_value` 只占 0.08——它是**刹车与油门之外的配平**，
    /// 不该单独把任何一次判定推向开口。
    fn default() -> Self {
        Self {
            social_need: 0.18,
            curiosity: 0.12,
            emotional_pressure: 0.18,
            relevance: 0.28,
            unresolved: 0.16,
            expected_value: 0.08,
        }
    }
}

impl ExpressionWeights {
    #[must_use]
    pub fn sum(self) -> f32 {
        self.social_need
            + self.curiosity
            + self.emotional_pressure
            + self.relevance
            + self.unresolved
            + self.expected_value
    }

    #[must_use]
    pub fn validate(self) -> bool {
        let values = [
            self.social_need,
            self.curiosity,
            self.emotional_pressure,
            self.relevance,
            self.unresolved,
            self.expected_value,
        ];
        values
            .into_iter()
            .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
            && (self.sum() - 1.0).abs() <= 1e-4
    }
}

/// 社交风险的四个来源。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpressionRiskWeights {
    /// 关系里的张力（吵过架、被呛过）。
    pub tension: f32,
    /// 公开场合的暴露度（群聊减去她在这个群里的舒适度）。
    pub public_exposure: f32,
    /// 陌生人程度（不熟的人面前更收敛）。
    pub unfamiliarity: f32,
    /// 刚说过话（同一会话里的重复开口）。
    pub repetition: f32,
}

impl Default for ExpressionRiskWeights {
    fn default() -> Self {
        Self {
            tension: 0.4,
            public_exposure: 0.25,
            unfamiliarity: 0.2,
            repetition: 0.15,
        }
    }
}

impl ExpressionRiskWeights {
    #[must_use]
    pub fn sum(self) -> f32 {
        self.tension + self.public_exposure + self.unfamiliarity + self.repetition
    }

    #[must_use]
    pub fn validate(self) -> bool {
        let values = [
            self.tension,
            self.public_exposure,
            self.unfamiliarity,
            self.repetition,
        ];
        values
            .into_iter()
            .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
            && (self.sum() - 1.0).abs() <= 1e-4
    }
}

/// 知觉档位折成"相关性"的那张表。
///
/// 这张表是**分档绑定**的落点：`MustHandle`（私聊、点名、回她、明确要求、
/// 停）意味着 Core 已经判过"这条是给她的"，所以它的相关性下限很高——只有
/// 明确抑制或社交风险压制才压得住。而 `Attend` / 旁听必须自己挣来一次开口。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RelevanceTable {
    /// 私聊。
    pub direct_conversation: f32,
    /// 群里点了她的名。
    pub addressed: f32,
    /// 引用/回复她。
    pub reply_to_agent: f32,
    /// 接着她的话说。
    pub continuation: f32,
    /// 明确的请求。
    pub explicit_request: f32,
    /// 要求她停下：仍然算"对她说"，压住它的是 [`ExpressionSilenceReason::ReplyNotAllowed`]。
    pub stop_requested: f32,
    /// 值得关注、但没点名（高优先级的群消息）。
    pub attended: f32,
    /// 旁听。
    pub ambient: f32,
}

impl Default for RelevanceTable {
    /// 口径：**私聊与"要求我停"是 1.0，点名 0.9。** 半心半意地回一句私聊
    /// 和彻底无视它一样糟，所以这一档没有留出犹豫的余地；真正的刹车在
    /// `social_risk` 与 `silence_risk_margin` 那两条上。
    fn default() -> Self {
        Self {
            direct_conversation: 1.0,
            addressed: 0.9,
            reply_to_agent: 0.95,
            continuation: 0.85,
            explicit_request: 0.95,
            stop_requested: 1.0,
            attended: 0.55,
            ambient: 0.15,
        }
    }
}

impl RelevanceTable {
    #[must_use]
    pub fn validate(self) -> bool {
        [
            self.direct_conversation,
            self.addressed,
            self.reply_to_agent,
            self.continuation,
            self.explicit_request,
            self.stop_requested,
            self.attended,
            self.ambient,
        ]
        .into_iter()
        .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
    }
}

/// 认知参数总表。
///
/// 存在的理由就是用户 §15 那条：**不要有散落各处的 magic number。** 每一条
/// 决定"她多容易开口、多容易淡下去"的数字都在这里，有名字、有口径、可注入。
///
/// Core 自己不读配置文件：宿主把配置折成这张表传进来（和
/// [`crate::ProactiveTuning`] 同一个道理），所以判定能在没有配置、没有数据库的
/// 情况下被单测覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CognitiveParameters {
    /// 表达冲动的门槛：低于它就算"她压根没想说什么"。
    pub expression_threshold: f32,
    /// 冲动要超出社交风险多少，才允许真的开口。
    ///
    /// **这一条就是"想说"与"应该说"的分界。** 它是正的，意味着风险不必
    /// 超过冲动就能压住它——场合不合适时，一点点顾虑就够了。
    pub silence_risk_margin: f32,
    /// 旁听（不是冲她来的）时，冲动高到这个数以下就归为
    /// [`ExpressionSilenceReason::NotForHer`]，而不是"她没话说"。
    pub ambient_impulse_ceiling: f32,
    /// 社交电量低于它时，不紧急的事缓一缓而不是硬说。
    pub low_energy_floor: f32,
    /// 紧急到这个程度时，社交电量低也照说。
    pub low_energy_override_urgency: f32,
    /// 缓一缓时，她给自己定的重新考虑时间。
    pub energy_recovery_delay: Duration,
    /// 同一会话里刚说完话之后的静默窗口。
    pub expression_cooldown: Duration,
    pub drive_weights: ExpressionWeights,
    pub risk_weights: ExpressionRiskWeights,
    pub relevance: RelevanceTable,
    /// 情绪价键折算成情绪压力时占多少。
    pub emotional_valence_weight: f32,
    /// 唤醒度折算成情绪压力时占多少。
    pub emotional_arousal_weight: f32,
    /// 开口的期望价值基线（哪怕关系很淡，说话本身也有价值）。
    pub expected_value_base: f32,
    /// 关系越暖，开口的期望价值多多少。
    pub expected_value_warmth: f32,
    /// 社交风险把期望价值折掉多少。
    pub expected_value_risk_discount: f32,
    /// 社交电量在"社交需求"里占多少。
    pub social_need_energy_weight: f32,
    /// 熟悉度在"社交需求"里占多少。
    pub social_need_familiarity_weight: f32,
    /// 这一句是个问题时，好奇多多少。
    pub curiosity_question_bonus: f32,
    /// 主动开口那条路上，"闲了多久"在社交需求里占多少。
    ///
    /// 入站那条路没有这一项（有人跟她说话时，"她多久没说话"不是相关信号）；
    /// 主动那条路有——闲得越久越需要一次连接，这正是 `ProactiveCandidate` 里
    /// `idle_hours` 一直在表达、而在此之前只以"加几分"的形式出现过的东西。
    pub initiative_idle_weight: f32,
    /// 稳定人格倾向对这次判定的影响有多大（`0` = 判定的只有当下状态）。
    ///
    /// 0.4 的口径：**她是谁**解释四成，**她现在怎么样**解释六成。调成 0
    /// 等于让表达判定只做情绪的奴隶；调成 1 等于情绪完全不影响她开不开口——
    /// 两种都是失真。没有自模型时这一项不参与运算（见
    /// [`ExpressionInput::personality`]）。
    pub trait_influence: f32,
    /// 每一条尚未结算的预期贡献多少"未闭合"感。
    pub expectation_pressure_gain: f32,
    /// 念头单独能把 `unresolved` 抬到多高（**必须低于 [`Self::expectation_pressure_gain`]**）。
    ///
    /// 这条上限属于表达判定，不属于念头自己：调用方就算塞进来一个更大的读数，
    /// 也推不过旁听闸门。于是"她在想这件事"**永远不能自己**把一句没点她名的话
    /// 变成值得考虑——它只能在她本来就该考虑这一轮时添一份分量。
    pub thought_pressure_ceiling: f32,
    /// 预期最多贡献到多少（再多也不该压过一件真正被激活的未结之事）。
    pub expectation_pressure_ceiling: f32,
    /// 每一件**未完成的目标**给"未结之事"加多少。
    ///
    /// 与 [`Self::expectation_pressure_gain`] 同形（按件数加、有上限），刻意不按
    /// "离 due 还有多久"分档：目标与预期的区别在于前者没有兑现窗口，一件没有期限
    /// 的长期目标与一件明天到期的目标对她的拉扯是同一档。
    pub goal_pressure_gain: f32,
    /// 目标压力最多把"未结之事"抬到多高。
    pub goal_pressure_ceiling: f32,
    pub open_loop: OpenLoopTuning,
    pub prediction: ExpectationTuning,
    pub memory_encoding: EncodingTuning,
    /// 情绪的时间常数。它**不在判定里用**，放在这里是为了让"她的状态怎么演化"
    /// 只有一个入口——宿主拿到一份 [`CognitiveParameters`] 就够了，不必再去
    /// 别处找那几个半衰期。
    pub affect: AffectTuning,
}

impl Default for CognitiveParameters {
    /// 默认值只是**把此前散落在代码里的常量搬到配置这一侧的起点**，不是推荐值。
    /// 改这里的默认值等于改行为。
    fn default() -> Self {
        Self {
            // 冲动门槛 0.35：低于它的组合是"只有一点点社交需求 + 一点点好奇"，
            // 那正是"哈哈哈"这类旁观噪音的位置。
            expression_threshold: 0.35,
            // 0.12 的正余量：风险不必赢过冲动，只要逼近它就够了。
            silence_risk_margin: 0.12,
            ambient_impulse_ceiling: 0.45,
            low_energy_floor: 0.25,
            low_energy_override_urgency: 0.7,
            energy_recovery_delay: Duration::from_secs(30 * 60),
            // 15 分钟：与 `AutonomyPolicy::group_cooldown` 同量级，取自现有的
            // 会话节奏，而不是另拍一个数。
            expression_cooldown: Duration::from_secs(15 * 60),
            drive_weights: ExpressionWeights::default(),
            risk_weights: ExpressionRiskWeights::default(),
            relevance: RelevanceTable::default(),
            emotional_valence_weight: 0.7,
            emotional_arousal_weight: 0.3,
            expected_value_base: 0.25,
            expected_value_warmth: 0.75,
            expected_value_risk_discount: 0.5,
            social_need_energy_weight: 0.6,
            social_need_familiarity_weight: 0.4,
            curiosity_question_bonus: 0.25,
            initiative_idle_weight: 0.3,
            trait_influence: 0.4,
            expectation_pressure_gain: 0.15,
            thought_pressure_ceiling: 0.1,
            expectation_pressure_ceiling: 0.4,
            goal_pressure_gain: 0.15,
            goal_pressure_ceiling: 0.3,
            open_loop: OpenLoopTuning::default(),
            prediction: ExpectationTuning::default(),
            memory_encoding: EncodingTuning::default(),
            affect: AffectTuning::default(),
        }
    }
}

impl CognitiveParameters {
    pub fn validate(self) -> Result<(), ExpressionConfigError> {
        if !self.drive_weights.validate() {
            return Err(ExpressionConfigError::WeightsNotNormalized {
                field: "drive_weights",
            });
        }
        if !self.risk_weights.validate() {
            return Err(ExpressionConfigError::WeightsNotNormalized {
                field: "risk_weights",
            });
        }
        if !self.relevance.validate() {
            return Err(ExpressionConfigError::OutOfRange { field: "relevance" });
        }
        for (field, value) in [
            ("expression_threshold", self.expression_threshold),
            ("silence_risk_margin", self.silence_risk_margin),
            ("ambient_impulse_ceiling", self.ambient_impulse_ceiling),
            ("low_energy_floor", self.low_energy_floor),
            (
                "low_energy_override_urgency",
                self.low_energy_override_urgency,
            ),
            ("emotional_valence_weight", self.emotional_valence_weight),
            ("emotional_arousal_weight", self.emotional_arousal_weight),
            ("expected_value_base", self.expected_value_base),
            ("expected_value_warmth", self.expected_value_warmth),
            (
                "expected_value_risk_discount",
                self.expected_value_risk_discount,
            ),
            ("social_need_energy_weight", self.social_need_energy_weight),
            (
                "social_need_familiarity_weight",
                self.social_need_familiarity_weight,
            ),
            ("curiosity_question_bonus", self.curiosity_question_bonus),
            ("initiative_idle_weight", self.initiative_idle_weight),
            ("trait_influence", self.trait_influence),
            ("expectation_pressure_gain", self.expectation_pressure_gain),
            ("thought_pressure_ceiling", self.thought_pressure_ceiling),
            (
                "expectation_pressure_ceiling",
                self.expectation_pressure_ceiling,
            ),
            ("goal_pressure_gain", self.goal_pressure_gain),
            ("goal_pressure_ceiling", self.goal_pressure_ceiling),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(ExpressionConfigError::OutOfRange { field });
            }
        }
        if self.energy_recovery_delay.is_zero() {
            return Err(ExpressionConfigError::ZeroDuration {
                field: "energy_recovery_delay",
            });
        }
        self.open_loop
            .validate()
            .map_err(|error| ExpressionConfigError::OpenLoop(error.to_string()))?;
        self.affect
            .validate()
            .map_err(|error| ExpressionConfigError::Affect(error.to_string()))?;
        self.prediction
            .validate()
            .map_err(|error| ExpressionConfigError::Prediction(error.to_string()))?;
        self.memory_encoding
            .validate()
            .map_err(|error| ExpressionConfigError::Encoding(error.to_string()))?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExpressionConfigError {
    #[error("expression parameters `{field}` are outside their supported range")]
    OutOfRange { field: &'static str },
    #[error("expression weights `{field}` must be non-negative and sum to 1")]
    WeightsNotNormalized { field: &'static str },
    #[error("expression parameter `{field}` must be greater than zero")]
    ZeroDuration { field: &'static str },
    #[error("invalid affect tuning: {0}")]
    Affect(String),
    #[error("invalid open-loop tuning: {0}")]
    OpenLoop(String),
    #[error("invalid prediction tuning: {0}")]
    Prediction(String),
    #[error("invalid memory encoding tuning: {0}")]
    Encoding(String),
}

/// 这次判定里出现过的认知理由，只服务诊断与日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionReasonTag {
    /// 私聊。
    DirectConversation,
    /// 群里点了她。
    AddressedToAgent,
    /// 回了她的话。
    ReplyToAgent,
    /// 明确要求。
    ExplicitRequest,
    /// 她刚在这个会话里说过话。
    RecentExpression,
    /// 社交电量低。
    LowSocialEnergy,
    /// 关系里有张力。
    HighTension,
    /// 公开场合。
    PublicAudience,
    /// 刚被现实打过（预测误差还没消退）。
    PredictionError,
    /// 一件未结之事被激活。
    OpenLoopActivated,
    /// 一件未结之事已经到点。
    OpenLoopDue,
    /// 还有没结算的预期。
    ExpectationPending,
    /// 这话不是冲她来的。
    NotAddressed,
    /// 她手上有没做完的目标。
    GoalPending,
    /// 她此刻正想着某件事。
    ThoughtPending,
}

/// 她**稳定的人格倾向**在这一次判定里占的分量。
///
/// 它和 [`AffectState`] 是两样东西，而在此之前表达判定只看得到后者：
///
/// - `affect.curiosity` 是"她**此刻**有多好奇"（小时级状态）；
/// - `curiosity` 是"她**本来**就是个好奇的人"（`SelfTrait::Curiosity`，稳定倾向）。
///
/// 用户 §十一 要的是 `Personality = Identity + 经验 + 当下状态 + …`，而在此之前
/// Core 里恰恰是反的：**决定"要不要说"的那一步看不到她是谁，决定"怎么说"的
/// 那一步（经 `PlannerInput.mind`）反而看得到。** 这个类型把缺口补上。
///
/// `None` 表示"没有自模型"（V1 宿主、空快照、`MindInfluenceMode::Disabled`），
/// 此时判定完全按当下状态走——与今天的行为逐位相同。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PersonalityFactors {
    curiosity: f32,
    playfulness: f32,
    independence: f32,
    empathy: f32,
    directness: f32,
    patience: f32,
    honesty: f32,
}

impl PersonalityFactors {
    /// 从心智快照里的自模型折出来。缺失的倾向按 `0.5`（中性）算——
    /// 一个没写进自模型的维度不该替她表态。
    #[must_use]
    pub fn from_snapshot(snapshot: &SelfModelSnapshot) -> Self {
        let strength_of = |name: TraitName| {
            snapshot
                .traits()
                .iter()
                .find(|personality_trait| personality_trait.name() == name)
                .map_or(0.5, |personality_trait| personality_trait.strength())
                .clamp(0.0, 1.0)
        };
        let honesty = snapshot.values().honesty().clamp(0.0, 1.0);
        Self {
            curiosity: strength_of(TraitName::Curiosity),
            playfulness: strength_of(TraitName::Playfulness),
            independence: strength_of(TraitName::Independence),
            empathy: strength_of(TraitName::Empathy),
            directness: strength_of(TraitName::Directness),
            patience: strength_of(TraitName::Patience),
            honesty,
        }
    }

    /// 手工构造（测试、以及没有心智 store 的宿主）。
    pub fn new(
        curiosity: f32,
        playfulness: f32,
        independence: f32,
        empathy: f32,
        directness: f32,
        patience: f32,
        honesty: f32,
    ) -> Result<Self, ExpressionConfigError> {
        let factors = Self {
            curiosity,
            playfulness,
            independence,
            empathy,
            directness,
            patience,
            honesty,
        };
        for (field, value) in [
            ("curiosity", curiosity),
            ("playfulness", playfulness),
            ("independence", independence),
            ("empathy", empathy),
            ("directness", directness),
            ("patience", patience),
            ("honesty", honesty),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(ExpressionConfigError::OutOfRange { field });
            }
        }
        Ok(factors)
    }

    #[must_use]
    pub const fn curiosity(self) -> f32 {
        self.curiosity
    }

    #[must_use]
    pub const fn playfulness(self) -> f32 {
        self.playfulness
    }

    #[must_use]
    pub const fn independence(self) -> f32 {
        self.independence
    }

    #[must_use]
    pub const fn empathy(self) -> f32 {
        self.empathy
    }

    #[must_use]
    pub const fn directness(self) -> f32 {
        self.directness
    }

    #[must_use]
    pub const fn patience(self) -> f32 {
        self.patience
    }

    #[must_use]
    pub const fn honesty(self) -> f32 {
        self.honesty
    }
}

/// 她对自己判断力的把握——由 [`crate::CalibrationLedger`] **算出来**。
///
/// 它是校准机制的出口，而不是一个自己攒出来的总分：一个工具坏掉时它是
/// `None`，表达判定一分都不动；只有**持续、跨领域**的失败才会让它降下来。
/// 详见 [`crate::calibration`]。
pub type SelfAssurance = crate::SelfAssessment;

/// 一次判定的完整结果：**她有多想说**（[`ExpressionImpulse`]）与
/// **她决定怎么办**（[`ExpressionDecision`]）都在这里。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpressionAssessment {
    impulse: ExpressionImpulse,
    decision: ExpressionDecision,
    /// 这一轮该说的那句话的约束。**总是算好**，因为硬约束层在判定不是
    /// `Speak` 时也要用它（见 [`ExpressionAuthority`]）。
    brief: ExpressionBrief,
    /// 这次判定里**哪些信号真的响了**。
    ///
    /// 六个因子给出"她有多想说"的**量**，这一份给出**为什么**：是有人点了她的名、
    /// 还是有一件未结之事在拽她、还是情绪上来了。没有它，"冲动 0.42"是一个没有
    /// 出处的数字——而这条链最常被问的恰恰是"她这次为什么想说/为什么没说"。
    ///
    /// 它是一份**投影**（判定过程中顺带记下，不是第二套判据）：有它就答得出
    /// 出处，去掉它判定结果一个比特都不会变。
    reasons: Vec<ExpressionReasonTag>,
}

impl ExpressionAssessment {
    #[must_use]
    pub const fn impulse(&self) -> &ExpressionImpulse {
        &self.impulse
    }

    /// 冲动与决定合起来落在四种组合里的哪一种（见 [`ImpulseDisposition`]）。
    ///
    /// 要一个判据表，是因为"有没有冲动"本身是阈值判断
    /// （[`ExpressionImpulse::had_impulse`]）——它不该在这里被重新猜一遍。
    #[must_use]
    pub fn disposition(&self, params: CognitiveParameters) -> ImpulseDisposition {
        if !self.impulse.had_impulse(params) {
            return ImpulseDisposition::NoImpulse;
        }
        match self.decision {
            ExpressionDecision::Speak => ImpulseDisposition::Spoken,
            ExpressionDecision::Wait(_) => ImpulseDisposition::Waited,
            ExpressionDecision::Silence(_) => ImpulseDisposition::Silenced,
        }
    }

    #[must_use]
    pub const fn decision(&self) -> &ExpressionDecision {
        &self.decision
    }

    /// 这次判定里真的响过的信号（去重、有界）。
    #[must_use]
    pub fn reasons(&self) -> &[ExpressionReasonTag] {
        &self.reasons
    }

    #[must_use]
    pub fn into_decision(self) -> ExpressionDecision {
        self.decision
    }

    /// 这一轮开口要满足的约束。
    ///
    /// 判定是 `Silence` / `Wait` 时它依然在，而且语气里的 `restraint` 会如实
    /// 反映压住她的那份风险——硬约束层正是拿它去让模型"克制地说"，而不是
    /// 自己去编一个。
    #[must_use]
    pub const fn brief(&self) -> &ExpressionBrief {
        &self.brief
    }

    #[must_use]
    pub const fn is_speak(&self) -> bool {
        matches!(self.decision, ExpressionDecision::Speak)
    }
}

/// **四段链的第二段：她有多想说，以及这个"想说"是从哪来的。**
///
/// ```text
/// ExpressionDrive（六个理由，各自 0..=1）
///        ↓  按 ExpressionWeights 折
/// ExpressionImpulse（一个强度 + 压住它的风险 + 紧急度 + 被未结之事抬高多少）
///        ↓  Executive 评估
/// ExpressionDecision（Speak / Wait / Silence）
/// ```
///
/// 这一层只回答"她想不想说"，**不回答"该不该说"**——后者是 executive 与 decision
/// 的事。分成两层是因为它们会给出相反答案：一个社交电量满格、情绪高涨，但她根本
/// 没被搭理的场合，冲动可以很高而结论仍然是沉默。
///
/// 权重随冲动一起带着（[`Self::weights`]），所以"为什么是 0.42"永远能当场算出来：
/// 六个理由与那张折表都在手上，不必去别处找一句话解释。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpressionImpulse {
    drive: ExpressionDrive,
    weights: ExpressionWeights,
    /// 六项按 [`Self::weights`] 折出来的强度，`0..=1`。
    strength: f32,
    social_risk: f32,
    urgency: f32,
    /// 未结之事把这一条观察抬到多扎眼（0 = 没有抬高）。
    attention_escalation: f32,
    /// 这一次判定里人格倾向实际起了多大作用（没有自模型时为 0）。
    personality_influence: f32,
}

impl ExpressionImpulse {
    #[must_use]
    const fn new(
        drive: ExpressionDrive,
        weights: ExpressionWeights,
        strength: f32,
        social_risk: f32,
        urgency: f32,
        attention_escalation: f32,
        personality_influence: f32,
    ) -> Self {
        Self {
            drive,
            weights,
            strength,
            social_risk,
            urgency,
            attention_escalation,
            personality_influence,
        }
    }

    #[must_use]
    pub const fn drive(&self) -> ExpressionDrive {
        self.drive
    }

    /// 折出这个强度用的那张权重表。
    #[must_use]
    pub const fn weights(&self) -> ExpressionWeights {
        self.weights
    }

    /// 冲动的强度（六个理由按 [`Self::weights`] 折出来的结果）。
    #[must_use]
    pub const fn strength(&self) -> f32 {
        self.strength
    }

    /// 压住她的那份风险。
    ///
    /// 它**不是**冲动的第七个理由：风险高不构成"想说"，只构成"不该说"。
    /// 把它并进 Drive 会让"她为什么想说"与"她为什么没说"混成一个数。
    #[must_use]
    pub const fn social_risk(&self) -> f32 {
        self.social_risk
    }

    #[must_use]
    pub const fn urgency(&self) -> f32 {
        self.urgency
    }

    #[must_use]
    pub const fn attention_escalation(&self) -> f32 {
        self.attention_escalation
    }

    /// 人格倾向对这次判定的影响（`0` = 她这次只是按当下状态反应）。
    #[must_use]
    pub const fn personality_influence(&self) -> f32 {
        self.personality_influence
    }

    /// 她到底有没有产生表达冲动。这是"想说"与"压根没想接"的分界。
    #[must_use]
    pub fn had_impulse(&self, params: CognitiveParameters) -> bool {
        self.strength >= params.expression_threshold
    }

    /// 想说是真的，但风险压过了它。这是"想说"与"应该说"的分界。
    #[must_use]
    pub fn is_suppressed(&self, params: CognitiveParameters) -> bool {
        self.social_risk >= self.strength + params.silence_risk_margin
    }
}

/// 冲动与决定合起来落在**四种组合**里的哪一种。
///
/// 前三种在外人看来都是"她没说话"，成因却完全不同：
///
/// - [`Self::NoImpulse`]：她压根没想接——省下的模型调用就是这一类的；
/// - [`Self::Silenced`]：她想说，但判断这一轮不该说；
/// - [`Self::Waited`]：她想说、也该说，但不是现在（会落成一件未结之事）；
/// - [`Self::Spoken`]：她想说，而且说了。
///
/// 压成一个布尔值，运维侧就再也答不出"她今天为什么这么安静"——而那正是这条链
/// 最常被问的问题。
///
/// 它是一份**投影**（由 [`ExpressionAssessment::disposition`] 当场从冲动与决定
/// 算出来），不是第二套决策：这里没有独立状态，也就没有第二个真相。名字不叫
/// `ExpressionOutcome` 是因为那个名字已经归 [`crate::arbiter::ExpressionOutcome`]
/// ——"这条表达最后投出去了没有"，是下游的另一个问题。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpulseDisposition {
    NoImpulse,
    Silenced,
    Waited,
    Spoken,
}

impl ImpulseDisposition {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoImpulse => "no_impulse",
            Self::Silenced => "impulse_silenced",
            Self::Waited => "impulse_waited",
            Self::Spoken => "impulse_spoken",
        }
    }

    /// 有没有产生过表达冲动。
    #[must_use]
    pub const fn has_impulse(self) -> bool {
        !matches!(self, Self::NoImpulse)
    }
}

/// **她决定等一等。**
///
/// 它不是"沉默"的别名，而是一个**真状态**：想说、也该说，但不是现在。因此它
/// 必须答得出四件事——为什么等、什么时候重新考虑、在等谁/等什么、以及当时是
/// 哪件事触发的。少任何一件，这个状态就只能被当成沉默处理，而"她本来想说的
/// 那句话"就真的丢了。
///
/// 它同时是未结之事的来源：runtime 拿 `summary` 与 `until` 落成一件
/// [`crate::OpenLoopKind::FollowUp`]，到点后她会带着它重新进入判定——这就是
/// "Wait 之后还能转 Speak"的实现方式。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpressionWait {
    reason: ExpressionWaitReason,
    until: Option<DateTime<Utc>>,
    summary: String,
    urgency: f32,
    /// 这个"等一等"是什么时候定下的。
    created_at: DateTime<Utc>,
    /// 她是被哪条事件触发的（有事件的那条路才带）。
    source_event_id: Option<EventId>,
    /// 她在等哪件未结之事（`DeferredToDeadline` 那一支带着它）。
    open_loop_id: Option<OpenLoopId>,
    /// 她在等哪一条预期兑现（`AwaitingOtherPerson` 那一支带着它）。
    expectation_id: Option<ExpectationId>,
}

impl ExpressionWait {
    #[must_use]
    pub const fn reason(&self) -> ExpressionWaitReason {
        self.reason
    }

    /// 她打算什么时候重新考虑；`None` 表示"等下一件相关的事发生"。
    #[must_use]
    pub const fn until(&self) -> Option<DateTime<Utc>> {
        self.until
    }

    /// 她想说的那件事，用来落成未结之事。
    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    #[must_use]
    pub const fn urgency(&self) -> f32 {
        self.urgency
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    /// 触发这次等待的那条事件。
    #[must_use]
    pub const fn source_event_id(&self) -> Option<EventId> {
        self.source_event_id
    }

    /// 她在等的未结之事。
    #[must_use]
    pub const fn open_loop_id(&self) -> Option<OpenLoopId> {
        self.open_loop_id
    }

    /// 她在等的预期（"等的人没来"那一支）。
    #[must_use]
    pub const fn expectation_id(&self) -> Option<ExpectationId> {
        self.expectation_id
    }

    /// 有没有一个"到点重新考虑"的时刻。没有的话，她等的是"下一件相关的事"。
    #[must_use]
    pub const fn has_deadline(&self) -> bool {
        self.until.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionWaitReason {
    /// 她在等这个会话里的某件事，而这句话不是冲她来的：现在插话会打断别人。
    AwaitingOtherPerson,
    /// 想说的话自带了更合适的时机（未结之事的 `due_at` 还在未来）。
    DeferredToDeadline,
    /// 社交电量低，这件事又不紧急：缓一缓。
    LowEnergyMoment,
}

/// 她决定不说。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpressionSilence {
    reason: ExpressionSilenceReason,
    impulse: f32,
    social_risk: f32,
}

impl ExpressionSilence {
    #[must_use]
    pub const fn reason(&self) -> ExpressionSilenceReason {
        self.reason
    }

    #[must_use]
    pub const fn impulse(&self) -> f32 {
        self.impulse
    }

    #[must_use]
    pub const fn social_risk(&self) -> f32 {
        self.social_risk
    }

    /// **区分"没想说"与"想说但忍住了"的判据。**
    ///
    /// 前者可以尽快忘掉，后者应该留一点余味——忍住的次数多了，那件事就更
    /// 倾向于变成一件未结之事。
    #[must_use]
    pub fn had_impulse(&self, params: CognitiveParameters) -> bool {
        self.impulse >= params.expression_threshold
    }
}

/// **"她为什么没开口"只有这一套词汇。**
///
/// 在此之前有两套：入站那条路用本枚举，主动开口那条路用
/// `proactive::ProactiveSilenceReason`（9 个变体）。同一个"没开口"有两个答案，
/// 于是"她为什么没说话"取决于问的是哪条路。现在主动那套并进来了，判据是
/// **同一个意思只允许有一个变体**：
///
/// | 主动那套（已删） | 现在 |
/// |---|---|
/// | `GlobalCooldown` | [`Self::AlreadyExpressed`]（账本不同不构成不同的理由） |
/// | `GlobalDailyLimit` | [`Self::DailyLimitReached`] |
/// | `HighSystemLoad` | [`Self::SystemBusy`] |
/// | `NoEligibleCandidate` | [`Self::NoDeliverableTarget`]（"没有落点"是同一件事） |
/// | `BelowSalienceThreshold` | [`Self::NoImpulse`]（两把尺子量同一个量，不该有两种答案） |
/// | `SuppressedByRisk` | [`Self::Suppressed`] |
/// | `LowSocialEnergy` | [`Self::LowSocialEnergy`]（搬过来） |
/// | `NoGroundedSignal` | [`Self::NoGroundedSignal`]（搬过来） |
/// | `NotTheRightMoment` | **`ExpressionDecision::Wait` 本身**——"想说但现在不说"是一个决定，不是沉默；决策账本里记 [`crate::ExecutiveReasonTag::ExpressionDeferred`] |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionSilenceReason {
    /// **1. 没有产生表达冲动。** 她压根没想回应。
    ///
    /// 主动开口那条路上它还有一个来源：冲动过了表达阈值，**但没有过宿主那把尺子**
    /// （`ProactiveContext::minimum_salience`）。两把尺子量的是同一个量，所以理由
    /// 只有一个——"没到开口的门槛"，而不是"没过哪一把"。
    NoImpulse,
    /// **2. 有冲动，但社交风险压过了它。** 场合不合适。
    Suppressed,
    /// 她刚说过话，冷却还没过。
    ///
    /// 主动开口那条路上它同时覆盖**宿主那本全局账**的冷却：账本不同不构成不同的
    /// 理由，"她刚开过口"只有一个答案。
    AlreadyExpressed,
    /// 这话不是冲她来的，而她也没有非提不可的事。
    NotForHer,
    /// 这一轮不该有输出：宿主不给回、或者对方要求她停下。
    ReplyNotAllowed,
    /// 这一轮没有可投递的落点。结构上就说不出去，不是她的选择。
    NoDeliverableTarget,
    /// 当日配额已经用完（Executive 按作用域记的那本，或宿主那本全局账）。
    DailyLimitReached,
    /// 系统负载过高：这一轮不该再花力气。
    SystemBusy,
    /// 她今天剩下的社交电量不够开这个口。
    ///
    /// 与 [`Self::SystemBusy`] 分开：那条是"机器忙"，这条是"她累"。主动开口那条路
    /// 上它是宿主那道硬闸门（`ProactiveContext::social_energy`）。
    LowSocialEnergy,
    /// 有人可找，但**这个人名下没有任何一条有据可依的理由**。
    ///
    /// 与 [`Self::NoImpulse`] 分开是有意的：它答的是另一个问题——不是"她有多想说"，
    /// 而是"这次开口根本没有理由"。调参时看到它，该动的是动机门槛与信号供给，
    /// 不是表达权重。
    NoGroundedSignal,
    /// 时机不对：她本来想说，但不是现在。
    ///
    /// **它只服务于那条还没并进回合的旧判定**（`ProactiveSystem::decide_with_state`
    /// 把"沉默 / 等待 / 开口"三种决定压成"沉默 / 开口"两种，于是 `Wait` 只能落成
    /// 一个沉默理由）。并进回合的那条路不需要它——`ExpressionDecision::Wait` 就是
    /// 那个答案，落成一件未结之事，账本里记 `ExpressionDeferred`。
    NotTheRightMoment,
}

/// 她对"要不要开口"的决定。
///
/// 注意它**不是** [`crate::DecisionDisposition`]：后者是模型对这一轮措辞
/// 形态的选择（回、问、换话题、延后……），本类型是 Core 在模型之前就已经
/// 定下的**门**。两者是先后关系，不是同义词。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ExpressionDecision {
    /// 她会开口。具体那张发言单在
    /// [`ExpressionAssessment::brief`] 上——它**总是**算好，因为硬约束层
    /// （见 [`ExpressionAuthority`]）在判定不是 `Speak` 时也可能要用它。
    Speak,
    Wait(ExpressionWait),
    Silence(ExpressionSilence),
}

impl ExpressionDecision {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Speak => "speak",
            Self::Wait(_) => "wait",
            Self::Silence(_) => "silence",
        }
    }

    #[must_use]
    pub const fn silence(&self) -> Option<&ExpressionSilence> {
        match self {
            Self::Silence(silence) => Some(silence),
            Self::Speak | Self::Wait(_) => None,
        }
    }

    #[must_use]
    pub const fn wait(&self) -> Option<&ExpressionWait> {
        match self {
            Self::Wait(wait) => Some(wait),
            Self::Speak | Self::Silence(_) => None,
        }
    }

    /// 这一轮要不要花一次模型调用——**在普通路径上**。
    ///
    /// 硬约束层（[`ExpressionAuthority::Protected`]）会覆盖这个答案：那条路上
    /// 无论判定是什么都要花一次，否则一次认知误判就能让她把一句直接对她说的话
    /// 整个吞掉。
    #[must_use]
    pub const fn calls_the_model(&self) -> bool {
        matches!(self, Self::Speak)
    }
}

/// 一次判定的**约束力**：谁有权决定这一轮有没有输出。
///
/// 三层，顺序就是优先级。加进来是因为"Core 决定要不要说话"这条边界还差最后
/// 一块：认知模型（表达判定）本身也会误判，而它误判的代价不该是"一句直接对
/// 她说的话被完全吞掉"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionAuthority {
    /// **最高**：政策禁止。对方要求她停下、宿主明说这一轮不给回——这一轮不
    /// 存在输出，任何判定都无权推翻。
    Prohibited,
    /// **硬约束层**：知觉已经判过"这条必须处理"（私聊、点名、回她、明确要求）。
    /// 表达判定仍然作数，但它给的是**约束**（语气克制到什么程度、要提到什么），
    /// 不是否决。
    ///
    /// 为什么这一层必须独立存在：表达判定读的是有界的当下状态，它**会**误判
    /// ——一次社交风险估计偏高、一次情绪读数不准，都不该让一句冲她来的话消失。
    /// 有了这一层，认知模型最坏只能让她的措辞更克制，不能让那一轮空掉。
    Protected,
    /// **普通**：表达判定说了算。`Silence` / `Wait` 直接跳过模型——省下的正是
    /// 那些她本来就没想接的旁听噪音。
    Ordinary,
}

/// 这一轮属于哪一层。
///
/// 判据只有两个来源：知觉档位（[`AttentionResult`]）与政策禁令
/// （[`ExpressionSilenceReason::ReplyNotAllowed`]）。**表达判定本身不参与**
/// ——这正是"独立"的意思：它没法把自己的失误升格成一次吞掉。
#[must_use]
pub fn expression_authority(
    attention: AttentionResult,
    silence: Option<ExpressionSilenceReason>,
) -> ExpressionAuthority {
    if matches!(silence, Some(ExpressionSilenceReason::ReplyNotAllowed)) {
        return ExpressionAuthority::Prohibited;
    }
    match attention.disposition {
        crate::AttentionDisposition::MustHandle => ExpressionAuthority::Protected,
        crate::AttentionDisposition::Ignore
        | crate::AttentionDisposition::ObserveOnly
        | crate::AttentionDisposition::Attend => ExpressionAuthority::Ordinary,
    }
}

/// 判定所需的、有界的当下状态。
///
/// 它**只借不取**：所有切片都由调用方保证有界（和 `PlannerInput` 同一条规矩），
/// 判定本身不做 I/O、不 await、不持有锁。
#[derive(Debug)]
pub struct ExpressionInput<'a> {
    /// 这一次"要不要开口"的问题是从哪来的。
    pub source: ExpressionSource<'a>,
    pub affect: AffectState,
    /// 她稳定的人格倾向；`None` = 没有自模型，判定完全按当下状态走。
    pub personality: Option<PersonalityFactors>,
    /// 她对自己判断力的把握。`unknown()` = 没样本，判定不受影响。
    pub self_assurance: SelfAssurance,
    pub relation: Option<RelationState>,
    /// 这一轮被激活的未结之事（见 [`crate::activate_open_loops`]）。
    pub activations: &'a [OpenLoopActivation],
    pub goals: &'a [Goal],
    /// 仍未结算的预期条数（已按作用域过滤）。
    pub pending_expectations: usize,
    /// 那几条未结算预期的 id（她"在等什么"的具体所指）。
    ///
    /// 计数回答"有几件"，这一份回答"是哪几件"：`Wait` 要记的正是后者——
    /// 只说"还在等"而说不出等的是哪一条，到点重新评估时就无从对上。
    pub pending_expectation_ids: &'a [ExpectationId],
    pub conversation: Option<&'a ConversationSnapshot>,
    /// 这一作用域里尚未消退的预测误差压力（见 [`crate::ExpectationLedger`]）。
    pub prediction_pressure: f32,
    /// 她此刻那些念头折出来的压力（见 [`crate::thought::expression_pressure`]）。
    ///
    /// **它是一个因子，不是一个决定**：念头进的是 `unresolved` 这个 `.max()` 折叠，
    /// 与未结之事、没结算的预期、目标并列。说不说仍然由判定与 Executive 决定。
    pub thought_pressure: f32,
    pub now: DateTime<Utc>,
}

/// 一次表达判定的来源。
///
/// **两条路问的是同一个问题**——"她现在要不要开口"——所以它们共用同一套冲动
/// 因子、同一张权重表、同一组阈值和同一张发言单。不同的只有"相关性"从哪里来：
///
/// - [`Self::Inbound`]：有人刚说了话，相关性看"这话是不是冲她来的"；
/// - [`Self::Initiative`]：没人说话，是她自己想开口，相关性看"她手上有没有
///   有据可依的理由"。
///
/// 在这之前这是**两套各算各的实现**（`proactive.rs` 的 `score_candidate` 有它
/// 自己的 `raw` 公式，本模块有 `ExpressionWeights`），于是"她主动找人的门槛"
/// 和"她回话的门槛"可以调出互相矛盾的组合——把 risk 权重调高、她照样按另一套
/// 算法去敲人。
#[derive(Debug)]
pub enum ExpressionSource<'a> {
    Inbound {
        event: &'a WorldEvent,
        attention: AttentionResult,
    },
    Initiative(&'a InitiativeSignals),
}

impl<'a> ExpressionSource<'a> {
    /// 这一轮入站的那条消息，主动开口时为 `None`。
    #[must_use]
    pub const fn event(&self) -> Option<&'a WorldEvent> {
        match self {
            Self::Inbound { event, .. } => Some(event),
            Self::Initiative(_) => None,
        }
    }

    #[must_use]
    pub const fn attention(&self) -> Option<AttentionResult> {
        match self {
            Self::Inbound { attention, .. } => Some(*attention),
            Self::Initiative(_) => None,
        }
    }

    #[must_use]
    pub const fn initiative(&self) -> Option<&'a InitiativeSignals> {
        match self {
            Self::Inbound { .. } => None,
            Self::Initiative(signals) => Some(signals),
        }
    }
}

/// 她**主动**想开口的理由（没有入站事件）。
///
/// 它由调用方从自己的候选信号里折出来——"有据可依"是调用方的判断（今天在
/// `proactive.rs`：跟进、关怀、回应、分享、好奇五条动机的门限），本模块只负责
/// 把理由折成**同一套冲动**。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InitiativeSignals {
    /// 相关性：有据可依的理由有多强，`0..=1`。
    pub grounding: f32,
    /// 未闭合：她手上有多少"还没下文"的事——没做完的事、放不下的人、
    /// 记得住的锚点、刚发生的那件事。四者在调用方那里取最大。
    pub unresolved: f32,
    /// 好奇：这件事本身有多勾起她的好奇（不是她此刻有多好奇，那是 `affect`）。
    pub curiosity: f32,
    /// 熟悉度：她跟这个人有多熟。主动开口那条路拿不到完整的关系行，
    /// 所以社交需求与陌生感都由它折出来。
    pub familiarity: f32,
    /// 闲了多久，`0..=1`（越久越需要一次连接）。
    pub idle: f32,
    /// 这件事发生在公开场合吗（公开会抬高社交风险）。
    pub public_audience: bool,
    /// 她在这个公开场合有多自在（`0..=1`；宿主从"打扰这个场合要付多少代价"的反面
    /// 折出来）。只被 [`Self::public_audience`] 为真时读到——`0.0` 是最保守的那一侧。
    #[serde(default)]
    pub comfort: f32,
    pub target: SpeakTarget,
    pub motive: ExpressionMotive,
    /// 宿主那把尺子：冲动（`0..=100`）低于它就不开口。
    ///
    /// **它由宿主给，比较由判定做。** 在此之前这个比较发生在宿主的判定函数里，
    /// 于是"她主动找人的门槛"与"她回话的门槛"各有一把尺子；现在两把尺子都量
    /// 同一个冲动，比较也收在同一个地方（见 [`ExpressionSystem::decide`] 最后一步）。
    /// `0` = 宿主不设门槛。
    #[serde(default)]
    pub minimum_salience: u8,
    /// 想说的话（落成未结之事、或进发言单）。
    pub summary: String,
}

impl InitiativeSignals {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        grounding: f32,
        unresolved: f32,
        curiosity: f32,
        familiarity: f32,
        idle: f32,
        public_audience: bool,
        comfort: f32,
        target: SpeakTarget,
        motive: ExpressionMotive,
        minimum_salience: u8,
        summary: impl Into<String>,
    ) -> Result<Self, ExpressionConfigError> {
        for (field, value) in [
            ("grounding", grounding),
            ("unresolved", unresolved),
            ("curiosity", curiosity),
            ("familiarity", familiarity),
            ("idle", idle),
            ("comfort", comfort),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(ExpressionConfigError::OutOfRange { field });
            }
        }
        Ok(Self {
            grounding,
            unresolved,
            curiosity,
            familiarity,
            idle,
            public_audience,
            comfort,
            target,
            motive,
            minimum_salience,
            summary: summary.into(),
        })
    }
}

impl<'de> Deserialize<'de> for InitiativeSignals {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            grounding: f32,
            unresolved: f32,
            curiosity: f32,
            familiarity: f32,
            idle: f32,
            public_audience: bool,
            /// 旧载荷没有这一项：那时"公开场合自不自在"还没有人给读数。
            #[serde(default)]
            comfort: f32,
            target: SpeakTarget,
            motive: ExpressionMotive,
            /// 旧载荷没有这一项：那时"宿主的尺子"还在宿主自己的判定里。
            #[serde(default)]
            minimum_salience: u8,
            summary: String,
        }
        let wire = Wire::deserialize(deserializer)?;
        Self::new(
            wire.grounding,
            wire.unresolved,
            wire.curiosity,
            wire.familiarity,
            wire.idle,
            wire.public_audience,
            wire.comfort,
            wire.target,
            wire.motive,
            wire.minimum_salience,
            wire.summary,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// 表达判定本身。它没有状态，可以安全地跨运行时共享。
#[derive(Debug, Clone, Copy)]
pub struct ExpressionSystem {
    params: CognitiveParameters,
}

impl Default for ExpressionSystem {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl ExpressionSystem {
    /// 用默认参数构造。默认值一定合法，所以这里不返回 `Result`。
    #[must_use]
    pub fn with_defaults() -> Self {
        Self {
            params: CognitiveParameters::default(),
        }
    }

    pub fn new(params: CognitiveParameters) -> Result<Self, ExpressionConfigError> {
        params.validate()?;
        Ok(Self { params })
    }

    #[must_use]
    pub const fn parameters(&self) -> CognitiveParameters {
        self.params
    }

    /// 判定一次：**冲动 → Executive 裁决 → 决定**。
    ///
    /// 纯函数（同样的输入与裁决永远给同样的输出），但**裁决是输入的一部分**：
    /// 判定层不再自己判"许不许说"——配额、冷却、负载都归 [`crate::ExpressionVerdict`]。
    /// 这条分界就是四段链里 `Impulse → Executive → Decision` 那一跳。
    #[must_use]
    pub fn assess(
        &self,
        input: &ExpressionInput<'_>,
        verdict: crate::ExpressionVerdict,
    ) -> ExpressionAssessment {
        let params = self.params;
        let mut reasons = Vec::new();

        let relevance = relevance_of(input, params, &mut reasons);
        let social_risk = social_risk_of(input, params, &mut reasons);
        let escalation = attention_escalation_of(input);
        let drive = drive_of(input, params, relevance, social_risk, &mut reasons);
        let impulse = drive.impulse(params.drive_weights);
        let urgency = urgency_of(input, params);

        let impulse = ExpressionImpulse::new(
            drive,
            params.drive_weights,
            impulse,
            social_risk,
            urgency,
            escalation,
            if input.personality.is_some() {
                params.trait_influence
            } else {
                0.0
            },
        );
        let decision = self.decide(input, &impulse, verdict, &mut reasons);
        // 发言单**无条件**算出来：硬约束层需要它在判定不是 `Speak` 时也作数。
        // 没有可投递落点时退回"对当前会话"，那和判定给出的
        // `NoDeliverableTarget` 是一致的——它仍然是一张说明"她想说什么"的单子。
        let brief = brief_of(
            input,
            &impulse,
            &mut reasons,
            target_of(&input.source).unwrap_or(SpeakTarget::Conversation(
                input
                    .source
                    .event()
                    .and_then(|event| event.scope().conversation_id())
                    .unwrap_or_default(),
            )),
        );
        ExpressionAssessment {
            impulse,
            decision,
            brief,
            reasons,
        }
    }

    fn decide(
        &self,
        input: &ExpressionInput<'_>,
        impulse: &ExpressionImpulse,
        verdict: crate::ExpressionVerdict,
        reasons: &mut Vec<ExpressionReasonTag>,
    ) -> ExpressionDecision {
        let params = self.params;

        // 0. 这一轮不该有输出：这不是"她决定沉默"，是这一轮根本不存在输出。
        if let Some(reason) = hard_silence_of(input) {
            return ExpressionDecision::Silence(ExpressionSilence {
                reason,
                impulse: impulse.strength,
                social_risk: impulse.social_risk,
            });
        }

        let addressed = source_is_for_her(&input.source);
        if !addressed {
            push_reason(reasons, ExpressionReasonTag::NotAddressed);
        }

        // 1. 旁听，而且没有与她有关的未结之事：这条不是在跟她说话。
        if !addressed
            && impulse.drive.unresolved < params.expectation_pressure_gain
            && impulse.strength < params.ambient_impulse_ceiling
        {
            return ExpressionDecision::Silence(ExpressionSilence {
                reason: ExpressionSilenceReason::NotForHer,
                impulse: impulse.strength,
                social_risk: impulse.social_risk,
            });
        }

        // 1.5 **Executive 的裁决。** 政策层在冲动层之上：这一轮配额用完、负载过高、
        //     冷却没过、或者根本没有落点，那么"她多想说"都不再是问题——
        //     用户要的优先级是 Hard Stop > MustHandle > Executive > Drive，
        //     这一道就是 Executive 那一层。
        if let Some(reason) = verdict.veto_reason() {
            return ExpressionDecision::Silence(ExpressionSilence {
                reason: silence_reason_for(reason),
                impulse: impulse.strength,
                social_risk: impulse.social_risk,
            });
        }

        // 2. 没有产生表达冲动。
        if impulse.strength < params.expression_threshold {
            return ExpressionDecision::Silence(ExpressionSilence {
                reason: ExpressionSilenceReason::NoImpulse,
                impulse: impulse.strength,
                social_risk: impulse.social_risk,
            });
        }

        // 3. 有冲动，但社交风险压过了它——"想说"与"应该说"的分界。
        if impulse.social_risk >= impulse.strength + params.silence_risk_margin {
            push_reason(reasons, ExpressionReasonTag::HighTension);
            return ExpressionDecision::Silence(ExpressionSilence {
                reason: ExpressionSilenceReason::Suppressed,
                impulse: impulse.strength,
                social_risk: impulse.social_risk,
            });
        }

        // 5. 想说，也该说，但不是现在 → 变成一件未结之事。
        if let Some(wait) = wait_of(input, impulse, params, reasons) {
            return ExpressionDecision::Wait(wait);
        }

        if target_of(&input.source).is_none() {
            return ExpressionDecision::Silence(ExpressionSilence {
                reason: ExpressionSilenceReason::NoDeliverableTarget,
                impulse: impulse.strength,
                social_risk: impulse.social_risk,
            });
        }
        // 6. **宿主那把尺子。** 主动开口那一轮多一道宿主自己配的门槛（它比表达阈值
        //    高一点点，是"她主动找人"与"她回话"分开调的那一处）。它量的是同一个冲动，
        //    所以理由与表达阈值共用 `NoImpulse`——两把尺子不构成两种答案。
        if let Some(signals) = input.source.initiative()
            && (impulse.strength * 100.0).round() < f32::from(signals.minimum_salience)
        {
            return ExpressionDecision::Silence(ExpressionSilence {
                reason: ExpressionSilenceReason::NoImpulse,
                impulse: impulse.strength,
                social_risk: impulse.social_risk,
            });
        }
        ExpressionDecision::Speak
    }
}

/// 把"当下状态"与"稳定倾向"按 `trait_influence` 混成一个因子。
///
/// 没有自模型时**原样返回状态**——这不是"按 0.5 混"，而是"这一维没有信息"，
/// 两者的区别正是 V1 宿主行为不变的关键。
fn blend_with_personality(state: f32, trait_value: Option<f32>, influence: f32) -> f32 {
    match trait_value {
        Some(trait_value) => {
            (state * (1.0 - influence) + trait_value.clamp(0.0, 1.0) * influence).clamp(0.0, 1.0)
        }
        None => state,
    }
}

fn personality_value(
    personality: Option<PersonalityFactors>,
    pick: impl Fn(PersonalityFactors) -> f32,
) -> Option<f32> {
    personality.map(pick)
}

fn push_reason(reasons: &mut Vec<ExpressionReasonTag>, reason: ExpressionReasonTag) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

/// 政策的否决理由落回判定的沉默理由。
///
/// 两套词汇表各自服务于不同的读者：`ExpressionVetoReason` 是"政策为什么不许"
/// （给配置与审计看），`ExpressionSilenceReason` 是"这一轮为什么没说话"
/// （给诊断面看）。这一处是唯一的转换点。
fn silence_reason_for(reason: crate::ExpressionVetoReason) -> ExpressionSilenceReason {
    match reason {
        crate::ExpressionVetoReason::DailyLimitReached => {
            ExpressionSilenceReason::DailyLimitReached
        }
        crate::ExpressionVetoReason::SystemBusy => ExpressionSilenceReason::SystemBusy,
        crate::ExpressionVetoReason::CooldownActive => ExpressionSilenceReason::AlreadyExpressed,
        crate::ExpressionVetoReason::TargetUnavailable => {
            ExpressionSilenceReason::NoDeliverableTarget
        }
    }
}

/// 这一轮根本不该有输出的情形。它们不是判定，是前置约束。
fn hard_silence_of(input: &ExpressionInput<'_>) -> Option<ExpressionSilenceReason> {
    match &input.source {
        ExpressionSource::Inbound { event, .. } => match event.kind() {
            WorldEventKind::MessageReceived(message)
                if message.stop_requested || !message.visible_reply_allowed =>
            {
                Some(ExpressionSilenceReason::ReplyNotAllowed)
            }
            WorldEventKind::MessageReceived(_) => None,
            // 只有入站消息会经过表达闸门；其余事件（工具结果、心跳、提醒、
            // 自主续聊）由既有的注意力闸门决定要不要花一轮，不在这里判。
            _ => None,
        },
        // **主动那条路没有"表达层的硬前置"了。** 配额、负载、可达性原先由宿主经
        // `InitiativeSuppression` 报进来、在这里映射成沉默理由——那是**第二套政策
        // 判定**，与 `ExpressionVerdict` 重叠。现在它们走裁决层：可达性与负载由
        // `ExpressionPolicy::evaluate` 裁，冷却与配额由 Executive 记账裁决。
        // 判定层不再认识"政策"这个词。
        ExpressionSource::Initiative(_) => None,
    }
}

/// 这一轮的话是不是冲她说的。
#[must_use]
pub fn is_addressed_to_her(event: &WorldEvent) -> bool {
    match event.kind() {
        WorldEventKind::MessageReceived(message) => {
            message.conversation_kind == crate::ConversationKind::Direct
                || message.addressed_to_agent
                || message.replies_to_agent
                || message.continuation_to_agent
                || message.explicit_request
        }
        _ => true,
    }
}

/// 判定的"这话是不是冲她说的"那一维。
///
/// 主动开口那条路上**没有这个疑问**：是她自己要说，不存在"她在旁听"这回事。
/// 所以它一律算"冲她说的"——旁听门、激活上限、冷却范围三处口径随之统一。
fn source_is_for_her(source: &ExpressionSource<'_>) -> bool {
    match source {
        ExpressionSource::Inbound { event, .. } => is_addressed_to_her(event),
        ExpressionSource::Initiative(_) => true,
    }
}

fn relevance_of(
    input: &ExpressionInput<'_>,
    params: CognitiveParameters,
    reasons: &mut Vec<ExpressionReasonTag>,
) -> f32 {
    let table = params.relevance;
    // 主动开口那条路：相关性就是"她手上有没有有据可依的理由"。没有入站事件，
    // 所以下面的档位表整段不适用。
    if let ExpressionSource::Initiative(signals) = &input.source {
        let escalation = attention_escalation_of(input);
        return (signals.grounding + escalation * (1.0 - signals.grounding)).clamp(0.0, 1.0);
    }
    let Some(event) = input.source.event() else {
        return table.attended;
    };
    let Some(message) = received(event) else {
        return table.attended;
    };
    let mut relevance = if message.stop_requested {
        push_reason(reasons, ExpressionReasonTag::ExplicitRequest);
        table.stop_requested
    } else if message.conversation_kind == crate::ConversationKind::Direct {
        push_reason(reasons, ExpressionReasonTag::DirectConversation);
        table.direct_conversation
    } else if message.replies_to_agent {
        push_reason(reasons, ExpressionReasonTag::ReplyToAgent);
        table.reply_to_agent
    } else if message.explicit_request {
        push_reason(reasons, ExpressionReasonTag::ExplicitRequest);
        table.explicit_request
    } else if message.addressed_to_agent {
        push_reason(reasons, ExpressionReasonTag::AddressedToAgent);
        table.addressed
    } else if message.continuation_to_agent {
        table.continuation
    } else {
        push_reason(reasons, ExpressionReasonTag::NotAddressed);
        table.ambient
    };

    // 知觉说"值得关注"时，至少按关注档算——否则一条高优先级的群消息
    // 会在她眼里比旁听还轻。
    if let Some(attention) = input.source.attention() {
        if matches!(
            attention.disposition,
            crate::AttentionDisposition::Attend | crate::AttentionDisposition::MustHandle
        ) {
            relevance = relevance.max(table.attended);
        }
        if matches!(
            attention.disposition,
            crate::AttentionDisposition::MustHandle
        ) {
            relevance = relevance.max(table.addressed.max(table.attended));
        }
    }

    // 未结之事被激活时，同一条观察会更"扎眼"——这正是"Attention ↑"的落点。
    //
    // **抬高有上限，而且上限是"这话算不算冲她说的"。** 一件到期的事可以让
    // 旁听的一句话从"背景噪音"升到"值得留意"，但不能把它变成"她在跟我说话"。
    // 少了这个上限，一次激活就会把任何一条群消息的相关性推到接近 1，
    // 于是"想说"直接盖过"不该说"——那正是本模块要防的那件事。
    let ceiling = if source_is_for_her(&input.source) {
        1.0
    } else {
        table.attended
    };
    let escalation = attention_escalation_of(input);
    (relevance + escalation * (ceiling - relevance).max(0.0)).clamp(0.0, 1.0)
}

/// 未结之事对这一条观察的抬高量（`0..=1`）。
///
/// 它是"Attention ↑"的落点：同一件事，在她手上有未闭合的事、或者刚被现实
/// 打中时，会更扎眼。
fn attention_escalation_of(input: &ExpressionInput<'_>) -> f32 {
    let activation = max_activation(input.activations);
    let pressure = input.prediction_pressure.clamp(0.0, 1.0);
    // 自己主动开口时，理由本身就是"有据可依"，不需要再靠别人的话把它拽出来。
    let escalation = activation.max(pressure);
    match input.source.initiative() {
        Some(signals) => escalation.max(signals.grounding * 0.5),
        None => escalation,
    }
}

fn max_activation(activations: &[OpenLoopActivation]) -> f32 {
    activations
        .iter()
        .map(|activation| activation.activation())
        .fold(0.0_f32, f32::max)
}

fn drive_of(
    input: &ExpressionInput<'_>,
    params: CognitiveParameters,
    relevance: f32,
    social_risk: f32,
    reasons: &mut Vec<ExpressionReasonTag>,
) -> ExpressionDrive {
    let affect = input.affect;
    // 主动开口那条路拿不到完整的关系行，它的熟悉度由候选自己带进来。
    let familiarity = match input.source.initiative() {
        Some(signals) => signals.familiarity,
        None => input.relation.map_or(0.0, |r| r.familiarity).max(0.0),
    };
    let social_need = (affect.social_energy * params.social_need_energy_weight
        + familiarity * params.social_need_familiarity_weight)
        .clamp(0.0, 1.0);
    // 稳定倾向那一半：共情高的人更需要与人连接，独立高的人不那么需要。
    // 主动开口那条路把"闲了多久"也算进社交需求：闲得越久，越需要一次连接。
    let social_need = match input.source.initiative() {
        Some(signals) => (social_need * (1.0 - params.initiative_idle_weight)
            + signals.idle * params.initiative_idle_weight)
            .clamp(0.0, 1.0),
        None => social_need,
    };
    let social_need = blend_with_personality(
        social_need,
        input.personality.map(|personality| {
            (0.5 + 0.5 * (personality.empathy() - personality.independence())).clamp(0.0, 1.0)
        }),
        params.trait_influence,
    );
    if affect.social_energy < params.low_energy_floor {
        push_reason(reasons, ExpressionReasonTag::LowSocialEnergy);
    }

    let question = input.source.event().is_some_and(|event| {
        received(event).is_some_and(|message| {
            message
                .content
                .as_text()
                .chars()
                .take(1_024)
                .any(|character| matches!(character, '?' | '？'))
        })
    });
    // "她此刻有多好奇"与"她本来就是个好奇的人"各占一份。
    let state_curiosity = input
        .source
        .initiative()
        .map_or(affect.curiosity, |signals| signals.curiosity);
    let curiosity = blend_with_personality(
        state_curiosity,
        personality_value(input.personality, PersonalityFactors::curiosity),
        params.trait_influence,
    ) + if question {
        params.curiosity_question_bonus
    } else {
        0.0
    };
    let curiosity = curiosity.clamp(0.0, 1.0);

    // **两条路共用同一个公式**：情绪压力读的是她此刻的情绪，与"问题从哪来"无关。
    // 主动开口那条路的 `recent_event`（刚发生的那件事）不是情绪，是一件
    // **还有下文的事**，所以它归 `unresolved`。
    let emotional_pressure = (affect.valence.abs() * params.emotional_valence_weight
        + affect.arousal.max(0.0) * params.emotional_arousal_weight)
        .clamp(0.0, 1.0);

    let activation = max_activation(input.activations);
    if activation > 0.0 {
        push_reason(reasons, ExpressionReasonTag::OpenLoopActivated);
    }
    if input.activations.iter().any(OpenLoopActivation::due) {
        push_reason(reasons, ExpressionReasonTag::OpenLoopDue);
    }
    if input.prediction_pressure > 0.0 {
        push_reason(reasons, ExpressionReasonTag::PredictionError);
    }
    if input.pending_expectations > 0 {
        push_reason(reasons, ExpressionReasonTag::ExpectationPending);
    }
    let expectation_pressure = (input.pending_expectations as f32
        * params.expectation_pressure_gain)
        .min(params.expectation_pressure_ceiling);
    // 主动开口那条路把"刚发生的那件事"也算进未闭合：它是"我还有话没说完"
    // 的第四种来源，和未结之事、记忆锚点、放不下的人并列。
    let initiative_unresolved = input
        .source
        .initiative()
        .map_or(0.0, |signals| signals.unresolved.clamp(0.0, 1.0));
    // **目标也是"没做完的事"。** 它此前被真填进输入却从没被读过——一个只在
    // 签名上存在的来源。口径与预期那条一致：按件数、有上限、可解释；不按紧迫度
    // 分档，因为目标本来就没有兑现窗口。
    let active_goals = input
        .goals
        .iter()
        .filter(|goal| !goal.state().is_terminal())
        .count();
    if active_goals > 0 {
        push_reason(reasons, ExpressionReasonTag::GoalPending);
    }
    let goal_pressure =
        (active_goals as f32 * params.goal_pressure_gain).min(params.goal_pressure_ceiling);
    if input.thought_pressure > 0.0 {
        push_reason(reasons, ExpressionReasonTag::ThoughtPending);
    }
    let unresolved = activation
        .max(expectation_pressure)
        .max(goal_pressure)
        .max(initiative_unresolved)
        .max(input.prediction_pressure.clamp(0.0, 1.0))
        .max(
            input
                .thought_pressure
                .clamp(0.0, params.thought_pressure_ceiling),
        )
        .clamp(0.0, 1.0);

    let warmth = input
        .relation
        .map_or(0.0, |relation| {
            (relation.affinity.max(0.0) + relation.trust.max(0.0) + relation.comfort.max(0.0)) / 3.0
        })
        .clamp(0.0, 1.0);
    let expected_value = ((params.expected_value_base + params.expected_value_warmth * warmth)
        * (1.0 - params.expected_value_risk_discount * social_risk))
        .clamp(0.0, 1.0);
    // **判断力差该让她收敛，不该让她闭嘴**——期望价值按校准打折，而不是归零。
    let expected_value = expected_value * input.self_assurance.confidence_factor();
    // 爱玩与坦率的人更愿意承担"说一句"的成本。
    let expected_value = blend_with_personality(
        expected_value,
        input.personality.map(|personality| {
            ((personality.playfulness() + personality.honesty()) / 2.0).clamp(0.0, 1.0)
        }),
        params.trait_influence,
    );

    let drive = ExpressionDrive {
        social_need,
        curiosity,
        emotional_pressure,
        relevance,
        unresolved,
        expected_value,
    };
    if !drive.validate() {
        return ExpressionDrive {
            social_need: 0.0,
            curiosity: 0.0,
            emotional_pressure: 0.0,
            relevance: 0.0,
            unresolved: 0.0,
            expected_value: 0.0,
        };
    }
    drive
}

fn social_risk_of(
    input: &ExpressionInput<'_>,
    params: CognitiveParameters,
    reasons: &mut Vec<ExpressionReasonTag>,
) -> f32 {
    let weights = params.risk_weights;
    let relation = input.relation;
    let tension = relation.map_or(0.0, |state| state.tension.max(0.0));
    if tension > 0.0 {
        push_reason(reasons, ExpressionReasonTag::HighTension);
    }
    let familiarity = match input.source.initiative() {
        Some(signals) => signals.familiarity,
        None => relation.map_or(0.0, |state| state.familiarity).max(0.0),
    };
    // 主动那条路的"她在这个场合多自在"由**宿主读数**给（会话级：打扰这个场合要付
    // 多少代价的反面）；入站那条路照旧取发言人的关系舒适度——那是它在群里的既有口径。
    // 两条路读的都不是"她跟谁熟"（那是 `familiarity`），而是"在这个场合开口自不自在"。
    let comfort = match &input.source {
        ExpressionSource::Initiative(signals) => signals.comfort.clamp(0.0, 1.0),
        ExpressionSource::Inbound { .. } => relation.map_or(0.0, |state| state.comfort).max(0.0),
    };

    let public_audience = match &input.source {
        ExpressionSource::Inbound { event, .. } => received(event)
            .is_some_and(|message| message.conversation_kind == crate::ConversationKind::Group),
        ExpressionSource::Initiative(signals) => signals.public_audience,
    };
    if public_audience {
        push_reason(reasons, ExpressionReasonTag::PublicAudience);
    }
    // 熟悉的群里"公开"这件事本身不构成风险：暴露度是"公开"减去"她在
    // 这个场合的舒适度"，而不是一个平摊的常数。
    let public_exposure = if public_audience {
        1.0 - comfort.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let unfamiliarity = 1.0 - familiarity.clamp(0.0, 1.0);
    let repetition = repetition_pressure(input, params);

    let risk = (tension * weights.tension
        + public_exposure * weights.public_exposure
        + unfamiliarity * weights.unfamiliarity
        + repetition * weights.repetition)
        .clamp(0.0, 1.0);
    // 含蓄的人对"说出口要付的代价"估得更高，直率的人估得更低。
    blend_with_personality(
        risk,
        personality_value(input.personality, |personality| {
            1.0 - personality.directness()
        }),
        params.trait_influence,
    )
}

/// 刚说完话的重复压力：冷却窗口内线性衰减，窗口外为 0。
fn repetition_pressure(input: &ExpressionInput<'_>, params: CognitiveParameters) -> f32 {
    if params.expression_cooldown.is_zero() {
        return 0.0;
    }
    let Some(last) = input
        .conversation
        .and_then(|snapshot| snapshot.last_bot_action_at)
    else {
        return 0.0;
    };
    let elapsed = input
        .now
        .signed_duration_since(last)
        .to_std()
        .unwrap_or_default();
    if elapsed >= params.expression_cooldown {
        return 0.0;
    }
    let cooldown = params.expression_cooldown.as_secs_f32();
    (1.0 - elapsed.as_secs_f32() / cooldown).clamp(0.0, 1.0)
}

fn urgency_of(input: &ExpressionInput<'_>, params: CognitiveParameters) -> f32 {
    let due = input
        .activations
        .iter()
        .filter(|activation| activation.due())
        .map(OpenLoopActivation::activation)
        .fold(0.0_f32, f32::max);
    let urgency = due.max(input.prediction_pressure.clamp(0.0, 1.0));
    // 有耐性的人不会因为一点点紧迫就插话：同一个 urgency 在她眼里更小。
    // 阻尼上限就是 `trait_influence`，不另开一个旋钮。
    match input.personality {
        Some(personality) => {
            urgency * (1.0 - params.trait_influence * personality.patience()).clamp(0.0, 1.0)
        }
        None => urgency,
    }
}

fn wait_of(
    input: &ExpressionInput<'_>,
    impulse: &ExpressionImpulse,
    params: CognitiveParameters,
    reasons: &mut Vec<ExpressionReasonTag>,
) -> Option<ExpressionWait> {
    let summary = wait_summary(input);

    // (a) 她在等这个会话里的某件事/某个人，这句话不是冲她来的，而且她手上
    //     **没有到点的事**：现在开口会打断别人正在做的事。
    //
    //     那个"而且"是关键：等到那件事真的到点了，等待就该结束——否则一条
    //     未结算的预期会把她永久地钉在"再等等"上，那比不开口更糟。
    if !source_is_for_her(&input.source) && input.pending_expectations > 0 && impulse.urgency <= 0.0
    {
        push_reason(reasons, ExpressionReasonTag::ExpectationPending);
        return Some(ExpressionWait {
            reason: ExpressionWaitReason::AwaitingOtherPerson,
            until: None,
            summary,
            urgency: impulse.urgency,
            created_at: input.now,
            source_event_id: input.source.event().map(WorldEvent::id),
            open_loop_id: None,
            expectation_id: input.pending_expectation_ids.first().copied(),
        });
    }

    // (b) 想说的话自带更合适的时机：某件未结之事还没到点。
    if let Some(activation) = input
        .activations
        .iter()
        .filter(|activation| !activation.due() && activation.until().is_some())
        .max_by(|left, right| left.activation().total_cmp(&right.activation()))
    {
        return Some(ExpressionWait {
            reason: ExpressionWaitReason::DeferredToDeadline,
            until: activation.until(),
            summary: activation.summary().to_owned(),
            urgency: impulse.urgency,
            created_at: input.now,
            source_event_id: input.source.event().map(WorldEvent::id),
            open_loop_id: Some(activation.open_loop_id()),
            expectation_id: None,
        });
    }

    // (c) 社交电量低，这件事又不紧急：缓一缓，而不是彻底放弃。
    if input.affect.social_energy < params.low_energy_floor
        && impulse.urgency < params.low_energy_override_urgency
    {
        push_reason(reasons, ExpressionReasonTag::LowSocialEnergy);
        return Some(ExpressionWait {
            reason: ExpressionWaitReason::LowEnergyMoment,
            until: Some(input.now + chrono::Duration::from_std(params.energy_recovery_delay).ok()?),
            summary,
            urgency: impulse.urgency,
            created_at: input.now,
            source_event_id: input.source.event().map(WorldEvent::id),
            open_loop_id: None,
            expectation_id: None,
        });
    }

    None
}

/// 她"想说但现在不说"的那件事。优先用被激活的未结之事，其次用事件本身。
fn wait_summary(input: &ExpressionInput<'_>) -> String {
    if let Some(signals) = input.source.initiative() {
        return bounded_line(&signals.summary);
    }
    if let Some(activation) = input
        .activations
        .iter()
        .max_by(|left, right| left.activation().total_cmp(&right.activation()))
    {
        return bounded_line(activation.summary());
    }
    input
        .source
        .event()
        .and_then(received)
        .map(|message| bounded_line(message.content.as_text()))
        .unwrap_or_default()
}

fn brief_of(
    input: &ExpressionInput<'_>,
    impulse: &ExpressionImpulse,
    reasons: &mut Vec<ExpressionReasonTag>,
    target: SpeakTarget,
) -> ExpressionBrief {
    let motive = motive_of(input, impulse);
    let relation = input.relation;
    let warmth = relation
        .map_or(0.0, |state| {
            (state.affinity.max(0.0) + state.comfort.max(0.0)) / 2.0
        })
        .clamp(0.0, 1.0);
    let tone = ExpressionTone {
        warmth,
        restraint: impulse.social_risk.clamp(0.0, 1.0),
        energy: ((input.affect.arousal.max(0.0) + input.affect.social_energy) / 2.0)
            .clamp(0.0, 1.0),
    };

    let mut must_address = Vec::new();
    let mut activated = input.activations.to_vec();
    activated.sort_by(|left, right| right.activation().total_cmp(&left.activation()));
    for activation in activated.iter().take(MAX_BRIEF_MUST_ADDRESS) {
        if activation.activation() <= 0.0 {
            continue;
        }
        let line = bounded_line(activation.summary());
        if !line.is_empty() && !must_address.contains(&line) {
            must_address.push(line);
        }
    }
    if input.prediction_pressure > 0.0 {
        push_reason(reasons, ExpressionReasonTag::PredictionError);
    }

    ExpressionBrief {
        motive,
        target,
        urgency: impulse.urgency,
        impulse: impulse.strength,
        tone: if tone.validate() {
            tone
        } else {
            ExpressionTone {
                warmth: 0.0,
                restraint: 0.0,
                energy: 0.0,
            }
        },
        must_address,
    }
}

fn motive_of(input: &ExpressionInput<'_>, impulse: &ExpressionImpulse) -> ExpressionMotive {
    // 主动开口：理由由调用方给出（它才是"有据可依"的判官）。
    if let Some(signals) = input.source.initiative() {
        return signals.motive;
    }
    if impulse.drive.unresolved > 0.0
        && input
            .activations
            .iter()
            .any(|activation| activation.activation() > 0.0)
    {
        return ExpressionMotive::FollowUp;
    }
    if !source_is_for_her(&input.source) {
        // 没被点名却仍然开口，理由只可能来自她自己：被现实打中之后想跟进，
        // 或者好奇。
        return if input.prediction_pressure > 0.0 {
            ExpressionMotive::FollowUp
        } else {
            ExpressionMotive::Curiosity
        };
    }
    if input
        .source
        .event()
        .and_then(received)
        .is_some_and(|message| message.conversation_kind == crate::ConversationKind::Direct)
    {
        ExpressionMotive::CheckIn
    } else {
        ExpressionMotive::Reply
    }
}

/// 这一轮能不能落到一个具体的投递点上；`None` 表示结构上就没有落点。
fn target_of(source: &ExpressionSource<'_>) -> Option<SpeakTarget> {
    if let ExpressionSource::Initiative(signals) = source {
        return Some(signals.target);
    }
    let event = source.event()?;
    match event.kind() {
        WorldEventKind::MessageReceived(message) => {
            Some(SpeakTarget::Conversation(message.conversation_id))
        }
        _ => match event.scope() {
            crate::EventScope::Conversation { conversation_id } => {
                Some(SpeakTarget::Conversation(conversation_id))
            }
            crate::EventScope::Person { person_id } => Some(SpeakTarget::Person(person_id)),
            crate::EventScope::Goal { .. } | crate::EventScope::Global => None,
        },
    }
}

fn received(event: &WorldEvent) -> Option<&crate::MessageReceivedEvent> {
    match event.kind() {
        WorldEventKind::MessageReceived(message) => Some(message),
        _ => None,
    }
}

fn bounded_line(value: &str) -> String {
    value
        .replace(['\n', '\r'], " ")
        .chars()
        .take(MAX_BRIEF_LINE_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SelfAssessment;
    use crate::event::{
        EventPriority, EventScope, MessageContent, MessageReceivedEvent, WorldEvent,
    };
    use crate::identity::Owner;
    use crate::identity::{MessageId, PersonId};
    use crate::open_loop::{OpenLoop, OpenLoopKind};

    fn message_event(
        kind: crate::ConversationKind,
        addressed: bool,
        replies: bool,
        text: &str,
    ) -> WorldEvent {
        WorldEvent::message_received(
            EventPriority::Normal,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id: ConversationId::new(),
                sender: PersonId::new(),
                content: MessageContent::text(text),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: kind,
                addressed_to_agent: addressed,
                replies_to_agent: replies,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        )
    }

    fn input<'a>(
        event: &'a WorldEvent,
        activations: &'a [OpenLoopActivation],
    ) -> ExpressionInput<'a> {
        ExpressionInput {
            source: ExpressionSource::Inbound {
                event,
                attention: crate::AttentionSystem.evaluate(event),
            },
            affect: AffectState::default(),
            personality: None,
            self_assurance: SelfAssessment::steady(),
            relation: None,
            activations,
            goals: &[],
            pending_expectations: 0,
            pending_expectation_ids: &[],
            conversation: None,
            prediction_pressure: 0.0,
            thought_pressure: 0.0,
            now: Utc::now(),
        }
    }

    fn activation(
        open_loop_id: crate::OpenLoopId,
        activation: f32,
        due: bool,
    ) -> OpenLoopActivation {
        OpenLoopActivation::new(open_loop_id, activation, due, None, "那件事")
            .expect("valid activation")
    }

    /// **念头会推动表达冲动——但只推动一个因子，不替她决定。**
    ///
    /// 同一句话、同一份状态，只多了一份念头压力：`unresolved` 抬起来、冲动更强，
    /// 但判定仍然是判定（旁听的那句话该沉默还是沉默，模型该不该被叫醒仍由
    /// 阈值与 Executive 说了算）。
    #[test]
    fn a_thought_pressure_moves_the_drive_but_not_the_decision() {
        let event = message_event(crate::ConversationKind::Group, true, false, "在吗");
        let activations = Vec::new();
        let baseline = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );

        let mut with_thoughts = input(&event, &activations);
        with_thoughts.thought_pressure = 0.7;
        let pushed = ExpressionSystem::with_defaults()
            .assess(&with_thoughts, crate::ExpressionVerdict::Approve);

        assert!(
            pushed.impulse().drive().unresolved > baseline.impulse().drive().unresolved,
            "念头该把 unresolved 抬起来：{} vs {}",
            pushed.impulse().drive().unresolved,
            baseline.impulse().drive().unresolved
        );
        assert!(pushed.impulse().strength() > baseline.impulse().strength());
        // 理由里有它一档，读日志的人知道她为什么忽然想说话。
        assert!(
            pushed
                .reasons()
                .contains(&ExpressionReasonTag::ThoughtPending),
            "{:?}",
            pushed.reasons()
        );
        // **但它不改变"该不该说"这件事的性质**：两边都还是同一个判定路径的产物。
        assert_eq!(
            pushed.is_speak(),
            baseline.is_speak(),
            "多想了点事不该把沉默变成开口"
        );
    }

    /// **念头不会自动导致发送**：旁听的一句话，哪怕她正被念头推着，也不叫模型。
    ///
    /// 这是"Thought 不直接发给用户"在表达这一层的落点：念头抬的是因子，判定与
    /// Executive 仍然挡在模型与动作前面。
    #[test]
    fn thoughts_alone_never_call_the_model_for_ambient_chatter() {
        let event = message_event(crate::ConversationKind::Group, false, false, "哈哈哈");
        let activations = Vec::new();
        let mut view = input(&event, &activations);
        view.thought_pressure = 0.9;
        let assessment =
            ExpressionSystem::with_defaults().assess(&view, crate::ExpressionVerdict::Approve);
        assert!(
            !assessment.decision().calls_the_model(),
            "光有念头不该让一句旁听闲聊变成一次模型调用：{:?}",
            assessment.decision()
        );
    }

    #[test]
    fn the_default_parameter_table_is_valid() {
        CognitiveParameters::default()
            .validate()
            .expect("默认参数必须自洽");
        assert!((ExpressionWeights::default().sum() - 1.0).abs() < 1e-4);
        assert!((ExpressionRiskWeights::default().sum() - 1.0).abs() < 1e-4);
    }

    /// **有未完成的目标，Drive 就该上升。**
    ///
    /// `ExpressionInput.goals` 此前被真填进输入却从没被读过——一个只在签名上存在
    /// 的来源。这一条同时钉住三件事：目标真的进了 `unresolved`、它把冲动抬起来、
    /// 而且它留下了一个能回答"为什么"的信号标签。
    #[test]
    fn an_unfinished_goal_raises_the_drive() {
        let event = message_event(crate::ConversationKind::Group, false, false, "在吗");
        let activations = Vec::new();
        let baseline = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );
        assert!(
            !baseline
                .reasons()
                .contains(&ExpressionReasonTag::GoalPending)
        );

        let now = Utc::now();
        let draft = crate::GoalDraft::new(
            crate::Owner::Global,
            crate::GoalKind::Project,
            "把那本书写完",
        )
        .expect("valid goal draft");
        let goal = crate::Goal::from_draft(crate::GoalId::new(), &draft, now).expect("valid goal");
        let mut with_goal = input(&event, &activations);
        let goals = [goal.clone()];
        with_goal.goals = &goals;

        let raised =
            ExpressionSystem::with_defaults().assess(&with_goal, crate::ExpressionVerdict::Approve);

        assert!(
            raised.impulse().drive().unresolved > baseline.impulse().drive().unresolved,
            "没做完的事该把 unresolved 抬起来"
        );
        assert!(
            raised.impulse().strength() > baseline.impulse().strength(),
            "抬起来的 unresolved 该进冲动"
        );
        assert!(
            raised.reasons().contains(&ExpressionReasonTag::GoalPending),
            "它还得留下一个说得出'为什么'的信号"
        );
        // 完成的目标不算"没做完的事"。
        let mut done = input(&event, &activations);
        let mut finished = goal;
        finished
            .transition(crate::GoalState::Completed, Utc::now())
            .expect("goal completes");
        let finished_goals = [finished];
        done.goals = &finished_goals;
        let after =
            ExpressionSystem::with_defaults().assess(&done, crate::ExpressionVerdict::Approve);
        assert_eq!(
            after.impulse().strength(),
            baseline.impulse().strength(),
            "做完的目标不该再拽她"
        );
    }

    /// **场景 1：普通消息。** 旁听的"哈哈哈"不产生表达冲动。
    #[test]
    fn ambient_chatter_produces_no_impulse() {
        let event = message_event(crate::ConversationKind::Group, false, false, "哈哈哈");
        let activations = Vec::new();
        let assessment = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );
        let silence = assessment
            .decision()
            .silence()
            .expect("旁听的闲聊不该让她开口");
        assert_eq!(silence.reason(), ExpressionSilenceReason::NotForHer);
        assert!(!silence.had_impulse(CognitiveParameters::default()));
        assert!(!assessment.decision().calls_the_model());
    }

    /// **场景 2：高相关消息。** 一句直接冲她来的话会让她开口。
    #[test]
    fn a_direct_message_earns_a_reply() {
        let event = message_event(
            crate::ConversationKind::Direct,
            false,
            false,
            "我今天辞职了。",
        );
        let activations = Vec::new();
        let assessment = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );
        assert!(
            assessment.is_speak(),
            "私聊必须换来一次开口，实际 {:?}",
            assessment.decision()
        );
        assert!(assessment.decision().calls_the_model());
        let brief = assessment.brief();
        assert_eq!(brief.motive(), ExpressionMotive::CheckIn);
    }

    /// **发言单能渲染成有界的约束行，而且读不成"必须开口"。**
    ///
    /// 这张单子以前在生产里零读者（宿主一个字段都没读），修法是把它真的念给模型
    /// 听——所以"渲染出来长什么样"从此是契约的一部分：动机、想说的程度、语气、
    /// 本来就想提的事都要在，行数与每行长度都有界，而且**不能有一行读成命令**
    /// （发言单是入场券不是命令：模型仍然可以返回 `Noop`）。
    #[test]
    fn the_brief_renders_bounded_constraint_lines() {
        let event = message_event(
            crate::ConversationKind::Direct,
            false,
            false,
            "我今天辞职了。",
        );
        let activations = Vec::new();
        let assessment = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );
        let brief = assessment.brief();

        let lines = brief.render_lines();
        assert!(!lines.is_empty(), "开口的那一轮必须给得出约束");
        assert_eq!(lines[0], format!("动机：{}", brief.motive().label()));
        assert!(
            lines.iter().any(|line| line.starts_with("想说的程度：")),
            "有多想说是这张单子存在的理由之一：{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("语气：")),
            "语气约束要带上：{lines:?}"
        );
        for line in &lines {
            assert!(
                line.chars().count() <= MAX_BRIEF_LINE_CHARS + "本来就想提：".chars().count(),
                "每一行都要有界：{line}"
            );
            assert!(!line.contains('\n'), "一行就是一行：{line}");
        }
        // 固定三行 + 至多 `must_address` 条。
        assert!(lines.len() <= 3 + brief.must_address().len());
    }

    /// **场景 3：想说但不适合说。** 冲动很高，社交风险更高 → 沉默。
    #[test]
    fn high_impulse_with_higher_social_risk_stays_silent() {
        let event = message_event(crate::ConversationKind::Group, false, false, "在吗");
        let open_loop_id = crate::OpenLoopId::new();
        let activations = vec![activation(open_loop_id, 0.95, true)];
        let mut view = input(&event, &activations);
        view.source = ExpressionSource::Inbound {
            event: &event,
            attention: AttentionResult {
                disposition: crate::AttentionDisposition::Attend,
                reason: crate::AttentionReason::RelevantEvent,
                salience: 70,
            },
        };
        let person = PersonId::new();
        view.relation = Some(RelationState {
            person_id: person,
            familiarity: 0.1,
            affinity: -0.4,
            trust: -0.5,
            comfort: -0.6,
            tension: 0.95,
        });
        view.affect = AffectState {
            valence: -0.6,
            arousal: 0.8,
            social_energy: 0.9,
            curiosity: 0.7,
        };

        let assessment =
            ExpressionSystem::with_defaults().assess(&view, crate::ExpressionVerdict::Approve);
        let silence = assessment.decision().silence().expect("张力拉满时不该开口");
        assert_eq!(silence.reason(), ExpressionSilenceReason::Suppressed);
        assert!(
            silence.had_impulse(CognitiveParameters::default()),
            "这必须是\"想说但忍住了\"，不是\"没想说\"（impulse={}）",
            silence.impulse()
        );
        assert!(silence.social_risk() > silence.impulse());
    }

    /// **场景 4：等待。** 有话想说、时机不对 → Wait；到点之后同一个未结之事
    /// 会让判定变成 Speak。
    #[test]
    fn waiting_becomes_speaking_when_the_loop_comes_due() {
        let event = message_event(crate::ConversationKind::Group, false, false, "随便聊聊");
        let open_loop_id = crate::OpenLoopId::new();
        let waiting_activations = vec![activation(open_loop_id, 0.8, false)];
        let mut view = input(&event, &waiting_activations);
        view.source = ExpressionSource::Inbound {
            event: &event,
            attention: AttentionResult {
                disposition: crate::AttentionDisposition::Attend,
                reason: crate::AttentionReason::RelevantEvent,
                salience: 70,
            },
        };
        view.pending_expectations = 1;
        let waiting =
            ExpressionSystem::with_defaults().assess(&view, crate::ExpressionVerdict::Approve);
        let wait = waiting.decision().wait().expect("时机不对应当 Wait");
        assert_eq!(wait.reason(), ExpressionWaitReason::AwaitingOtherPerson);
        assert!(!waiting.decision().calls_the_model());

        // 同一件未结之事到点了：判定改成开口。
        let due_activations = vec![activation(open_loop_id, 0.8, true)];
        let mut due_view = input(&event, &due_activations);
        due_view.source = ExpressionSource::Inbound {
            event: &event,
            attention: view
                .source
                .attention()
                .expect("the inbound source always carries its attention"),
        };
        due_view.pending_expectations = 1;
        let speaking =
            ExpressionSystem::with_defaults().assess(&due_view, crate::ExpressionVerdict::Approve);
        assert!(
            speaking.is_speak(),
            "到点之后应当开口，实际 {:?}",
            speaking.decision()
        );
    }

    /// 一个还没到点的未结之事会把判定推成"等到那个时间点再说"，
    /// 而那个时间点会随 Wait 一起交出去，落成未结之事。
    #[test]
    fn a_future_deadline_is_carried_into_the_wait() {
        let event = message_event(crate::ConversationKind::Direct, false, false, "在吗");
        let due = Utc::now() + chrono::Duration::hours(3);
        let activations = vec![
            OpenLoopActivation::new(crate::OpenLoopId::new(), 0.7, false, Some(due), "晚上再聊")
                .expect("valid"),
        ];
        let view = input(&event, &activations);
        let assessment =
            ExpressionSystem::with_defaults().assess(&view, crate::ExpressionVerdict::Approve);
        let wait = assessment.decision().wait().expect("还没到点就该等");
        assert_eq!(wait.reason(), ExpressionWaitReason::DeferredToDeadline);
        assert_eq!(wait.until(), Some(due));
        assert_eq!(wait.summary(), "晚上再聊");
    }

    /// 要求她停下时，这一轮不是"她决定沉默"，是根本不该有输出。
    #[test]
    fn a_stop_request_is_not_her_decision_to_stay_quiet() {
        let mut event = message_event(crate::ConversationKind::Direct, false, false, "别说了");
        let WorldEventKind::MessageReceived(message) = event.kind().clone() else {
            unreachable!()
        };
        let mut message = message;
        message.stop_requested = true;
        event = WorldEvent::message_received(EventPriority::Normal, message);
        let activations = Vec::new();
        let assessment = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );
        assert_eq!(
            assessment
                .decision()
                .silence()
                .map(ExpressionSilence::reason),
            Some(ExpressionSilenceReason::ReplyNotAllowed)
        );
    }

    /// 刚说完话的冷却期内她不会**主动**再说一遍，除非事情紧急。
    ///
    /// 用的是群聊里一条没点她名的高优先级消息：那是冷却真正要压住的场合——
    /// 她刚在群里说过话，接着又插一句。私聊不在此列（见下一条测试）。
    #[test]
    fn a_recent_utterance_costs_her_an_unprompted_turn() {
        let event = message_event(crate::ConversationKind::Group, false, false, "在吗");
        let conversation_id = match event.scope() {
            EventScope::Conversation { conversation_id } => conversation_id,
            _ => unreachable!(),
        };
        // 用真实的 `WorkingState` 造快照：`ConversationSnapshot` 的构造器是私有的，
        // 而且这样做顺带证明了"她刚说过话"这件事确实是从工作状态读出来的。
        let now = Utc::now();
        let mut state =
            crate::WorkingState::new(crate::WorkingStateConfig::default()).expect("valid config");
        let sent = WorldEvent::new(
            now - chrono::Duration::seconds(30),
            EventScope::Conversation { conversation_id },
            EventPriority::Normal,
            WorldEventKind::MessageSent(crate::MessageSentEvent {
                message_id: MessageId::new(),
                conversation_id,
                timestamp: now - chrono::Duration::seconds(30),
                content: None,
            }),
        );
        state
            .observe(&sent, crate::AttentionSystem.evaluate(&sent))
            .expect("observing a sent message");
        let conversation = state
            .conversation(conversation_id)
            .expect("刚刚观察过的会话");
        let due = now + chrono::Duration::hours(4);
        let activations = vec![
            OpenLoopActivation::new(crate::OpenLoopId::new(), 0.9, false, Some(due), "那件事")
                .expect("valid"),
        ];
        let mut view = input(&event, &activations);
        view.source = ExpressionSource::Inbound {
            event: &event,
            attention: AttentionResult {
                disposition: crate::AttentionDisposition::Attend,
                reason: crate::AttentionReason::RelevantEvent,
                salience: 70,
            },
        };
        view.conversation = Some(&conversation);
        view.relation = Some(RelationState {
            person_id: PersonId::new(),
            familiarity: 0.9,
            affinity: 0.5,
            trust: 0.5,
            comfort: 0.9,
            tension: 0.0,
        });
        view.now = now;

        // **冷却是 Executive 的裁决，不是判定的结论。** 判定层只回答"她有多想说"，
        // 这一条测试因此分两半：先问 Executive 许不许开口，再把它喂给判定。
        let executive = crate::ExecutiveController::default();
        let scope = crate::ExecutiveScope::Conversation { conversation_id };
        executive.record_expression(&scope, now - chrono::Duration::seconds(30));
        let verdict = executive.evaluate_expression(
            &scope,
            &crate::ExpressionRequest {
                addressed: false,
                urgency: 0.0,
                deliverable: true,
                system_load: None,
            },
            now,
        );
        assert_eq!(
            verdict,
            crate::ExpressionVerdict::Veto(crate::ExpressionVetoReason::CooldownActive),
            "刚说过话就不该再主动开口"
        );

        let assessment = ExpressionSystem::with_defaults().assess(&view, verdict);
        assert_eq!(
            assessment
                .decision()
                .silence()
                .map(ExpressionSilence::reason),
            Some(ExpressionSilenceReason::AlreadyExpressed)
        );
        assert!(!assessment.decision().calls_the_model());

        // 冲她来的话不受冷却影响：Executive 那道闸只压主动开口。
        let addressed =
            executive.evaluate_expression(&scope, &crate::ExpressionRequest::inbound(true), now);
        assert!(addressed.is_approved(), "答话不该被自己的冷却挡住");
    }

    /// **被搭话永远不被冷却压住。**
    ///
    /// 冷却是防她连着冒泡的，不是防她答话的。把私聊里的一句问话按冷却驳回去，
    /// 就等于她因为三十秒前回过一句话而无视了对方——那是行为回归，不是克制。
    #[test]
    fn being_addressed_is_never_blocked_by_her_own_cooldown() {
        let event = message_event(crate::ConversationKind::Direct, false, false, "在吗");
        let conversation_id = match event.scope() {
            EventScope::Conversation { conversation_id } => conversation_id,
            _ => unreachable!(),
        };
        let now = Utc::now();
        let mut state =
            crate::WorkingState::new(crate::WorkingStateConfig::default()).expect("valid config");
        let sent = WorldEvent::new(
            now - chrono::Duration::seconds(5),
            EventScope::Conversation { conversation_id },
            EventPriority::Normal,
            WorldEventKind::MessageSent(crate::MessageSentEvent {
                message_id: MessageId::new(),
                conversation_id,
                timestamp: now - chrono::Duration::seconds(5),
                content: None,
            }),
        );
        state
            .observe(&sent, crate::AttentionSystem.evaluate(&sent))
            .expect("observing a sent message");
        let conversation = state.conversation(conversation_id).expect("快照");
        let activations = Vec::new();
        let mut view = input(&event, &activations);
        view.conversation = Some(&conversation);
        view.now = now;
        assert!(
            ExpressionSystem::with_defaults()
                .assess(&view, crate::ExpressionVerdict::Approve)
                .is_speak(),
            "五秒前说过话不该让她无视一句私聊"
        );
    }

    /// 未结之事被激活时，"同一条观察"在她眼里更扎眼——这是 Attention ↑ 的落点。
    #[test]
    fn an_activated_loop_escalates_attention_and_the_drive() {
        let event = message_event(crate::ConversationKind::Group, true, false, "在吗");
        let quiet = Vec::new();
        let baseline = ExpressionSystem::with_defaults()
            .assess(&input(&event, &quiet), crate::ExpressionVerdict::Approve);

        let activations = vec![activation(crate::OpenLoopId::new(), 0.9, true)];
        let escalated = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );

        assert!(escalated.impulse().attention_escalation() > 0.0);
        assert!(escalated.impulse().drive().relevance > baseline.impulse().drive().relevance);
        assert!(escalated.impulse().drive().unresolved > baseline.impulse().drive().unresolved);
        assert!(escalated.impulse().strength() > baseline.impulse().strength());
    }

    /// **她是谁，和"她现在怎么样"一样是判定的输入。**
    ///
    /// 同一个事件、同一份情绪、同一段关系，只有稳定人格倾向不同：
    /// 好奇、爱玩、坦率的那一套让她更想说；含蓄、独立、有耐性的那一套让她
    /// 更不想说；没有自模型时落在两者之间。
    ///
    /// 这条测试守的是用户 §十一 那条：`Personality = Identity + 经验 + 当下状态`。
    /// 在此之前 Core 里恰恰是反的——决定"要不要说"的那一步看不到她是谁。
    #[test]
    fn her_traits_move_how_much_she_wants_to_speak() {
        let event = message_event(crate::ConversationKind::Direct, false, false, "在吗");
        let activations = Vec::new();

        let bold = PersonalityFactors::new(1.0, 1.0, 0.2, 0.8, 1.0, 0.2, 1.0).expect("valid");
        let shy = PersonalityFactors::new(0.1, 0.1, 0.9, 0.2, 0.5, 1.0, 0.5).expect("valid");
        let system = ExpressionSystem::with_defaults();

        let mut without = input(&event, &activations);
        without.personality = None;
        let mut with_bold = input(&event, &activations);
        with_bold.personality = Some(bold);
        let mut with_shy = input(&event, &activations);
        with_shy.personality = Some(shy);

        let without = system.assess(&without, crate::ExpressionVerdict::Approve);
        let with_bold = system.assess(&with_bold, crate::ExpressionVerdict::Approve);
        let with_shy = system.assess(&with_shy, crate::ExpressionVerdict::Approve);

        assert_eq!(
            without.impulse().personality_influence(),
            0.0,
            "没有自模型时，人格不该凭空参与"
        );
        assert!(with_bold.impulse().personality_influence() > 0.0);
        assert!(
            with_bold.impulse().strength() > without.impulse().strength(),
            "外向那一套应当让她更想说：{} vs {}",
            with_bold.impulse().strength(),
            without.impulse().strength()
        );
        assert!(
            with_shy.impulse().strength() < without.impulse().strength(),
            "含蓄那一套应当让她更不想说：{} vs {}",
            with_shy.impulse().strength(),
            without.impulse().strength()
        );
        // 三档都还是"该说"——人格移动的是门槛附近的判断，不是把私聊变成不回。
        assert!(with_bold.is_speak() && without.is_speak() && with_shy.is_speak());
    }

    /// 没有自模型时，判定必须与"人格这一项不存在"逐位相同——V1 宿主的行为不变。
    #[test]
    fn an_absent_self_model_changes_nothing() {
        let event = message_event(crate::ConversationKind::Group, true, false, "在吗");
        let activations = Vec::new();
        let baseline = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );

        // 把 `trait_influence` 调到两个极端：没有自模型时它都不该起作用。
        for influence in [0.0_f32, 1.0] {
            let params = CognitiveParameters {
                trait_influence: influence,
                ..CognitiveParameters::default()
            };
            let system = ExpressionSystem::new(params).expect("valid parameters");
            let mut view = input(&event, &activations);
            view.personality = None;
            let assessment = system.assess(&view, crate::ExpressionVerdict::Approve);
            assert_eq!(
                assessment.impulse().strength(),
                baseline.impulse().strength(),
                "trait_influence={influence} 在没有自模型时不该改变任何东西"
            );
            assert_eq!(assessment.impulse().personality_influence(), 0.0);
        }
    }

    /// **判断力差该让她收敛，不该让她闭嘴、也不该让她照旧。**
    ///
    /// 这是"世界模型 → 她自己"那条通道的落点：世界模型的校准准确度进到这里，
    /// 改变的是**她开口的期望价值**——而它是有下界的，一个总猜错的人更需要问
    /// 一句，不是更不需要。
    #[test]
    fn poor_calibration_makes_her_hold_back_without_silencing_her() {
        let event = message_event(crate::ConversationKind::Direct, false, false, "在吗");
        let activations = Vec::new();
        let system = ExpressionSystem::with_defaults();

        let mut no_samples = input(&event, &activations);
        no_samples.self_assurance = SelfAssessment::steady();
        let mut poor = input(&event, &activations);
        poor.self_assurance = struggling_assessment();
        let mut perfect = input(&event, &activations);
        perfect.self_assurance = confident_assessment();

        let unknown = system.assess(&no_samples, crate::ExpressionVerdict::Approve);
        let poor = system.assess(&poor, crate::ExpressionVerdict::Approve);
        let perfect = system.assess(&perfect, crate::ExpressionVerdict::Approve);

        assert!(
            poor.impulse().drive().expected_value < unknown.impulse().drive().expected_value,
            "最近老判断错，她开口的期望价值必须降下来"
        );
        assert_eq!(
            perfect.impulse().drive().expected_value,
            unknown.impulse().drive().expected_value,
            "校准满分与没有样本都不该打折"
        );
        assert!(poor.impulse().strength() < unknown.impulse().strength());
        assert!(
            poor.is_speak(),
            "判断力差不该把一句私聊判成不回——该收敛，不该闭嘴"
        );
    }

    /// 从账本里真造一份"跨领域持续失败"的读数（而不是手工塞一个数）。
    fn struggling_assessment() -> SelfAssessment {
        let mut ledger = crate::CalibrationLedger::default();
        let now = Utc::now();
        for domain in ["search", "mail", "calendar"] {
            for _ in 0..4 {
                ledger
                    .observe(
                        crate::CalibrationScope::domain(domain),
                        crate::CalibrationOutcome::Missed { magnitude: 1.0 },
                        now,
                    )
                    .expect("valid observation");
            }
        }
        ledger.self_assessment(now)
    }

    /// 反过来的那一份：都准。
    fn confident_assessment() -> SelfAssessment {
        let mut ledger = crate::CalibrationLedger::default();
        let now = Utc::now();
        for domain in ["search", "mail", "calendar"] {
            for _ in 0..4 {
                ledger
                    .observe(
                        crate::CalibrationScope::domain(domain),
                        crate::CalibrationOutcome::Confirmed,
                        now,
                    )
                    .expect("valid observation");
            }
        }
        ledger.self_assessment(now)
    }

    /// 没样本就是没样本：`steady()` 不该影响任何一项。
    #[test]
    fn unknown_assurance_leaves_every_factor_alone() {
        let event = message_event(crate::ConversationKind::Group, true, false, "在吗");
        let activations = Vec::new();
        let baseline = ExpressionSystem::with_defaults().assess(
            &input(&event, &activations),
            crate::ExpressionVerdict::Approve,
        );
        let mut view = input(&event, &activations);
        view.self_assurance = SelfAssessment::steady();
        let assessment =
            ExpressionSystem::with_defaults().assess(&view, crate::ExpressionVerdict::Approve);
        assert_eq!(
            assessment.impulse().strength(),
            baseline.impulse().strength()
        );
        assert_eq!(SelfAssessment::steady().confidence_factor(), 1.0);
        assert_eq!(SelfAssessment::steady().confidence(), None);
    }

    /// 人格倾向自己也必须有界：越界要被拒，而不是被夹掉。
    #[test]
    fn personality_factors_are_validated() {
        assert!(PersonalityFactors::new(0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5).is_ok());
        assert!(matches!(
            PersonalityFactors::new(1.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5),
            Err(ExpressionConfigError::OutOfRange { .. })
        ));
        assert!(matches!(
            PersonalityFactors::new(f32::NAN, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5),
            Err(ExpressionConfigError::OutOfRange { .. })
        ));
    }

    /// 冲动权重表必须归一：否则"冲动落在 0..=1"只是碰巧。
    #[test]
    fn a_non_normalized_weight_table_is_refused() {
        let params = CognitiveParameters {
            drive_weights: ExpressionWeights {
                relevance: 0.9,
                ..ExpressionWeights::default()
            },
            ..CognitiveParameters::default()
        };
        assert!(matches!(
            params.validate(),
            Err(ExpressionConfigError::WeightsNotNormalized { .. })
        ));
        assert!(ExpressionSystem::new(params).is_err());
    }

    /// 未结之事的激活度：越老、越到点、越贴题，越容易被想起来。
    #[test]
    fn activation_ranks_a_due_and_relevant_loop_above_a_stale_unrelated_one() {
        let now = Utc::now();
        let tuning = OpenLoopTuning::default();
        let owner = Owner::Global;
        let relevant = OpenLoop::from_draft(
            crate::OpenLoopId::new(),
            &crate::OpenLoopDraft::new(owner, OpenLoopKind::FollowUp, "辞职那件事怎么样了")
                .expect("valid draft")
                .with_salience(70)
                .expect("valid salience"),
            now - chrono::Duration::days(3),
        )
        .expect("valid open loop");
        let unrelated = OpenLoop::from_draft(
            crate::OpenLoopId::new(),
            &crate::OpenLoopDraft::new(owner, OpenLoopKind::FutureEvent, "下个月的展会")
                .expect("valid draft")
                .with_salience(70)
                .expect("valid salience"),
            now,
        )
        .expect("valid open loop");

        let activations =
            crate::activate_open_loops(&[unrelated, relevant.clone()], "辞职", now, tuning);
        let best = activations.first().expect("至少有一条被激活");
        assert_eq!(best.open_loop_id(), relevant.id());
        assert!(best.activation() > 0.0);
    }
}
