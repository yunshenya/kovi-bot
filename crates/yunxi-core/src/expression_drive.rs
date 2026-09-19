//! 表达驱动层：她**有多想说**。
//!
//! 这一段回答的是"她为什么想说"，不是"她该不该说"——后者是执行层的判定
//! （v2：`expression_drive → impulse` 属于驱动层，`executive → speak/wait/silence`
//! 才是判断）。分开的理由是这条边界上最容易犯的错：把风险并进驱动，于是
//! "她为什么想说"与"她为什么没说"混成一个数，再也解释不清。
//!
//! ```text
//! 事件 / 来源 / 主动读数  →  六项冲动来源（ExpressionDrive）
//!                          →  按 ExpressionWeights 折成强度
//!                          →  减掉 ExpressionRiskWeights 说的那几项风险
//! ```
//!
//! 这里的每一项都有名字与口径（[`CognitiveParameters`]），不接受散在各处的
//! `score += 0.17`。本层不判定、不调模型、不落库：它只把"有多想说"算出来。

use crate::executive::ExpectationId;
use crate::executive::plan::{AffectState, AffectTuning, RelationState};
use crate::memory::EncodingTuning;
use crate::motivation::goal::Goal;
use crate::motivation::open_loop::{OpenLoopActivation, OpenLoopTuning};
use crate::perception::attention::AttentionResult;
use crate::prediction::ExpectationTuning;
use crate::state::working::ConversationSnapshot;
use crate::{SelfModelSnapshot, TraitName};
use crate::{SpeakTarget, WorldEvent, WorldEventKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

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
/// 她对自己判断力的把握——由 [`crate::CalibrationLedger`] **算出来**。
///
/// 它是校准机制的出口，而不是一个自己攒出来的总分：一个工具坏掉时它是
/// `None`，表达判定一分都不动；只有**持续、跨领域**的失败才会让它降下来。
/// 详见 [`crate::calibration`]。
pub type SelfAssurance = crate::SelfAssessment;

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

pub(crate) fn push_reason(reasons: &mut Vec<ExpressionReasonTag>, reason: ExpressionReasonTag) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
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

pub(crate) fn received(event: &WorldEvent) -> Option<&crate::MessageReceivedEvent> {
    match event.kind() {
        WorldEventKind::MessageReceived(message) => Some(message),
        _ => None,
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
/// 因子、同一张权重表、同一组阈值和同一份表达提案。不同的只有"相关性"从哪里来：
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
    /// 想说的话（落成未结之事、或进入表达提案）。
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

/// 把"当下状态"与"稳定倾向"按 `trait_influence` 混成一个因子。
///
/// 没有自模型时**原样返回状态**——这不是"按 0.5 混"，而是"这一维没有信息"，
/// 两者的区别正是 V1 宿主行为不变的关键。
pub(crate) fn blend_with_personality(state: f32, trait_value: Option<f32>, influence: f32) -> f32 {
    match trait_value {
        Some(trait_value) => {
            (state * (1.0 - influence) + trait_value.clamp(0.0, 1.0) * influence).clamp(0.0, 1.0)
        }
        None => state,
    }
}

pub(crate) fn personality_value(
    personality: Option<PersonalityFactors>,
    pick: impl Fn(PersonalityFactors) -> f32,
) -> Option<f32> {
    personality.map(pick)
}

/// 判定的"这话是不是冲她说的"那一维。
///
/// 主动开口那条路上**没有这个疑问**：是她自己要说，不存在"她在旁听"这回事。
/// 所以它一律算"冲她说的"——旁听门、激活上限、冷却范围三处口径随之统一。
pub(crate) fn source_is_for_her(source: &ExpressionSource<'_>) -> bool {
    match source {
        ExpressionSource::Inbound { event, .. } => is_addressed_to_her(event),
        ExpressionSource::Initiative(_) => true,
    }
}

pub(crate) fn relevance_of(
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
pub(crate) fn attention_escalation_of(input: &ExpressionInput<'_>) -> f32 {
    let activation = max_activation(input.activations);
    let pressure = input.prediction_pressure.clamp(0.0, 1.0);
    // 自己主动开口时，理由本身就是"有据可依"，不需要再靠别人的话把它拽出来。
    let escalation = activation.max(pressure);
    match input.source.initiative() {
        Some(signals) => escalation.max(signals.grounding * 0.5),
        None => escalation,
    }
}

pub(crate) fn max_activation(activations: &[OpenLoopActivation]) -> f32 {
    activations
        .iter()
        .map(|activation| activation.activation())
        .fold(0.0_f32, f32::max)
}

pub(crate) fn drive_of(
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

pub(crate) fn social_risk_of(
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
pub(crate) fn repetition_pressure(input: &ExpressionInput<'_>, params: CognitiveParameters) -> f32 {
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

pub(crate) fn urgency_of(input: &ExpressionInput<'_>, params: CognitiveParameters) -> f32 {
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
