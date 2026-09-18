//! 执行层的表达决策：说、等，还是沉默（v2：`executive → (speak / wait / silence)`）。
//!
//! 判定**归执行层**：这里放的是判定的词汇（决定、沉默理由、等待理由、授权拒绝）与
//! 判定的逻辑本身（`decide`）。驱动层只负责算"她有多想说"（`expression_drive` →
//! `impulse`），把冲动**交给**这里；执行层不回头调用驱动层，所以编排留在
//! `crate::expression`（它按 驱动 → 冲动 → 判定 → 发言单 的顺序调用各层）。
//!
//! 三种"不说话"必须分得开，这也是它们住在一起的原因：
//! 1. [`ExpressionSilenceReason::NoImpulse`]——她压根没想说什么；
//! 2. [`ExpressionSilenceReason::Suppressed`]——她很想说，但场合不适合；
//! 3. [`ExpressionWaitReason`]——她想说、也会说，只是不是现在（落成未结之事）。

use crate::executive::ExpectationId;
use crate::expression_drive::{
    CognitiveParameters, ExpressionInput, ExpressionReasonTag, ExpressionSource, push_reason,
    received, source_is_for_her,
};
use crate::identity::{EventId, OpenLoopId};
use crate::impulse::ExpressionImpulse;
use crate::perception::attention::AttentionResult;
use crate::{ExpressionVerdict, SpeakTarget};
use crate::{WorldEvent, WorldEventKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 每条最多这么多个字符。
pub const MAX_BRIEF_LINE_CHARS: usize = 160;
/// 一次判定里最多带几条"她本来就想提的事"。
pub const MAX_BRIEF_MUST_ADDRESS: usize = 3;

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
    if !source_is_for_her(&input.source)
        && input.pending_expectations > 0
        && impulse.urgency() <= 0.0
    {
        push_reason(reasons, ExpressionReasonTag::ExpectationPending);
        return Some(ExpressionWait {
            reason: ExpressionWaitReason::AwaitingOtherPerson,
            until: None,
            summary,
            urgency: impulse.urgency(),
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
            urgency: impulse.urgency(),
            created_at: input.now,
            source_event_id: input.source.event().map(WorldEvent::id),
            open_loop_id: Some(activation.open_loop_id()),
            expectation_id: None,
        });
    }

    // (c) 社交电量低，这件事又不紧急：缓一缓，而不是彻底放弃。
    if input.affect.social_energy < params.low_energy_floor
        && impulse.urgency() < params.low_energy_override_urgency
    {
        push_reason(reasons, ExpressionReasonTag::LowSocialEnergy);
        return Some(ExpressionWait {
            reason: ExpressionWaitReason::LowEnergyMoment,
            until: Some(input.now + chrono::Duration::from_std(params.energy_recovery_delay).ok()?),
            summary,
            urgency: impulse.urgency(),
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

pub(crate) fn bounded_line(value: &str) -> String {
    value
        .replace(['\n', '\r'], " ")
        .chars()
        .take(MAX_BRIEF_LINE_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// 这一轮能不能落到一个具体的投递点上；`None` 表示结构上就没有落点。
pub(crate) fn target_of(source: &ExpressionSource<'_>) -> Option<SpeakTarget> {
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

pub(crate) fn decide(
    input: &ExpressionInput<'_>,
    impulse: &ExpressionImpulse,
    verdict: ExpressionVerdict,
    params: CognitiveParameters,
    reasons: &mut Vec<ExpressionReasonTag>,
) -> ExpressionDecision {
    // 0. 这一轮不该有输出：这不是"她决定沉默"，是这一轮根本不存在输出。
    if let Some(reason) = hard_silence_of(input) {
        return ExpressionDecision::Silence(ExpressionSilence {
            reason,
            impulse: impulse.strength(),
            social_risk: impulse.social_risk(),
        });
    }

    let addressed = source_is_for_her(&input.source);
    if !addressed {
        push_reason(reasons, ExpressionReasonTag::NotAddressed);
    }

    // 1. 旁听，而且没有与她有关的未结之事：这条不是在跟她说话。
    if !addressed
        && impulse.drive().unresolved < params.expectation_pressure_gain
        && impulse.strength() < params.ambient_impulse_ceiling
    {
        return ExpressionDecision::Silence(ExpressionSilence {
            reason: ExpressionSilenceReason::NotForHer,
            impulse: impulse.strength(),
            social_risk: impulse.social_risk(),
        });
    }

    // 1.5 **Executive 的裁决。** 政策层在冲动层之上：这一轮配额用完、负载过高、
    //     冷却没过、或者根本没有落点，那么"她多想说"都不再是问题——
    //     用户要的优先级是 Hard Stop > MustHandle > Executive > Drive，
    //     这一道就是 Executive 那一层。
    if let Some(reason) = verdict.veto_reason() {
        return ExpressionDecision::Silence(ExpressionSilence {
            reason: silence_reason_for(reason),
            impulse: impulse.strength(),
            social_risk: impulse.social_risk(),
        });
    }

    // 2. 没有产生表达冲动。
    if impulse.strength() < params.expression_threshold {
        return ExpressionDecision::Silence(ExpressionSilence {
            reason: ExpressionSilenceReason::NoImpulse,
            impulse: impulse.strength(),
            social_risk: impulse.social_risk(),
        });
    }

    // 3. 有冲动，但社交风险压过了它——"想说"与"应该说"的分界。
    if impulse.social_risk() >= impulse.strength() + params.silence_risk_margin {
        push_reason(reasons, ExpressionReasonTag::HighTension);
        return ExpressionDecision::Silence(ExpressionSilence {
            reason: ExpressionSilenceReason::Suppressed,
            impulse: impulse.strength(),
            social_risk: impulse.social_risk(),
        });
    }

    // 5. 想说，也该说，但不是现在 → 变成一件未结之事。
    if let Some(wait) = wait_of(input, impulse, params, reasons) {
        return ExpressionDecision::Wait(wait);
    }

    if target_of(&input.source).is_none() {
        return ExpressionDecision::Silence(ExpressionSilence {
            reason: ExpressionSilenceReason::NoDeliverableTarget,
            impulse: impulse.strength(),
            social_risk: impulse.social_risk(),
        });
    }
    // 6. **宿主那把尺子。** 主动开口那一轮多一道宿主自己配的门槛（它比表达阈值
    //    高一点点，是"她主动找人"与"她回话"分开调的那一处）。它量的是同一个冲动，
    //    所以理由与表达阈值共用 `NoImpulse`——两把尺子不构成两种答案。
    if let Some(signals) = input.source.initiative()
        && (impulse.strength() * 100.0).round() < f32::from(signals.minimum_salience)
    {
        return ExpressionDecision::Silence(ExpressionSilence {
            reason: ExpressionSilenceReason::NoImpulse,
            impulse: impulse.strength(),
            social_risk: impulse.social_risk(),
        });
    }
    ExpressionDecision::Speak
}
