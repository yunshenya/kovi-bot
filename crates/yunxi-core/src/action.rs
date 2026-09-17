//! Platform-neutral actions proposed by the cognitive core.
//!
//! Actions deliberately describe intent in terms of Core identifiers.  An
//! adapter is responsible for translating these values into a concrete
//! platform operation after the action arbiter has admitted the action.

use crate::goal::{GoalOwner, GoalValidationError};
use crate::identity::{ConversationId, MessageId, PersonId};
use crate::open_loop::{OpenLoopOwner, OpenLoopValidationError};
use crate::proactive::ProactiveMotive;
use crate::{EventId, MessageContent, MessageValidationError};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use thiserror::Error;
use uuid::Uuid;

pub const MAX_ACTION_IDEMPOTENCY_KEY_BYTES: usize = 256;
pub const MAX_ACTION_IDEMPOTENCY_KEY_CHARS: usize = 128;
/// 宿主声明的媒介名的长度上限（字符）。与宿主声明的事件种类同量级。
pub const MAX_MEDIUM_NAME_CHARS: usize = 64;
pub const MAX_TOOL_NAME_BYTES: usize = 256;
pub const MAX_TOOL_NAME_CHARS: usize = 128;
pub const MAX_TOOL_INPUT_BYTES: usize = 32 * 1_024;
pub const MAX_TOOL_INPUT_CHARS: usize = 16 * 1_024;

/// Stable, event-local idempotency key for one planned action.
///
/// Hosts that retain ingress capabilities can derive this before a
/// [`CognitiveIntent`] is materialized, while the runtime applies the same key
/// to the resulting action. `EventId` makes equal intents from different turns
/// unambiguously distinct.
#[must_use]
pub fn event_action_idempotency_key(event_id: EventId, intent_index: usize) -> String {
    format!("event:{event_id}:intent:{intent_index}")
}

/// The Core scope used for authorization and per-target cooldowns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum ActionScope {
    Conversation(ConversationId),
    Person(PersonId),
    Global,
}

impl ActionScope {
    #[must_use]
    pub const fn for_open_loop_owner(owner: OpenLoopOwner) -> Self {
        match owner {
            OpenLoopOwner::Conversation(id) => Self::Conversation(id),
            OpenLoopOwner::Person(id) => Self::Person(id),
            OpenLoopOwner::Global => Self::Global,
        }
    }

    #[must_use]
    pub const fn for_goal_owner(owner: GoalOwner) -> Self {
        match owner {
            GoalOwner::Conversation(id) => Self::Conversation(id),
            GoalOwner::Person(id) => Self::Person(id),
            GoalOwner::Global => Self::Global,
        }
    }
}

/// Opaque identity for one proposed side effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActionId(Uuid);

impl ActionId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    #[must_use]
    pub const fn from_uuid(value: Uuid) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for ActionId {
    fn default() -> Self {
        Self::new()
    }
}

impl From<Uuid> for ActionId {
    fn from(value: Uuid) -> Self {
        Self::from_uuid(value)
    }
}

impl From<ActionId> for Uuid {
    fn from(value: ActionId) -> Self {
        value.0
    }
}

impl fmt::Display for ActionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Metadata used by the arbiter to reject stale or replayed decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActionMetadata {
    pub action_id: ActionId,
    pub idempotency_key: String,
    pub issued_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub generation: u64,
    pub actor: Option<PersonId>,
}

impl<'de> Deserialize<'de> for ActionMetadata {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            action_id: ActionId,
            idempotency_key: String,
            issued_at: DateTime<Utc>,
            expires_at: Option<DateTime<Utc>>,
            generation: u64,
            actor: Option<PersonId>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let metadata = Self {
            action_id: wire.action_id,
            idempotency_key: wire.idempotency_key,
            issued_at: wire.issued_at,
            expires_at: wire.expires_at,
            generation: wire.generation,
            actor: wire.actor,
        };
        metadata
            .validate()
            .map(|()| metadata)
            .map_err(serde::de::Error::custom)
    }
}

impl ActionMetadata {
    pub fn new() -> Result<Self, ActionValidationError> {
        Self::with_idempotency_key(format!("action:{}", ActionId::new()), Utc::now())
    }

    pub fn with_idempotency_key(
        idempotency_key: impl Into<String>,
        issued_at: DateTime<Utc>,
    ) -> Result<Self, ActionValidationError> {
        let metadata = Self {
            action_id: ActionId::new(),
            idempotency_key: idempotency_key.into(),
            issued_at,
            expires_at: None,
            generation: 0,
            actor: None,
        };
        metadata.validate()?;
        Ok(metadata)
    }

    #[must_use]
    pub fn with_action_id(mut self, action_id: ActionId) -> Self {
        self.action_id = action_id;
        self
    }

    #[must_use]
    pub fn with_expiry(mut self, expires_at: Option<DateTime<Utc>>) -> Self {
        self.expires_at = expires_at;
        self
    }

    #[must_use]
    pub fn expires_at(self, expires_at: DateTime<Utc>) -> Self {
        self.with_expiry(Some(expires_at))
    }

    #[must_use]
    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    #[must_use]
    pub fn with_actor(mut self, actor: PersonId) -> Self {
        self.actor = Some(actor);
        self
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        validate_idempotency_key(&self.idempotency_key)?;
        if self
            .expires_at
            .is_some_and(|expires_at| expires_at <= self.issued_at)
        {
            return Err(ActionValidationError::ExpiryNotAfterIssue);
        }
        Ok(())
    }
}

/// Who she is speaking to.
///
/// The target set is deliberately limited to what Core really reasons about —
/// the conversation this turn belongs to, and a person (台账 §6.3). Everything
/// else a host might want to put words into (a desktop notification, TTS, a
/// screen) has neither a `ConversationId` nor a `PersonId`, and belongs to
/// `Act`: a host that wants a new channel declares a **tool** for it, which
/// costs Core zero changes. Growing this enum instead would be the `StartCall`
/// mistake moved from the action axis to the target axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum SpeakTarget {
    Conversation(ConversationId),
    Person(PersonId),
}

impl SpeakTarget {
    #[must_use]
    pub const fn scope(self) -> ActionScope {
        match self {
            Self::Conversation(conversation_id) => ActionScope::Conversation(conversation_id),
            Self::Person(person_id) => ActionScope::Person(person_id),
        }
    }
}

/// How she speaks to that target.
///
/// A voice message, a sticker or a song are not different *media* at this layer:
/// they ride inside [`MessageContent`] as the marker protocol the host already
/// parses (`[[VOICE]]` / `[[SING]]` / `[[STICKER]]`, 台账 §6.6), and re-encoding
/// them here would duplicate that protocol in a second place and give the two
/// copies a chance to disagree.
///
/// **Everything else is a host-declared medium** — a name plus the properties
/// Core needs. Core owns the *properties* and what follows from them (a medium
/// that rings needs a person to ring; a medium that only carries speech cannot
/// carry a picture); the host owns *which* mediums exist. That is the same
/// division as the other two axes: hosts declare tool effects, hosts declare
/// which attention tier an event kind takes.
///
/// Why this is not a closed Core enum (台账 §1.2 rule A): Core has **no typed
/// knowledge** of a phone call — no content model, no delivery semantics, and it
/// never constructs one. `Message` is different: no longer a flag on a shared
/// enum; it is the one medium whose payload Core fully understands.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakMedium {
    /// A message. The default, and the meaning every existing call site had.
    #[default]
    Message,
    /// A medium the host declares (电话 / 视频通话 / 弹窗 / 屏幕显示 …).
    HostDeclared(HostMedium),
}

impl SpeakMedium {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Message => "message",
            Self::HostDeclared(medium) => medium.name(),
        }
    }

    /// 这种媒介会不会让对方的设备**响起来**。
    ///
    /// 宿主声明、Core 用：会响的媒介必须有**人**作为目标（会话不是可拨号对象）。
    #[must_use]
    pub fn rings_peer(&self) -> bool {
        match self {
            Self::Message => false,
            Self::HostDeclared(medium) => medium.rings_peer(),
        }
    }

    /// 这种媒介是不是只能承载"说得出来"的内容。
    #[must_use]
    pub fn is_speech_only(&self) -> bool {
        match self {
            Self::Message => false,
            Self::HostDeclared(medium) => medium.speech_only(),
        }
    }

    /// 宿主声明的媒介，`Message` 时为 `None`。
    #[must_use]
    pub const fn declared(&self) -> Option<&HostMedium> {
        match self {
            Self::Message => None,
            Self::HostDeclared(medium) => Some(medium),
        }
    }
}

/// 一个宿主声明的媒介：名字 + Core 判这条动作需要的那两个属性。
///
/// 名字与 [`crate::HostDeclaredEvent`] 的 `kind` 同规矩：稳定、小写、点分，进日志与
/// 工作状态，所以有界、非空、不含 NUL。Core **不解析它**，只用它做标识与展示。
///
/// **属性放动作上而不是能力快照里**，这是有意的：`SpeakAction::validate()`
/// 目前与上下文无关，反序列化也会走到它（本仓的规矩是"反序列化不能比意图路径宽松"）。
/// 若属性要查快照，校验就得拆成两层，而反序列化那条路会漏掉介质与内容的配合规则。
/// 宿主声明自己的媒介属性，与它声明工具 `effect` 是同一套信任模型（台账 §1.2 规则 B）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostMedium {
    name: String,
    rings_peer: bool,
    speech_only: bool,
}

impl HostMedium {
    /// 声明一个媒介。名字的规矩与宿主声明的事件种类一致。
    pub fn new(
        name: impl Into<String>,
        rings_peer: bool,
        speech_only: bool,
    ) -> Result<Self, ActionValidationError> {
        let name = name.into();
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(ActionValidationError::EmptyMediumName);
        }
        if trimmed.len() > MAX_MEDIUM_NAME_CHARS {
            return Err(ActionValidationError::MediumNameTooLong {
                length: trimmed.len(),
                maximum: MAX_MEDIUM_NAME_CHARS,
            });
        }
        if trimmed.contains('\0') {
            return Err(ActionValidationError::MediumNameContainsNul);
        }
        if !trimmed
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        {
            return Err(ActionValidationError::InvalidMediumName {
                value: trimmed.to_owned(),
            });
        }
        Ok(Self {
            name: trimmed.to_owned(),
            rings_peer,
            speech_only,
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn rings_peer(&self) -> bool {
        self.rings_peer
    }

    #[must_use]
    pub const fn speech_only(&self) -> bool {
        self.speech_only
    }
}

impl fmt::Display for SpeakMedium {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Expression: put something into words, to a target, over a medium.
///
/// This is the one expression action Core has. `SendMessage` and `ReachOut` used
/// to be two variants for the same act, which is why the *same* phone call had
/// different ceiling treatment depending on which road it took (台账 §2.2). The
/// target and the medium are now **data**, so a new landing place or a new
/// medium is a declaration plus data rather than a new Core variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpeakAction {
    pub target: SpeakTarget,
    pub medium: SpeakMedium,
    pub content: MessageContent,
    /// Whether this is *this* turn's own visible output.
    ///
    /// 台账 §6.1 / §6.2, two facts that used to be told apart only by the
    /// variant: a turn that has read a stranger's text must still be able to
    /// answer the person talking to her, and Core must know what this turn
    /// actually said. `ProposedAction::classify` carries it into
    /// `ActionClass::Expression { is_turn_output }`.
    pub is_turn_output: bool,
    /// Which message this replies to. Only the turn's own output may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<MessageId>,
    /// Why she is reaching out. Only a proactive contact has one, and it must:
    /// it is what the host logs and what the "should this be a call" judgement
    /// reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motive: Option<ProactiveMotive>,
    pub metadata: ActionMetadata,
}

impl<'de> Deserialize<'de> for SpeakAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            target: SpeakTarget,
            medium: SpeakMedium,
            content: MessageContent,
            is_turn_output: bool,
            #[serde(default)]
            reply_to: Option<MessageId>,
            #[serde(default)]
            motive: Option<ProactiveMotive>,
            metadata: ActionMetadata,
        }

        let wire = Wire::deserialize(deserializer)?;
        Self::with_metadata(
            wire.target,
            wire.medium,
            wire.content,
            wire.is_turn_output,
            wire.reply_to,
            wire.motive,
            wire.metadata,
        )
        .map_err(serde::de::Error::custom)
    }
}

impl SpeakAction {
    /// The turn's own reply, to the conversation it belongs to.
    pub fn reply(
        conversation_id: ConversationId,
        content: MessageContent,
    ) -> Result<Self, ActionValidationError> {
        Self::reply_with_metadata(conversation_id, content, None, ActionMetadata::new()?)
    }

    pub fn reply_with_metadata(
        conversation_id: ConversationId,
        content: MessageContent,
        reply_to: Option<MessageId>,
        metadata: ActionMetadata,
    ) -> Result<Self, ActionValidationError> {
        Self::with_metadata(
            SpeakTarget::Conversation(conversation_id),
            SpeakMedium::Message,
            content,
            true,
            reply_to,
            None,
            metadata,
        )
    }

    /// A proactive contact: not this turn's output, so it states a motive.
    pub fn proactive(
        person_id: PersonId,
        content: MessageContent,
        motive: ProactiveMotive,
        medium: SpeakMedium,
    ) -> Result<Self, ActionValidationError> {
        Self::proactive_with_metadata(person_id, content, motive, medium, ActionMetadata::new()?)
    }

    pub fn proactive_with_metadata(
        person_id: PersonId,
        content: MessageContent,
        motive: ProactiveMotive,
        medium: SpeakMedium,
        metadata: ActionMetadata,
    ) -> Result<Self, ActionValidationError> {
        Self::with_metadata(
            SpeakTarget::Person(person_id),
            medium,
            content,
            false,
            None,
            Some(motive),
            metadata,
        )
    }

    /// 从一个主动接触的机会构造。机会携带的是"对谁、为什么"，说什么由调用方给。
    pub fn from_opportunity(
        opportunity: crate::ProactiveOpportunity,
        content: MessageContent,
        medium: SpeakMedium,
    ) -> Result<Self, ActionValidationError> {
        Self::proactive(
            opportunity.person_id(),
            content,
            opportunity.motive(),
            medium,
        )
    }

    pub fn with_metadata(
        target: SpeakTarget,
        medium: SpeakMedium,
        content: MessageContent,
        is_turn_output: bool,
        reply_to: Option<MessageId>,
        motive: Option<ProactiveMotive>,
        metadata: ActionMetadata,
    ) -> Result<Self, ActionValidationError> {
        let action = Self {
            target,
            medium,
            content,
            is_turn_output,
            reply_to,
            motive,
            metadata,
        };
        action.validate()?;
        Ok(action)
    }

    #[must_use]
    pub fn with_action_metadata(mut self, metadata: ActionMetadata) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        self.metadata.validate()?;
        validate_message(&self.content)?;
        // 从动作这头进来的内容也要过同一道判据：宿主收到的是动作，
        // 反序列化路径不能比意图路径宽松。
        crate::proactive::validate_speak_medium(&self.medium, &self.content)
            .map_err(ActionValidationError::Proactive)?;
        if self.is_turn_output {
            // "回复"这个词的含义就是"本会话的一条消息"。构造出一个不是的，
            // 宿主就会照字面意思把它当成这一轮的产出送出去。
            if !matches!(self.target, SpeakTarget::Conversation(_))
                || self.medium != SpeakMedium::Message
            {
                return Err(ActionValidationError::TurnOutputMustBeAMessageToAConversation);
            }
        } else if self.motive.is_none() {
            // 主动接触必须说明动机：宿主拿它记日志，也拿它判"该不该打电话"。
            return Err(ActionValidationError::ProactiveContactNeedsAMotive);
        }
        // 打电话必须有**被叫**。会话不是可拨号对象：群里"给这个群打电话"没有意义，
        // 而宿主拿到 `Conversation` 也无从得出被叫号——它只能去猜（比如私下解析出
        // 私聊对端），那就把"打给谁"变成了宿主的猜测。宁可在这里挡住。
        // 会响的媒介必须有被叫：会话不是可拨号对象（群里"给这个群打电话"没有意义，
        // 宿主也拿不到被叫号）。属性由宿主声明，判据由 Core 拥有——见 `HostMedium`。
        if self.medium.rings_peer() && !matches!(self.target, SpeakTarget::Person(_)) {
            return Err(ActionValidationError::RingingMediumRequiresAPersonTarget);
        }
        if self.reply_to.is_some() && !self.is_turn_output {
            return Err(ActionValidationError::ReplyRequiresTurnOutput);
        }
        Ok(())
    }

    /// 目标是本会话时的会话 id（回复）。
    #[must_use]
    pub const fn conversation_id(&self) -> Option<ConversationId> {
        match self.target {
            SpeakTarget::Conversation(conversation_id) => Some(conversation_id),
            SpeakTarget::Person(_) => None,
        }
    }

    /// 目标是人时的那个人（主动接触）。
    #[must_use]
    pub const fn person_id(&self) -> Option<PersonId> {
        match self.target {
            SpeakTarget::Conversation(_) => None,
            SpeakTarget::Person(person_id) => Some(person_id),
        }
    }

    // 这一份是手写的，不是 `metadata_accessors!()`：宏在下面才定义，而
    // `macro_rules!` 在同一模块里按文本顺序生效。
    #[must_use]
    pub const fn action_id(&self) -> ActionId {
        self.metadata.action_id
    }

    #[must_use]
    pub fn idempotency_key(&self) -> &str {
        &self.metadata.idempotency_key
    }

    #[must_use]
    pub const fn issued_at(&self) -> DateTime<Utc> {
        self.metadata.issued_at
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.metadata.expires_at
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.metadata.generation
    }

    #[must_use]
    pub const fn actor(&self) -> Option<PersonId> {
        self.metadata.actor
    }
}

macro_rules! metadata_accessors {
    () => {
        #[must_use]
        pub const fn action_id(&self) -> ActionId {
            self.metadata.action_id
        }

        #[must_use]
        pub fn idempotency_key(&self) -> &str {
            &self.metadata.idempotency_key
        }

        #[must_use]
        pub const fn issued_at(&self) -> DateTime<Utc> {
            self.metadata.issued_at
        }

        #[must_use]
        pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
            self.metadata.expires_at
        }

        #[must_use]
        pub const fn generation(&self) -> u64 {
            self.metadata.generation
        }

        #[must_use]
        pub const fn actor(&self) -> Option<PersonId> {
            self.metadata.actor
        }
    };
}

/// A request to invoke a host-exposed tool with an opaque bounded input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActAction {
    pub tool_name: String,
    pub input: String,
    pub scope: ActionScope,
    pub metadata: ActionMetadata,
}

impl ActAction {
    pub fn new(
        tool_name: impl Into<String>,
        input: impl Into<String>,
        scope: ActionScope,
    ) -> Result<Self, ActionValidationError> {
        Self::with_metadata(tool_name, input, scope, ActionMetadata::new()?)
    }

    pub fn with_metadata(
        tool_name: impl Into<String>,
        input: impl Into<String>,
        scope: ActionScope,
        metadata: ActionMetadata,
    ) -> Result<Self, ActionValidationError> {
        let action = Self {
            tool_name: tool_name.into(),
            input: input.into(),
            scope,
            metadata,
        };
        action.validate()?;
        Ok(action)
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        self.metadata.validate()?;
        validate_tool_name(&self.tool_name)?;
        validate_tool_input(&self.input)
    }

    metadata_accessors!();
}

impl<'de> Deserialize<'de> for ActAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            tool_name: String,
            input: String,
            scope: ActionScope,
            metadata: ActionMetadata,
        }

        let wire = Wire::deserialize(deserializer)?;
        Self::with_metadata(wire.tool_name, wire.input, wire.scope, wire.metadata)
            .map_err(serde::de::Error::custom)
    }
}

/// A platform-neutral side effect proposed by Core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ProposedAction {
    /// 表达（台账 §1）。
    Speak(SpeakAction),
    /// 作为（台账 §1）：宿主声明的能力。
    ///
    /// 线上取值是收口后的 `act`。**没有别名**：动作不落盘，序列化它的两端
    /// （模型输出与端口调用）都在本仓、一起发布，留旧拼写只会多出第二个名字。
    #[serde(rename = "act")]
    Act(ActAction),
    Noop,
}

impl ProposedAction {
    /// 表达：给某个目标，用某种媒介，说出某个内容（台账 §1 / §1.2）。
    pub fn speak(
        target: SpeakTarget,
        medium: SpeakMedium,
        content: MessageContent,
        is_turn_output: bool,
        motive: Option<ProactiveMotive>,
    ) -> Result<Self, ActionValidationError> {
        SpeakAction::with_metadata(
            target,
            medium,
            content,
            is_turn_output,
            None,
            motive,
            ActionMetadata::new()?,
        )
        .map(Self::Speak)
    }

    /// 回复：这一轮的可见产出。
    pub fn send_message(
        conversation_id: ConversationId,
        content: MessageContent,
    ) -> Result<Self, ActionValidationError> {
        SpeakAction::reply(conversation_id, content).map(Self::Speak)
    }

    /// 主动接触一个人。
    pub fn reach_out(
        person_id: PersonId,
        message: MessageContent,
        motive: ProactiveMotive,
    ) -> Result<Self, ActionValidationError> {
        SpeakAction::proactive(person_id, message, motive, SpeakMedium::Message).map(Self::Speak)
    }

    pub fn use_tool(
        tool_name: impl Into<String>,
        input: impl Into<String>,
        scope: ActionScope,
    ) -> Result<Self, ActionValidationError> {
        ActAction::new(tool_name, input, scope).map(Self::Act)
    }

    /// Stamp the trusted actor supplied by the host event onto an action.
    /// Model intents intentionally do not get to choose this value.
    #[must_use]
    pub fn with_actor(mut self, actor: PersonId) -> Self {
        match &mut self {
            Self::Speak(action) => action.metadata.actor = Some(actor),
            Self::Act(action) => action.metadata.actor = Some(actor),
            Self::Noop => {}
        }
        self
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        match self {
            Self::Speak(action) => action.validate(),
            Self::Act(action) => action.validate(),
            Self::Noop => Ok(()),
        }
    }

    #[must_use]
    pub const fn action_id(&self) -> Option<ActionId> {
        match self {
            Self::Speak(action) => Some(action.action_id()),
            Self::Act(action) => Some(action.action_id()),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub fn idempotency_key(&self) -> Option<&str> {
        match self {
            Self::Speak(action) => Some(action.idempotency_key()),
            Self::Act(action) => Some(action.idempotency_key()),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn issued_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Speak(action) => Some(action.issued_at()),
            Self::Act(action) => Some(action.issued_at()),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Speak(action) => action.expires_at(),
            Self::Act(action) => action.expires_at(),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn generation(&self) -> Option<u64> {
        match self {
            Self::Speak(action) => Some(action.generation()),
            Self::Act(action) => Some(action.generation()),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn actor(&self) -> Option<PersonId> {
        match self {
            Self::Speak(action) => action.actor(),
            Self::Act(action) => action.actor(),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn scope(&self) -> ActionScope {
        match self {
            Self::Speak(action) => action.target.scope(),
            Self::Act(action) => action.scope,
            Self::Noop => ActionScope::Global,
        }
    }

    /// Which port method this action goes to, with the payload that method takes.
    ///
    /// **This is the §1.2 classification point, and it is also the dispatch point.**
    /// One `match` answers both questions on purpose: splitting them into two
    /// matches would give them two chances to drift, and the cost of drift is an
    /// action handed to the wrong contract.
    ///
    /// **It deliberately has no `_` arm** (see [`Self::classify`], which is a
    /// projection of this one). Adding an action variant is a compile error here
    /// until somebody decides, on the spot, whether it is an expression or an act
    /// — and the two are not interchangeable: they have different port methods,
    /// different outcome types and different failure semantics (台账 §6.4).
    #[must_use]
    pub const fn port_call(&self) -> PortCall<'_> {
        match self {
            Self::Speak(action) => PortCall::Speak(action),
            Self::Act(action) => PortCall::Act(action),
            Self::Noop => PortCall::Silence,
        }
    }

    /// The §1.2 classification point: what this action *is*, and which of its
    /// properties Core owns.
    ///
    /// This is a **total projection** of [`Self::port_call`], which is where a
    /// new action variant actually fails to compile — both matches list every
    /// variant and neither has a `_` arm, so adding one forces the decision
    /// "is this expression or an act? is it this turn's own output?" before the
    /// crate builds. A catch-all looks cheaper, but there is no safe place for
    /// it to land:
    ///
    /// - falling through to *expression* hands an unreviewed action the
    ///   ceiling exemption of §6.1;
    /// - falling through to *act* makes an action whose host never declared it
    ///   fail closed — and can quietly kill the invariant that a reply always
    ///   leaves;
    /// - falling through to *silence* drops it out of the accounting
    ///   altogether.
    ///
    /// A no-`_` match only guarantees somebody **made** a decision, not that the
    /// decision is **right** — the criterion is the ledger §1.2. The half that
    /// catches a wrong decision is
    /// `arbiter::tests::action_classes_and_authorization_slots_are_decided_per_variant`,
    /// which pins one line per variant.
    #[must_use]
    pub fn classify(&self) -> ActionClass<'_> {
        match self.port_call() {
            PortCall::Speak(action) => ActionClass::Expression {
                is_turn_output: action.is_turn_output,
            },
            PortCall::Act(action) => ActionClass::Act {
                tool_name: &action.tool_name,
            },
            PortCall::Silence => ActionClass::Silence,
        }
    }
}

/// 这个动作走端口的哪一个方法，以及那个方法要的载荷。
///
/// 端口的两个方法各有自己的返回值类型，所以"该调哪个"必须由带类型的载荷决定，
/// 而不是调用之后再检查结果的形状——那样错配就是**可表达**的，只能靠运行时拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortCall<'a> {
    /// [`ActionPort::execute_expression`](crate::ActionPort::execute_expression)
    Speak(&'a SpeakAction),
    /// [`ActionPort::execute_act`](crate::ActionPort::execute_act)
    Act(&'a ActAction),
    /// 沉默：不调用端口。
    Silence,
}

/// The §1.2 verdict for one proposed action.
///
/// The ledger's five Core abstractions are perception / expression / act /
/// commitment / silence; this is the output side of that table, and each
/// category names who owns the payload's semantics — which is what decides how
/// much Core can do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionClass<'a> {
    /// **Expression** (台账 §1). Core owns the payload — target, content,
    /// whether it is this turn's output — so the effect ceiling does not apply
    /// to it (§6.1).
    Expression {
        /// Whether this is *this* turn's own visible output.
        ///
        /// A reply is (`SpeakAction::reply`); a proactive reach-out is not
        /// (`SpeakAction::proactive`). Both are expression, and both are exempt
        /// from the ceiling — the flag is what lets the two be told apart
        /// without re-deriving it from the variant.
        is_turn_output: bool,
    },
    /// **Act** (台账 §1). Core knows only a name plus one host declaration, so
    /// the effect ceiling is judged from that declaration and an undeclared
    /// name fails closed.
    Act { tool_name: &'a str },
    /// **Silence** (台账 §1). No expression and no act.
    ///
    /// 台账 §1 的第四个抽象"承诺"**不在这里**：未结之事、目标、提醒是 Core
    /// 自己的状态，走 `StateUpdateProposal` 通道，从来就不是动作。它以前在这里
    /// 只是因为同一批语义在 `ProposedAction` 上又抄了一遍（§2.3）。
    Silence,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ActionValidationError {
    #[error("action message must not be empty")]
    EmptyMessage,
    #[error("action message must not contain NUL")]
    MessageContainsNul,
    #[error("action message is {length} bytes, above maximum {maximum}")]
    MessageTooLong { length: usize, maximum: usize },
    #[error("action message is {length} characters, above maximum {maximum}")]
    MessageTooManyCharacters { length: usize, maximum: usize },
    #[error("action message has {length} attachments, above maximum {maximum}")]
    TooManyAttachments { length: usize, maximum: usize },
    #[error("action message content is invalid: {0}")]
    InvalidMessageContent(MessageValidationError),
    #[error("action is not valid for proactive reach-out: {0}")]
    Proactive(crate::ProactiveValidationError),
    /// "回复"的含义就是本会话的一条消息；构造出别的形状，宿主会照字面意思相信它。
    #[error("the turn's own output must be a message to a conversation")]
    TurnOutputMustBeAMessageToAConversation,
    /// 主动接触必须说明动机：宿主拿它记日志，也拿它判"该不该打电话"。
    #[error("a proactive contact must state a motive")]
    ProactiveContactNeedsAMotive,
    #[error("a medium that rings its peer needs a person to ring, not a conversation")]
    RingingMediumRequiresAPersonTarget,
    #[error("a speech-only medium cannot carry this content")]
    SpeechOnlyMediumRequiresSpeech,
    #[error("declared medium name must not be empty")]
    EmptyMediumName,
    #[error("declared medium name is {length} characters, above maximum {maximum}")]
    MediumNameTooLong { length: usize, maximum: usize },
    #[error("declared medium name contains NUL")]
    MediumNameContainsNul,
    #[error("declared medium name `{value}` must be lowercase, dot-separated")]
    InvalidMediumName { value: String },
    #[error("only the turn's own output may reply to a message")]
    ReplyRequiresTurnOutput,
    #[error("action idempotency key must not be empty")]
    EmptyIdempotencyKey,
    #[error("action idempotency key is {length} bytes, above maximum {maximum}")]
    IdempotencyKeyTooLong { length: usize, maximum: usize },
    #[error("action idempotency key is {length} characters, above maximum {maximum}")]
    IdempotencyKeyTooManyCharacters { length: usize, maximum: usize },
    #[error("action expiry must be after its issue time")]
    ExpiryNotAfterIssue,
    #[error("tool name must not be empty")]
    EmptyToolName,
    #[error("tool name contains NUL")]
    ToolNameContainsNul,
    #[error("tool name is {length} bytes, above maximum {maximum}")]
    ToolNameTooLong { length: usize, maximum: usize },
    #[error("tool name is {length} characters, above maximum {maximum}")]
    ToolNameTooManyCharacters { length: usize, maximum: usize },
    #[error("tool input contains NUL")]
    ToolInputContainsNul,
    #[error("tool input is {length} bytes, above maximum {maximum}")]
    ToolInputTooLong { length: usize, maximum: usize },
    #[error("tool input is {length} characters, above maximum {maximum}")]
    ToolInputTooManyCharacters { length: usize, maximum: usize },
    #[error(transparent)]
    OpenLoop(#[from] OpenLoopValidationError),
    #[error(transparent)]
    Goal(#[from] GoalValidationError),
}

fn validate_message(message: &MessageContent) -> Result<(), ActionValidationError> {
    message.validate().map_err(|error| match error {
        MessageValidationError::TextContainsNul => ActionValidationError::MessageContainsNul,
        MessageValidationError::TextTooLong { length, maximum } => {
            ActionValidationError::MessageTooLong { length, maximum }
        }
        MessageValidationError::TextTooManyCharacters { length, maximum } => {
            ActionValidationError::MessageTooManyCharacters { length, maximum }
        }
        MessageValidationError::TooManyAttachments { length, maximum } => {
            ActionValidationError::TooManyAttachments { length, maximum }
        }
        error => ActionValidationError::InvalidMessageContent(error),
    })?;
    if message.is_empty() {
        return Err(ActionValidationError::EmptyMessage);
    }
    Ok(())
}

fn validate_tool_name(value: &str) -> Result<(), ActionValidationError> {
    if value.trim().is_empty() {
        return Err(ActionValidationError::EmptyToolName);
    }
    if value.contains('\0') {
        return Err(ActionValidationError::ToolNameContainsNul);
    }
    if value.len() > MAX_TOOL_NAME_BYTES {
        return Err(ActionValidationError::ToolNameTooLong {
            length: value.len(),
            maximum: MAX_TOOL_NAME_BYTES,
        });
    }
    let chars = value.chars().count();
    if chars > MAX_TOOL_NAME_CHARS {
        return Err(ActionValidationError::ToolNameTooManyCharacters {
            length: chars,
            maximum: MAX_TOOL_NAME_CHARS,
        });
    }
    Ok(())
}

fn validate_tool_input(value: &str) -> Result<(), ActionValidationError> {
    if value.contains('\0') {
        return Err(ActionValidationError::ToolInputContainsNul);
    }
    if value.len() > MAX_TOOL_INPUT_BYTES {
        return Err(ActionValidationError::ToolInputTooLong {
            length: value.len(),
            maximum: MAX_TOOL_INPUT_BYTES,
        });
    }
    let chars = value.chars().count();
    if chars > MAX_TOOL_INPUT_CHARS {
        return Err(ActionValidationError::ToolInputTooManyCharacters {
            length: chars,
            maximum: MAX_TOOL_INPUT_CHARS,
        });
    }
    Ok(())
}

fn validate_idempotency_key(value: &str) -> Result<(), ActionValidationError> {
    if value.trim().is_empty() {
        return Err(ActionValidationError::EmptyIdempotencyKey);
    }
    if value.len() > MAX_ACTION_IDEMPOTENCY_KEY_BYTES {
        return Err(ActionValidationError::IdempotencyKeyTooLong {
            length: value.len(),
            maximum: MAX_ACTION_IDEMPOTENCY_KEY_BYTES,
        });
    }
    let chars = value.chars().count();
    if chars > MAX_ACTION_IDEMPOTENCY_KEY_CHARS {
        return Err(ActionValidationError::IdempotencyKeyTooManyCharacters {
            length: chars,
            maximum: MAX_ACTION_IDEMPOTENCY_KEY_CHARS,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::ConversationId;
    use chrono::Duration;

    /// 一个"宿主声明了它说不出来"的内容形态，用来测只能出声的媒介。
    /// Core 不认识任何具体形态，这条判据只来自宿主声明。
    fn unspeakable_form_content() -> MessageContent {
        MessageContent::text("cat")
            .with_form(
                crate::HostForm::new("test.sticker")
                    .with_detail("猫猫歪头")
                    .with_history_label("表情包"),
            )
            .expect("form")
    }

    #[test]
    fn actions_reject_invalid_content_and_metadata() {
        let conversation = ConversationId::new();
        assert_eq!(
            SpeakAction::reply(conversation, MessageContent::text("  "))
                .expect_err("blank action should fail"),
            ActionValidationError::EmptyMessage
        );
        assert_eq!(
            SpeakAction::proactive(
                PersonId::new(),
                MessageContent::text("bad\0message"),
                ProactiveMotive::CheckIn,
                SpeakMedium::Message,
            )
            .expect_err("NUL action should fail"),
            ActionValidationError::MessageContainsNul
        );

        // 电话只承载说话：非语音内容当电话发要在这里被拦下，当消息发则可以。
        assert_eq!(
            SpeakAction::proactive_with_metadata(
                PersonId::new(),
                unspeakable_form_content(),
                ProactiveMotive::Share,
                call_medium(),
                ActionMetadata::new().expect("metadata"),
            )
            .expect_err("电话承载不了表情"),
            ActionValidationError::Proactive(
                crate::ProactiveValidationError::SpeechOnlyMediumRequiresSpeech
            )
        );
        assert!(
            SpeakAction::proactive(
                PersonId::new(),
                unspeakable_form_content(),
                ProactiveMotive::Share,
                SpeakMedium::Message,
            )
            .is_ok(),
            "同样的内容当消息发是允许的——限制只针对电话"
        );

        let now = Utc::now();
        let metadata = ActionMetadata::with_idempotency_key("same", now)
            .expect("valid metadata")
            .with_expiry(Some(now - Duration::seconds(1)));
        assert_eq!(
            SpeakAction::reply_with_metadata(
                conversation,
                MessageContent::text("hello"),
                None,
                metadata,
            )
            .expect_err("backwards expiry should fail"),
            ActionValidationError::ExpiryNotAfterIssue
        );
    }

    /// 形状上的自相矛盾必须**构造不出来**，而不是等宿主去猜。
    ///
    /// 收口之后 `is_turn_output` 是一个字段：它和"目标是人"、"媒介是电话"、
    /// "没有动机"这几种组合放在一起就是自相矛盾的。以前变体本身就排除了这些
    /// 组合，所以这些判据必须补回来——否则宿主会照字面意思相信那个字段。
    #[test]
    fn a_speak_action_cannot_be_both_output_and_proactive() {
        let person = PersonId::new();
        let conversation = ConversationId::new();
        assert!(matches!(
            SpeakAction::proactive(
                person,
                MessageContent::text("hi"),
                ProactiveMotive::CheckIn,
                call_medium(),
            )
            .map(|action| action.is_turn_output),
            Ok(false)
        ));
        // 主动接触没有动机 → 拒绝。
        assert_eq!(
            SpeakAction::with_metadata(
                SpeakTarget::Person(person),
                SpeakMedium::Message,
                MessageContent::text("hi"),
                false,
                None,
                None,
                ActionMetadata::new().expect("metadata"),
            )
            .expect_err("proactive contact must state a motive"),
            ActionValidationError::ProactiveContactNeedsAMotive
        );
        // "回复"必须是本会话的一条消息。
        assert_eq!(
            SpeakAction::with_metadata(
                SpeakTarget::Person(person),
                SpeakMedium::Message,
                MessageContent::text("hi"),
                true,
                None,
                None,
                ActionMetadata::new().expect("metadata"),
            )
            .expect_err("a reply cannot be addressed to a person"),
            ActionValidationError::TurnOutputMustBeAMessageToAConversation
        );
        assert_eq!(
            SpeakAction::with_metadata(
                SpeakTarget::Conversation(conversation),
                call_medium(),
                MessageContent::text("hi"),
                true,
                None,
                None,
                ActionMetadata::new().expect("metadata"),
            )
            .expect_err("a reply cannot be a call"),
            ActionValidationError::TurnOutputMustBeAMessageToAConversation
        );
        // 只有本轮产出可以引用某条消息。
        assert_eq!(
            SpeakAction::with_metadata(
                SpeakTarget::Person(person),
                SpeakMedium::Message,
                MessageContent::text("hi"),
                false,
                Some(crate::MessageId::new()),
                Some(ProactiveMotive::CheckIn),
                ActionMetadata::new().expect("metadata"),
            )
            .expect_err("proactive contact cannot reply"),
            ActionValidationError::ReplyRequiresTurnOutput
        );
    }

    /// 媒介与目标必须活过一次序列化往返——宿主是照动作办事的。
    ///
    /// 这条漏了的话，Core 决定"打电话"、宿主收到的是一个普通消息动作，
    /// 于是"她想打给你"变成"她给你发了句话"，而且没有任何地方报错。
    /// 测试用的宿主声明媒介：**会响、只能出声**（就是通话那类）。
    ///
    /// 走声明而不是 Core 变体是有意的——它同时验证了"Core 只按属性判，不按名字判"。
    fn call_medium() -> SpeakMedium {
        SpeakMedium::HostDeclared(HostMedium::new("test.call", true, true).expect("valid medium"))
    }

    /// 表达这条轴**逐组合**钉住（台账 §10 第 12 条 / code review P5）。
    ///
    /// 动作轴有 `action_classes_and_authorization_slots_are_decided_per_variant` 那样的
    /// 逐变体表；目标是**两个变体 × 两种媒介 × 是否本轮产出 × 有没有动机**的组合空间，
    /// 光有无兜底 match 挡不住"某组合没定义"。所以这里把每一种组合的**判据**写下来。
    ///
    /// 它已经抓住过一个真的欠约束：`Conversation + Call` 原本是合法的，但会话不是可拨号
    /// 对象——宿主拿不到被叫号，只能去猜。规则补成"打电话必须有 `Person` 目标"。
    #[test]
    fn every_speak_target_and_medium_combination_is_decided() {
        use ActionValidationError as E;

        let person = PersonId::new();
        let conversation = ConversationId::new();
        let text = || MessageContent::text("喂，是我");

        /// (目标, 媒介, 是否本轮产出, 动机, 期望的拒绝理由)
        type Case = (
            SpeakTarget,
            SpeakMedium,
            bool,
            Option<ProactiveMotive>,
            Option<E>,
        );

        let cases: Vec<Case> = vec![
            // —— 本轮产出：只能是"给本会话发消息"，别的形态都不叫回复 ——
            (
                SpeakTarget::Conversation(conversation),
                SpeakMedium::Message,
                true,
                None,
                None,
            ),
            (
                SpeakTarget::Person(person),
                SpeakMedium::Message,
                true,
                None,
                Some(E::TurnOutputMustBeAMessageToAConversation),
            ),
            (
                SpeakTarget::Person(person),
                call_medium(),
                true,
                None,
                Some(E::TurnOutputMustBeAMessageToAConversation),
            ),
            (
                SpeakTarget::Conversation(conversation),
                call_medium(),
                true,
                None,
                Some(E::TurnOutputMustBeAMessageToAConversation),
            ),
            // —— 主动接触：必须有动机 ——
            (
                SpeakTarget::Conversation(conversation),
                SpeakMedium::Message,
                false,
                None,
                Some(E::ProactiveContactNeedsAMotive),
            ),
            (
                SpeakTarget::Person(person),
                call_medium(),
                false,
                None,
                Some(E::ProactiveContactNeedsAMotive),
            ),
            // —— 有动机的主动接触：消息可以发给会话或人；电话只能打给人 ——
            (
                SpeakTarget::Conversation(conversation),
                SpeakMedium::Message,
                false,
                Some(ProactiveMotive::CheckIn),
                None,
            ),
            (
                SpeakTarget::Person(person),
                SpeakMedium::Message,
                false,
                Some(ProactiveMotive::CheckIn),
                None,
            ),
            (
                SpeakTarget::Person(person),
                call_medium(),
                false,
                Some(ProactiveMotive::CheckIn),
                None,
            ),
            (
                SpeakTarget::Conversation(conversation),
                call_medium(),
                false,
                Some(ProactiveMotive::CheckIn),
                Some(E::RingingMediumRequiresAPersonTarget),
            ),
        ];

        for (target, medium, is_turn_output, motive, expected) in cases {
            let label = format!(
                "{target:?} + {medium:?} + turn_output={is_turn_output} + motive={motive:?}"
            );
            let result = SpeakAction::with_metadata(
                target,
                medium,
                text(),
                is_turn_output,
                None,
                motive,
                ActionMetadata::new().expect("metadata"),
            );
            match expected {
                None => assert!(result.is_ok(), "{label} 应该合法：{result:?}"),
                Some(expected) => assert_eq!(
                    result
                        .expect_err(&format!("{label} 应该被拒绝"))
                        .to_string(),
                    expected.to_string(),
                    "{label} 的拒绝理由"
                ),
            }
        }

        // 电话只承载说话这条，在**动作**与**意图**两条路上都要挡（§1.2：反序列化路径
        // 不能比意图路径宽松）。
        let unspeakable = || unspeakable_form_content();
        assert_eq!(
            SpeakAction::with_metadata(
                SpeakTarget::Person(person),
                call_medium(),
                unspeakable(),
                false,
                None,
                Some(ProactiveMotive::CheckIn),
                ActionMetadata::new().expect("metadata"),
            )
            .expect_err("电话承载不了表情")
            .to_string(),
            E::Proactive(crate::ProactiveValidationError::SpeechOnlyMediumRequiresSpeech)
                .to_string(),
        );
        // 反序列化路径不能比构造函数宽松（§1.2）：把合法的 `Person + Call` 的目标换成
        // 会话，这种组合必须**读不回来**。
        let call_to_person = ProposedAction::speak(
            SpeakTarget::Person(person),
            call_medium(),
            MessageContent::text("喂，是我"),
            false,
            Some(ProactiveMotive::CheckIn),
        )
        .expect("valid call");
        let mut payload = serde_json::to_value(&call_to_person).expect("serialize");
        assert!(
            payload["payload"].get("target").is_some(),
            "载荷形状和判据假设不符，先看真实结构：{payload}"
        );
        let before = payload.clone();
        payload["payload"]["target"] = serde_json::json!({ "conversation": conversation });
        assert_ne!(payload, before, "目标替换没生效，判据失效");
        assert!(
            serde_json::from_value::<ProposedAction>(payload).is_err(),
            "会话 + 电话这种组合必须读不回来"
        );
    }

    /// 媒介的判据按**属性**、不按名字（台账 §1.2 规则 A / code review 后的 A 方案）。
    ///
    /// 这条是"Core 不认识任何宿主功能"的判据本身：下面用的媒介名全是测试自己编的
    /// （`test.ringing_speech` 之类），Core 一个都不认识——它只知道"会响""只能出声"。
    /// 所以宿主新增一个只能出声的媒介、或者一个会响但能带图的媒介，规则自动覆盖，
    /// **Core 零改动**。
    #[test]
    fn medium_rules_follow_declared_properties_not_names() {
        use ActionValidationError as E;

        let medium = |name: &str, rings: bool, speech_only: bool| {
            SpeakMedium::HostDeclared(
                HostMedium::new(name, rings, speech_only).expect("valid medium"),
            )
        };
        let person = PersonId::new();
        let conversation = ConversationId::new();
        let build = |target: SpeakTarget, medium: SpeakMedium, content: MessageContent| {
            SpeakAction::with_metadata(
                target,
                medium,
                content,
                false,
                None,
                Some(ProactiveMotive::CheckIn),
                ActionMetadata::new().expect("metadata"),
            )
        };

        // 会响 ⇒ 目标必须是人。名字完全由测试编，Core 不认。
        let error = build(
            SpeakTarget::Conversation(conversation),
            medium("test.ringing_speech", true, true),
            MessageContent::text("喂"),
        )
        .expect_err("会响的媒介不能指向会话");
        assert_eq!(
            error.to_string(),
            E::RingingMediumRequiresAPersonTarget.to_string()
        );

        // **不会响**的媒介可以指向会话——证明判据是 `rings_peer` 属性，而不是"哪个名字"。
        assert!(
            build(
                SpeakTarget::Conversation(conversation),
                medium("test.quiet_speech", false, true),
                MessageContent::text("喂"),
            )
            .is_ok(),
            "不会响的媒介不该被要求『目标必须是人』"
        );

        // 只能出声 ⇒ 不能带图/表情/唱歌；**不是**只能出声的媒介就可以带。
        let error = build(
            SpeakTarget::Person(person),
            medium("test.ringing_speech", true, true),
            unspeakable_form_content(),
        )
        .expect_err("只能出声的媒介带不了表情");
        assert!(error.to_string().contains("speech-only"), "{error}");

        assert!(
            build(
                SpeakTarget::Person(person),
                medium("test.ringing_rich", true, false),
                unspeakable_form_content(),
            )
            .is_ok(),
            "不是只能出声的媒介不该被内容规则挡住"
        );

        // `Message` 是 Core 自己 typed 的那个：会响=false、只能出声=false，且可以带图。
        assert!(!SpeakMedium::Message.rings_peer());
        assert!(!SpeakMedium::Message.is_speech_only());
        assert!(
            build(
                SpeakTarget::Conversation(conversation),
                SpeakMedium::Message,
                unspeakable_form_content(),
            )
            .is_ok()
        );

        // 声明本身要过形状校验：名字非空、有界、小写点分、不含 NUL。
        for bad in ["", "  ", "QQ.Call", "qq call", "qq\0call", &"x".repeat(200)] {
            assert!(
                HostMedium::new(bad, true, true).is_err(),
                "{bad:?} 不该是合法的媒介名"
            );
        }
    }

    #[test]
    fn the_speak_target_and_medium_survive_a_round_trip() {
        let person = PersonId::new();
        let action = SpeakAction::proactive(
            person,
            MessageContent::text("喂，是我"),
            ProactiveMotive::CheckIn,
            call_medium(),
        )
        .expect("valid action");
        assert_eq!(action.medium, call_medium());
        assert_eq!(action.target, SpeakTarget::Person(person));
        assert_eq!(action.person_id(), Some(person));
        assert_eq!(action.conversation_id(), None);

        let encoded = serde_json::to_string(&ProposedAction::Speak(action.clone()))
            .expect("serialize action");
        let decoded: ProposedAction = serde_json::from_str(&encoded).expect("deserialize action");
        match decoded {
            ProposedAction::Speak(decoded) => {
                assert_eq!(decoded.medium, call_medium(), "媒介在动作往返里丢了");
                assert_eq!(decoded.target, SpeakTarget::Person(person), "目标丢了");
                assert_eq!(decoded, action);
            }
            other => panic!("解出来不是 Speak: {other:?}"),
        }

        // 没有 medium 的动作载荷**读不出来**：动作不落盘，两端同仓同发，
        // 少一个字段就是坏载荷，不该按一个猜出来的媒介继续走。
        //
        // 用 serde 摘字段而不是字符串替换：媒介现在是一个对象（`{"host_declared":…}`），
        // 按文本改会在形状变化后**静默失效**——原来的写法正是这样，靠下面的"判据失效"
        // 守卫才被发现（这是那条守卫该做的事）。
        let mut missing_medium: serde_json::Value =
            serde_json::from_str(&encoded).expect("encoded action is valid json");
        let removed = missing_medium["payload"]
            .as_object_mut()
            .expect("speak payload is an object")
            .remove("medium");
        assert!(removed.is_some(), "缺字段载荷构造失败，判据失效");
        assert!(
            serde_json::from_value::<ProposedAction>(missing_medium).is_err(),
            "缺 medium 的动作载荷必须读不出来"
        );
    }

    #[test]
    fn proposed_action_serializes_with_stable_variant_names() {
        let action = ProposedAction::speak(
            SpeakTarget::Person(PersonId::new()),
            call_medium(),
            MessageContent::text("hello"),
            false,
            Some(ProactiveMotive::Curiosity),
        )
        .expect("valid action");
        let encoded = serde_json::to_string(&action).expect("serialize action");
        assert!(encoded.contains("speak"));
        let decoded: ProposedAction = serde_json::from_str(&encoded).expect("decode action");
        assert_eq!(decoded, action);
    }

    #[test]
    fn action_deserialization_cannot_bypass_validation() {
        let action =
            ProposedAction::send_message(ConversationId::new(), MessageContent::text("hello"))
                .expect("valid action");
        let mut encoded = serde_json::to_value(&action).expect("serialize action");
        encoded["payload"]["content"]["text"] = serde_json::json!("   ");
        assert!(serde_json::from_value::<ProposedAction>(encoded).is_err());

        let mut encoded = serde_json::to_value(action).expect("serialize action");
        encoded["payload"]["metadata"]["idempotency_key"] = serde_json::json!("");
        assert!(serde_json::from_value::<ProposedAction>(encoded).is_err());
    }

    #[test]
    fn platform_neutral_actions_have_validated_scopes_and_stable_serde() {
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let actions = vec![
            ProposedAction::use_tool(
                "weather.current",
                r#"{"city":"Shanghai"}"#,
                ActionScope::Global,
            )
            .expect("tool action"),
            ProposedAction::send_message(conversation_id, MessageContent::text("answer"))
                .expect("valid reply"),
            ProposedAction::reach_out(
                person_id,
                MessageContent::text("checking in"),
                ProactiveMotive::FollowUp,
            )
            .expect("valid reach-out"),
        ];

        assert_eq!(actions[0].scope(), ActionScope::Global);
        assert_eq!(
            actions[1].scope(),
            ActionScope::Conversation(conversation_id)
        );
        assert_eq!(actions[2].scope(), ActionScope::Person(person_id));
        for action in actions {
            let encoded = serde_json::to_string(&action).expect("serialize action");
            assert_eq!(
                serde_json::from_str::<ProposedAction>(&encoded).expect("deserialize action"),
                action
            );
        }

        assert_eq!(
            ProposedAction::use_tool(" ", "{}", ActionScope::Global).expect_err("blank tool name"),
            ActionValidationError::EmptyToolName
        );
        assert_eq!(
            ProposedAction::use_tool(
                "weather.current",
                "x".repeat(MAX_TOOL_INPUT_BYTES + 1),
                ActionScope::Global,
            )
            .expect_err("bounded tool input"),
            ActionValidationError::ToolInputTooLong {
                length: MAX_TOOL_INPUT_BYTES + 1,
                maximum: MAX_TOOL_INPUT_BYTES,
            }
        );
    }
}
