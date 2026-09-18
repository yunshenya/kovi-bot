//! 解释后事件：Core 关于"这条消息是什么意思"的契约。
//!
//! # 为什么要有这一层
//!
//! 在这之前，"她想说什么"是**散装布尔**：`addressed_to_agent`、`replies_to_agent`、
//! `continuation_to_agent`、`stop_requested`、`explicit_request` 各是一个字段，分别由
//! 宿主的不同规则填。于是三件事说不清：
//!
//! 1. **没有对象**：`replies_to_agent = true` 说的是"这条在答她的话"，不是"答给谁看"；
//! 2. **没有证据来源**：读日志的人分不清那一位是正则判的、映射表查的，还是模型理解的；
//! 3. **没有置信度**：一个关键点名的布尔与一次勉强的语义猜测长得一模一样。
//!
//! 这一层把那些标记收成一个**封闭的**解释结果：哪一类言语行为、对着谁、谁判的、
//! 有多大把握。它是 Core 的契约，识别能力由宿主提供——与
//! [`crate::InteractionCues`] 同一条边界：宿主那次理解跑完之后把结果交进来，
//! **Core 绝不为此再调一次模型**。
//!
//! # 主链
//!
//! ```text
//! 事件 → 解释结果（本模块） → 注意力 → 当前会话上下文
//! ```
//!
//! 解释结果挂在 [`crate::WorldEvent`] 的**信封**上（见 `WorldEvent::with_interpretation`），
//! 而不是挂在某一个 payload 结构体上：信封上挂可选注解是这个仓库既有的做法
//! （`actor` / `source_message_id` / `requested_message_count` 都是这么放的），
//! 好处是旧调用方一个字节都不用改。
//!
//! 没带解释结果的事件不会因此掉出这条链：入站消息按它自己的结构标记退回推导
//! （[`InterpretedMessage::from_legacy_markers`]），证据来源如实记成
//! [`InterpretationEvidence::HostDeclared`]。
//!
//! # 与"平台频道"的分工
//!
//! 这里的 [`InterpretationTarget`] 说的是**消息对着谁**，不是**这条消息从哪个平台
//! 频道来**。后者是 [`crate::ConversationKind`]（Direct / Group / System）与
//! `ChannelAdapter` 的 `PlatformId` 那一路，属于"平台频道"；而
//! [`crate::ConversationSnapshot`] 那一份（话题、参与者、最近事件）才是 Core 的
//! **当前会话上下文**。三者不要互相顶替：平台频道是**传输属性**，会话上下文是
//! **她自己的工作状态**，解释结果是**这条消息的语义**。

use crate::identity::{ConversationId, PersonId};
use crate::perception::event::MessageReceivedEvent;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 置信度的固定点刻度：千分位。
///
/// 用整数而不是 `f32` 是因为解释结果要进事件信封，而事件信封要求
/// `PartialEq + Eq`（浮点不满足 `Eq`，也让"同一份输入得到同一份事件"这条
/// 可重复性判据变得脆弱）。
pub const INTERPRETATION_CONFIDENCE_SCALE: f32 = 1_000.0;

/// 一条消息在说什么——**封闭的**言语行为词表。
///
/// 为什么封闭：开放词表会让"这句话算哪一类"变成宿主与 Core 各说各话；封闭词表下
/// 新增一类必须动 Core，也就能顺带判一遍"有没有人为它接消费者"。
///
/// 认不出来的**不许猜**：填 [`SpeechAct::Unknown`]，而不是挑一个最像的。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpeechAct {
    /// 要她做一件事。
    Request,
    /// 纠正她：指出她说错了、记错了、做错了。
    Correction,
    /// 拒绝：不接受、不答应，或者要她停下。
    Refusal,
    /// 承诺：对方答应自己会做什么。它和"请求"的方向相反，所以不能合并——
    /// 请求要她记住，承诺要她**等**。
    Promise,
    /// 信息陈述：告诉/陈述一件事，不要求动作。
    Statement,
    /// 没识别出来（也包括宿主根本没给解释结果时按标记推导不出的情况）。
    #[default]
    Unknown,
}

impl SpeechAct {
    /// 稳定的字符串形式（日志、诊断面与宿主上报共用同一个词表）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Correction => "correction",
            Self::Refusal => "refusal",
            Self::Promise => "promise",
            Self::Statement => "statement",
            Self::Unknown => "unknown",
        }
    }

    /// 宽容解析：认不出的一律落到 [`SpeechAct::Unknown`]，不报错。
    ///
    /// 宽容是**有意的**：这一格来自宿主/模型的自由文本上报，让它有机会因为拼错一个
    /// 词就整条失败，等于把"分类不准"升级成"消息处理失败"。
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "request" => Self::Request,
            "correction" => Self::Correction,
            "refusal" => Self::Refusal,
            "promise" => Self::Promise,
            "statement" => Self::Statement,
            _ => Self::Unknown,
        }
    }

    /// 这一格有没有真的识别出什么。
    #[must_use]
    pub const fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown)
    }
}

/// 这条消息**对着谁**。
///
/// 它与"这条消息从哪个平台频道来"是两件事：前者是本模块要表达的对象，
/// 后者在 [`crate::ConversationKind`] 与平台适配器那一路。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InterpretationTarget {
    /// 冲她本人来的（点名、@、回复她、接她的话）。
    Agent,
    /// 冲着某个具体的人（第三方）。
    Person(PersonId),
    /// 冲着整个会话（群里的公共发言）。
    Conversation(ConversationId),
    /// 没有可指认的对象。
    #[default]
    Unspecified,
}

impl InterpretationTarget {
    /// 是不是冲她本人来的。
    #[must_use]
    pub const fn is_agent(self) -> bool {
        matches!(self, Self::Agent)
    }
}

/// 这份解释是**谁**判出来的。
///
/// 单列这一格，是为了让"Core 认出来的"与"宿主声明的"在日志与诊断面上分得开——
/// 与 [`crate::AttentionReason::HostDeclared`] 同一个理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InterpretationEvidence {
    /// 宿主用规则判的（点名、@ 段、正则、对话焦点、映射表）。
    HostRule,
    /// 宿主那次会话理解（模型）判的。它复用已经跑过的那一次，不是新的一次调用。
    HostModel,
    /// 宿主只把散装标记交了过来，Core 按标记退回推导出来的。
    #[default]
    HostDeclared,
}

impl InterpretationEvidence {
    /// 稳定的字符串形式。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostRule => "host_rule",
            Self::HostModel => "host_model",
            Self::HostDeclared => "host_declared",
        }
    }
}

/// 一条入站消息的**解释结果**：解释后事件的本体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterpretedMessage {
    /// 哪一类言语行为。
    pub speech_act: SpeechAct,
    /// 对着谁。
    pub target: InterpretationTarget,
    /// 这份解释是谁判的。
    pub evidence: InterpretationEvidence,
    /// `speech_act` 这一格的置信度，千分位（`0..=1000`）。
    pub confidence_millis: u16,
}

impl Default for InterpretedMessage {
    fn default() -> Self {
        Self {
            speech_act: SpeechAct::Unknown,
            target: InterpretationTarget::Unspecified,
            evidence: InterpretationEvidence::HostDeclared,
            confidence_millis: 0,
        }
    }
}

impl InterpretedMessage {
    /// 用归一化置信度（`0..=1`）构造一条解释结果。
    ///
    /// 越界值按边界收，不报错：调用方是宿主/模型边界，那一段的任务是**如实归一**，
    /// 不是让一个越界的浮点把整条消息打回去。线稿输入另有 [`Self::validate`]。
    #[must_use]
    pub fn new(
        speech_act: SpeechAct,
        target: InterpretationTarget,
        evidence: InterpretationEvidence,
        confidence: f32,
    ) -> Self {
        let confidence = if confidence.is_finite() {
            confidence
        } else {
            0.0
        };
        Self {
            speech_act,
            target,
            evidence,
            confidence_millis: (confidence.clamp(0.0, 1.0) * INTERPRETATION_CONFIDENCE_SCALE)
                .round() as u16,
        }
    }

    /// 归一化置信度（`0..=1`）。
    #[must_use]
    pub fn confidence(self) -> f32 {
        f32::from(self.confidence_millis.min(1_000)) / INTERPRETATION_CONFIDENCE_SCALE
    }

    /// 校验一份解释结果（线稿输入用）。
    pub fn validate(&self) -> Result<(), InterpretationValidationError> {
        if self.confidence_millis > 1_000 {
            return Err(InterpretationValidationError::ConfidenceOutOfRange {
                confidence_millis: self.confidence_millis,
            });
        }
        Ok(())
    }

    /// 一行可读读数：这句话**在做什么**。
    ///
    /// 给晚到的解释结果进会话历史用（见 `state::working` 的 `CompactEvent`）：
    /// 只留一个事件类型名的话，模型读到的是一行没有内容的历史——分类有了，
    /// 理解没带到。
    ///
    /// [`SpeechAct::Unknown`] 返回空串：它什么都没说，写进历史只是噪音。
    #[must_use]
    pub fn describe(self) -> String {
        if self.speech_act.is_unknown() {
            return String::new();
        }
        format!(
            "这句话在做什么：{}（把握 {:.2}，{}判定）",
            self.speech_act.as_str(),
            self.confidence(),
            self.evidence.as_str()
        )
    }

    /// 从散装标记**退回推导**一份解释结果。
    ///
    /// 什么时候走这里：宿主还没有跑（或这一轮不跑）会话理解，只交来了那几个布尔。
    /// 于是它只能认得出那几个布尔真的说了的两类：
    ///
    /// - `stop_requested` ⇒ [`SpeechAct::Refusal`]；
    /// - `explicit_request` ⇒ [`SpeechAct::Request`]；
    /// - 其余 ⇒ [`SpeechAct::Unknown`]，置信度 0。
    ///
    /// 最后那条是这一支的诚实之处：**"没有信号说它是别的"不等于"它是陈述"**。
    /// 退回 `Unknown` 而不是挑一个最像的，是为了让"没识别出来"与"识别成陈述"在
    /// 数据里分得开——[`SpeechAct::Statement`] 只由真的做出了这个判断的宿主给出。
    ///
    /// **它也认不出 [`SpeechAct::Correction`] 与 [`SpeechAct::Promise`]**：那两个只有
    /// 会话理解那条路认得出来。这一支宁可返回 `Unknown`，也不拿相近的标记去顶替——
    /// 标记与言语行为不是同一件事，"换了个话题"不是"纠正了她"。
    #[must_use]
    pub fn from_legacy_markers(message: &MessageReceivedEvent) -> Self {
        let (speech_act, confidence_millis) = if message.stop_requested {
            (SpeechAct::Refusal, 1_000)
        } else if message.explicit_request {
            (SpeechAct::Request, 1_000)
        } else {
            (SpeechAct::Unknown, 0)
        };
        let target = if message.replies_to_agent || message.addressed_to_agent {
            InterpretationTarget::Agent
        } else if message.continuation_to_agent {
            // 接续**不是**点名：她没有在那个群里被叫到，只是话头接在她后面。
            // 所以它落在会话上，而不是落在"冲她本人"那一格——把两者压成一格
            // 会让注意力把一条没点名的接续也当成点名，直接改变门控。
            InterpretationTarget::Conversation(message.conversation_id)
        } else {
            InterpretationTarget::Unspecified
        };
        Self {
            speech_act,
            target,
            evidence: InterpretationEvidence::HostDeclared,
            confidence_millis,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InterpretationValidationError {
    #[error("interpretation confidence {confidence_millis} exceeds the 0..=1000 fixed-point range")]
    ConfidenceOutOfRange { confidence_millis: u16 },
}

#[cfg(test)]
mod tests {
    use super::{
        InterpretationEvidence, InterpretationTarget, InterpretationValidationError,
        InterpretedMessage, SpeechAct,
    };
    use crate::identity::{ConversationId, ConversationKind, MessageId, PersonId};
    use crate::perception::event::{MessageContent, MessageReceivedEvent};
    use chrono::Utc;

    fn message(
        conversation_kind: ConversationKind,
        addressed_to_agent: bool,
        explicit_request: bool,
        stop_requested: bool,
    ) -> MessageReceivedEvent {
        MessageReceivedEvent {
            message_id: MessageId::new(),
            conversation_id: ConversationId::new(),
            sender: PersonId::new(),
            content: MessageContent::text("在吗"),
            reply_to: None,
            timestamp: Utc::now(),
            conversation_kind,
            addressed_to_agent,
            replies_to_agent: false,
            continuation_to_agent: false,
            stop_requested,
            explicit_request,
            visible_reply_allowed: true,
        }
    }

    /// 置信度走固定点：越界按边界收，非有限值当成 0——不能让它变成 `NaN` 那一类
    /// 会污染 `Eq` 与序列化的东西。
    #[test]
    fn confidence_is_normalized_and_clamped() {
        let high = InterpretedMessage::new(
            SpeechAct::Request,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            4.0,
        );
        assert_eq!(high.confidence_millis, 1_000);
        assert!((high.confidence() - 1.0).abs() < f32::EPSILON);

        let negative = InterpretedMessage::new(
            SpeechAct::Request,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            -3.0,
        );
        assert_eq!(negative.confidence_millis, 0);

        let not_a_number = InterpretedMessage::new(
            SpeechAct::Request,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            f32::NAN,
        );
        assert_eq!(not_a_number.confidence_millis, 0);
    }

    /// 只认得出两类：要她停、明确请求；其余一律 `Statement` 且置信度为 0。
    /// 并明确：`Correction` / `Promise` **不从这里产生**。
    #[test]
    fn legacy_markers_only_derive_the_two_acts_they_can_actually_see() {
        let refusal = InterpretedMessage::from_legacy_markers(&message(
            ConversationKind::Group,
            false,
            false,
            true,
        ));
        assert_eq!(refusal.speech_act, SpeechAct::Refusal);
        assert_eq!(refusal.confidence_millis, 1_000);
        assert_eq!(refusal.evidence, InterpretationEvidence::HostDeclared);

        let request = InterpretedMessage::from_legacy_markers(&message(
            ConversationKind::Group,
            false,
            true,
            false,
        ));
        assert_eq!(request.speech_act, SpeechAct::Request);
        assert_eq!(request.confidence_millis, 1_000);

        let plain = InterpretedMessage::from_legacy_markers(&message(
            ConversationKind::Group,
            false,
            false,
            false,
        ));
        assert_eq!(
            plain.speech_act,
            SpeechAct::Unknown,
            "「没有信号说它是别的」不是一次分类，不许顶替成 Statement"
        );
        assert_eq!(
            plain.confidence_millis, 0,
            "没有分类就没有置信度，必须如实记 0"
        );
        assert_eq!(plain.target, InterpretationTarget::Unspecified);

        let addressed = InterpretedMessage::from_legacy_markers(&message(
            ConversationKind::Group,
            true,
            false,
            false,
        ));
        assert_eq!(addressed.target, InterpretationTarget::Agent);
    }

    /// 词表解析宽容：认不出就是 `Unknown`，不报错、也不挑一个最像的。
    #[test]
    fn speech_act_parsing_is_tolerant_and_never_guesses() {
        assert_eq!(SpeechAct::parse("  CORRECTION "), SpeechAct::Correction);
        assert_eq!(SpeechAct::parse("promise"), SpeechAct::Promise);
        assert_eq!(SpeechAct::parse("refuse"), SpeechAct::Unknown);
        assert_eq!(SpeechAct::parse(""), SpeechAct::Unknown);
        assert!(SpeechAct::Unknown.is_unknown());
    }

    /// 线稿输入必须过校验：千分位刻度之外的值要被挡下，而不是悄悄截断。
    #[test]
    fn wire_input_above_the_fixed_point_scale_is_rejected() {
        let mut interpretation = InterpretedMessage::new(
            SpeechAct::Request,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            0.5,
        );
        assert!(interpretation.validate().is_ok());
        interpretation.confidence_millis = 1_001;
        assert_eq!(
            interpretation.validate(),
            Err(InterpretationValidationError::ConfidenceOutOfRange {
                confidence_millis: 1_001
            })
        );
    }

    /// 解释结果是主链上"解释结果"那一格的**唯一读法**：
    /// 宿主挂了就用挂的那份（连证据来源与对象一起），没挂就按标记退回推导。
    /// 两条路都不会掉出主链——这是"宿主没接解释契约也能跑"的保证。
    #[test]
    fn the_envelope_carries_the_interpretation_and_falls_back_when_absent() {
        let message = message(ConversationKind::Group, true, false, false);
        let event =
            crate::WorldEvent::message_received(crate::EventPriority::Normal, message.clone());
        let derived = event.interpreted().expect("入站消息总有解释结果");
        assert_eq!(derived.speech_act, SpeechAct::Unknown);
        assert_eq!(derived.target, InterpretationTarget::Agent);
        assert_eq!(derived.evidence, InterpretationEvidence::HostDeclared);

        let declared = InterpretedMessage::new(
            SpeechAct::Correction,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            0.8,
        );
        let event = crate::WorldEvent::message_received(crate::EventPriority::Normal, message)
            .with_interpretation(declared);
        assert_eq!(
            event.interpreted(),
            Some(declared),
            "挂了宿主那份就不许再退回推导"
        );

        // 非消息事件没有"消息在说什么"这回事。
        let tick = crate::WorldEvent::new(
            Utc::now(),
            crate::EventScope::Global,
            crate::EventPriority::Low,
            crate::WorldEventKind::IdleTick,
        );
        assert_eq!(tick.interpreted(), None);
    }

    /// 解释结果要能在线稿上往返：它是宿主交过来的数据，注入与导出一致才算
    /// 契约成立（`Eq` 与固定点置信度就是为这件事准备的）。
    #[test]
    fn the_interpretation_round_trips_through_the_wire_format() {
        let declared = InterpretedMessage::new(
            SpeechAct::Promise,
            InterpretationTarget::Conversation(ConversationId::new()),
            InterpretationEvidence::HostModel,
            0.42,
        );
        let event = crate::WorldEvent::new(
            Utc::now(),
            crate::EventScope::Global,
            crate::EventPriority::Low,
            crate::WorldEventKind::IdleTick,
        )
        .with_interpretation(declared);

        let encoded = serde_json::to_string(&event).expect("event serializes");
        let decoded: crate::WorldEvent =
            serde_json::from_str(&encoded).expect("event deserializes");
        assert_eq!(
            decoded.interpreted(),
            Some(declared),
            "置信度与对象必须在往返之后逐位相同"
        );
        assert_eq!(decoded, event);
    }

    /// 宿主不能用越界的置信度把判定顶成"满值"：门口就挡下。
    #[test]
    fn an_out_of_range_interpretation_is_rejected_at_the_event_boundary() {
        let mut interpretation = InterpretedMessage::new(
            SpeechAct::Correction,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            1.0,
        );
        interpretation.confidence_millis = 1_001;
        let event = crate::WorldEvent::new(
            Utc::now(),
            crate::EventScope::Global,
            crate::EventPriority::Low,
            crate::WorldEventKind::IdleTick,
        )
        .with_interpretation(interpretation);
        assert!(matches!(
            event.validate(4),
            Err(crate::EventValidationError::InvalidInterpretation(_))
        ));
    }

    /// 一行可读读数：认出来的要写清楚，没认出来的**一个字都不写**。
    ///
    /// 这一行会进会话历史（见 `state::working` 的 `CompactEvent`），所以"什么都没
    /// 认出来"写进去就是噪音；而认出来的那一档必须带上言语行为，否则模型读到的
    /// 只是一个事件类型名。
    #[test]
    fn describe_names_the_speech_act_and_stays_silent_for_unknown() {
        let unknown = InterpretedMessage::new(
            SpeechAct::Unknown,
            InterpretationTarget::Unspecified,
            InterpretationEvidence::HostDeclared,
            0.0,
        );
        assert_eq!(unknown.describe(), "");

        let correction = InterpretedMessage::new(
            SpeechAct::Correction,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            0.9,
        );
        let line = correction.describe();
        assert!(
            line.contains(SpeechAct::Correction.as_str()),
            "认出来的那一档要带上言语行为：{line:?}"
        );
        assert!(
            line.contains(InterpretationEvidence::HostModel.as_str()),
            "谁判的也要带上（宿主规则与模型判的要分得开）：{line:?}"
        );
    }
}
