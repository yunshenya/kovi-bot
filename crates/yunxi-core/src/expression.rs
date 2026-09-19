//! 表达冲动与"说不说、什么时候说"的判定。
//!
//! **这是本次演进里最重要的一条边界**：`yunxi-core` 先给出她**是否表达**
//! 的有界提案，模型基于完整上下文接受它或请求改判，Core 再执行最终硬约束。
//! 它不是把"她想不想说话"外包给语言模型，也不是让一次局部判定不可逆地吞掉
//! 模型能看见的记忆、心智与世界状态。
//!
//! 本模块把这件事拿回来，做成一条可测、可解释、可配置的判定：
//!
//! ```text
//! Event → Attention → Appraisal（六项冲动 + 社交风险）→ Proposal
//!                                                      ⇄ Model plan
//!                                                      → Core constraints
//!                                                      → Final decision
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

use crate::SpeakTarget;
use crate::identity::{ConversationId, PersonId};
use serde::{Deserialize, Serialize};

// 驱动层已独立成模块（v2：`expression_drive → impulse` 属于表达驱动层）。
// 这里保留转口，调用点不必跟着改；等 P9 收尾时再决定要不要把调用点改成新路径。
pub use crate::expression_drive::{
    CognitiveParameters, ExpressionConfigError, ExpressionDrive, ExpressionInput, ExpressionMotive,
    ExpressionReasonTag, ExpressionRiskWeights, ExpressionSource, ExpressionWeights,
    InitiativeSignals, PersonalityFactors, RelevanceTable, SelfAssurance, is_addressed_to_her,
};
#[allow(unused_imports)]
use crate::expression_drive::{
    attention_escalation_of, blend_with_personality, drive_of, max_activation, personality_value,
    push_reason, received, relevance_of, repetition_pressure, social_risk_of, source_is_for_her,
    urgency_of,
};

// 判定归执行层（v2：`executive → speak / wait / silence`）。转口保证 lib.rs 与
// 全仓调用点不必跟着改。
pub use crate::executive::decision::{
    ExpressionAuthority, ExpressionDecision, ExpressionSilence, ExpressionSilenceReason,
    ExpressionWait, ExpressionWaitReason, expression_authority,
};

// 冲动层同样已独立（v2：驱动层的第二格 `impulse`）。
pub use crate::executive::decision::{MAX_BRIEF_LINE_CHARS, MAX_BRIEF_MUST_ADDRESS};
use crate::executive::decision::{bounded_line, target_of};
use crate::impulse::impulse_of;
pub use crate::impulse::{ExpressionImpulse, ImpulseDisposition};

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

/// Core 交给模型的表达约束。
///
/// **它是输出约束，不是最终处置。** Core 已经算好真要表达时该对谁说、因为什么、
/// 必须提到什么；模型可以接受 Core 的候选，也可以基于完整上下文请求改判。最终
/// 能不能执行仍由 Core 的权限、能力、限频、预算与仲裁约束决定。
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

    /// 把这份表达约束渲染成**有界的约束行**，供提示词使用。
    ///
    /// # 它是什么，不是什么（照抄本类型的契约，别在这里加码）
    ///
    /// 这是**约束**，不是替模型做最终决定：Core 已经算好真要表达时对谁说、
    /// 因为什么、必须提到什么；模型仍可接受候选或请求改判。所以下面每一行
    /// 都只描述"真要说的时候要满足什么"，没有一行能读成"必须开口"。
    ///
    /// 形状由 Core 定（几条、每条多长），宿主只负责加自己的措辞——与
    /// [`crate::memory::profile_lines`] 同一条分工。这也是这份约束以前**生产零读者**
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

/// Core 对这一轮"说 / 等 / 沉默"的有界提案。
///
/// 这是 Expression 与 Model 的双向契约：模型看见 Core 的候选与发言约束，
/// 用自己的 [`crate::DecisionPlan`] 接受或请求改判；Core 再施加不可绕过的
/// 权限、能力、限频、预算与仲裁约束。协议只有这一轮，不产生无界反复询问。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpressionProposal {
    decision: ExpressionDecision,
    authority: ExpressionAuthority,
    brief: ExpressionBrief,
}

impl ExpressionProposal {
    #[must_use]
    pub const fn decision(&self) -> &ExpressionDecision {
        &self.decision
    }

    #[must_use]
    pub const fn authority(&self) -> ExpressionAuthority {
        self.authority
    }

    #[must_use]
    pub const fn brief(&self) -> &ExpressionBrief {
        &self.brief
    }

    /// 供模型提示词使用的有界协议行。
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(5 + self.brief.must_address().len());
        lines.push(match &self.decision {
            ExpressionDecision::Speak => "Core 候选：开口。".to_owned(),
            ExpressionDecision::Wait(wait) => format!(
                "Core 候选：等待（{}）。",
                expression_wait_reason_label(wait.reason())
            ),
            ExpressionDecision::Silence(silence) => format!(
                "Core 候选：沉默（{}）。",
                expression_silence_reason_label(silence.reason())
            ),
        });
        lines.push(match self.authority {
            ExpressionAuthority::Prohibited => {
                "约束级别：禁止输出；该提案不应进入模型。".to_owned()
            }
            ExpressionAuthority::Protected => {
                "约束级别：必须处理；沉默或等待只能作为风险提示。".to_owned()
            }
            ExpressionAuthority::Ordinary => {
                "约束级别：普通；可接受候选，也可基于完整上下文请求改判。".to_owned()
            }
        });
        lines.extend(self.brief.render_lines());
        lines
    }
}

/// 等待理由的短标签。**只有这一份定义**：提示词渲染与类型化状态投影共用它，
/// 免得同一件事在两个地方各写一套措辞。
#[must_use]
pub const fn expression_wait_reason_label(reason: ExpressionWaitReason) -> &'static str {
    match reason {
        ExpressionWaitReason::AwaitingOtherPerson => "正在等对方或相关事件",
        ExpressionWaitReason::DeferredToDeadline => "更合适的时机尚未到",
        ExpressionWaitReason::LowEnergyMoment => "当前精力不足且并不紧急",
    }
}

/// 沉默理由的短标签。与 [`expression_wait_reason_label`] 同理，只留一份。
#[must_use]
pub const fn expression_silence_reason_label(reason: ExpressionSilenceReason) -> &'static str {
    match reason {
        ExpressionSilenceReason::NoImpulse => "没有形成足够的表达冲动",
        ExpressionSilenceReason::Suppressed => "社交风险压过了表达冲动",
        ExpressionSilenceReason::AlreadyExpressed => "表达冷却仍在生效",
        ExpressionSilenceReason::NotForHer => "这句话不是冲她来的",
        ExpressionSilenceReason::ReplyNotAllowed => "本轮不允许回复",
        ExpressionSilenceReason::NoDeliverableTarget => "没有可投递目标",
        ExpressionSilenceReason::DailyLimitReached => "当日表达配额已用完",
        ExpressionSilenceReason::SystemBusy => "系统负载不允许继续表达",
        ExpressionSilenceReason::LowSocialEnergy => "社交电量不足",
        ExpressionSilenceReason::NoGroundedSignal => "没有有据可依的表达理由",
        ExpressionSilenceReason::NotTheRightMoment => "当前时机不合适",
    }
}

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
    pub fn proposal(&self, authority: ExpressionAuthority) -> ExpressionProposal {
        ExpressionProposal {
            decision: self.decision.clone(),
            authority,
            brief: self.brief.clone(),
        }
    }

    #[must_use]
    pub const fn is_speak(&self) -> bool {
        matches!(self.decision, ExpressionDecision::Speak)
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
        let impulse = impulse_of(input, params, drive, social_risk, escalation);
        // 判定归执行层（v2：`executive → speak/wait/silence`）。
        let decision =
            crate::executive::decision::decide(input, &impulse, verdict, params, &mut reasons);
        // 表达约束**无条件**算出来：复核协议需要它在候选不是 `Speak` 时也作数。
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
        restraint: impulse.social_risk().clamp(0.0, 1.0),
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
        urgency: impulse.urgency(),
        impulse: impulse.strength(),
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
    if impulse.drive().unresolved > 0.0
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

#[cfg(test)]
mod tests {
    use crate::executive::plan::{AffectState, RelationState};
    use crate::motivation::open_loop::{OpenLoopActivation, OpenLoopTuning};
    use crate::perception::attention::AttentionResult;
    use crate::perception::event::WorldEventKind;
    use chrono::Utc;

    use super::*;
    use crate::SelfAssessment;
    use crate::identity::Owner;
    use crate::identity::{MessageId, PersonId};
    use crate::motivation::open_loop::{OpenLoop, OpenLoopKind};
    use crate::perception::event::{
        EventPriority, EventScope, MessageContent, MessageReceivedEvent, WorldEvent,
    };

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

    /// **念头不会自动把候选改成开口**：旁听的一句话，哪怕她正被念头推着，
    /// Core 给出的仍然是沉默候选。
    ///
    /// 这是"Thought 不直接发给用户"在表达这一层的落点：念头抬的是因子，判定与
    /// Executive 仍然挡在模型与动作前面。
    #[test]
    fn thoughts_alone_do_not_turn_ambient_chatter_into_a_speak_candidate() {
        let event = message_event(crate::ConversationKind::Group, false, false, "哈哈哈");
        let activations = Vec::new();
        let mut view = input(&event, &activations);
        view.thought_pressure = 0.9;
        let assessment =
            ExpressionSystem::with_defaults().assess(&view, crate::ExpressionVerdict::Approve);
        assert!(
            matches!(assessment.decision(), ExpressionDecision::Silence(_)),
            "光有念头不该让一句旁听闲聊变成开口候选：{:?}",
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
        let brief = assessment.brief();
        assert_eq!(brief.motive(), ExpressionMotive::CheckIn);
    }

    /// **表达约束能渲染成有界的约束行，而且读不成"必须开口"。**
    ///
    /// 这份约束以前在生产里零读者（宿主一个字段都没读），修法是把它真的念给模型
    /// 听——所以"渲染出来长什么样"从此是契约的一部分：动机、想说的程度、语气、
    /// 本来就想提的事都要在，行数与每行长度都有界，而且**不能有一行读成命令**
    /// （表达提案是一次复核输入，不是命令：模型仍然可以返回 `Noop`）。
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
