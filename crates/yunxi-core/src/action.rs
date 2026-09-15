//! Platform-neutral actions proposed by the cognitive core.
//!
//! Actions deliberately describe intent in terms of Core identifiers.  An
//! adapter is responsible for translating these values into a concrete
//! platform operation after the action arbiter has admitted the action.

use crate::goal::{GoalDraft, GoalOwner, GoalValidationError};
use crate::identity::{ConversationId, GoalId, MessageId, OpenLoopId, PersonId};
use crate::open_loop::{OpenLoopDraft, OpenLoopOwner, OpenLoopValidationError};
use crate::proactive::ProactiveMotive;
use crate::{EventId, MessageContent, MessageValidationError};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use thiserror::Error;
use uuid::Uuid;

pub const MAX_ACTION_IDEMPOTENCY_KEY_BYTES: usize = 256;
pub const MAX_ACTION_IDEMPOTENCY_KEY_CHARS: usize = 128;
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
/// Two values, not four. A voice message, a sticker or a song are not different
/// *media* at this layer: they ride inside [`MessageContent`] as the marker
/// protocol the host already parses (`[[VOICE]]` / `[[SING]]` / `[[STICKER]]`,
/// 台账 §6.6), and re-encoding them here would duplicate that protocol in a
/// second place and give the two copies a chance to disagree.
///
/// `Call` is different in kind — an out-of-band channel with its own delivery
/// semantics (the host dials a bridge) and its own validation (what she says
/// has to be *sayable*) — which is why the medium is a Core-owned field at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakMedium {
    /// A message. The default, and the meaning every existing call site had.
    #[default]
    Message,
    /// A voice call. `content` is what she says once it connects.
    Call,
}

impl SpeakMedium {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Call => "call",
        }
    }

    /// 这种媒介会不会让对方的设备**响起来**。
    #[must_use]
    pub const fn rings_peer(self) -> bool {
        matches!(self, Self::Call)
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
            #[serde(default)]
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
        crate::proactive::validate_speak_medium(self.medium, &self.content)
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
pub struct ToolAction {
    pub tool_name: String,
    pub input: String,
    pub scope: ActionScope,
    pub metadata: ActionMetadata,
}

impl ToolAction {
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

impl<'de> Deserialize<'de> for ToolAction {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateOpenLoopAction {
    pub draft: OpenLoopDraft,
    pub metadata: ActionMetadata,
}

impl CreateOpenLoopAction {
    pub fn new(draft: OpenLoopDraft) -> Result<Self, ActionValidationError> {
        Self::with_metadata(draft, ActionMetadata::new()?)
    }

    pub fn with_metadata(
        draft: OpenLoopDraft,
        metadata: ActionMetadata,
    ) -> Result<Self, ActionValidationError> {
        let action = Self { draft, metadata };
        action.validate()?;
        Ok(action)
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        self.metadata.validate()?;
        self.draft
            .validate()
            .map_err(ActionValidationError::OpenLoop)
    }

    metadata_accessors!();
}

impl<'de> Deserialize<'de> for CreateOpenLoopAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            draft: OpenLoopDraft,
            metadata: ActionMetadata,
        }

        let wire = Wire::deserialize(deserializer)?;
        Self::with_metadata(wire.draft, wire.metadata).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveOpenLoopAction {
    pub open_loop_id: OpenLoopId,
    pub owner: OpenLoopOwner,
    pub metadata: ActionMetadata,
}

impl ResolveOpenLoopAction {
    pub fn new(
        open_loop_id: OpenLoopId,
        owner: OpenLoopOwner,
    ) -> Result<Self, ActionValidationError> {
        Self::with_metadata(open_loop_id, owner, ActionMetadata::new()?)
    }

    pub fn with_metadata(
        open_loop_id: OpenLoopId,
        owner: OpenLoopOwner,
        metadata: ActionMetadata,
    ) -> Result<Self, ActionValidationError> {
        let action = Self {
            open_loop_id,
            owner,
            metadata,
        };
        action.validate()?;
        Ok(action)
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        self.metadata.validate()
    }

    metadata_accessors!();
}

impl<'de> Deserialize<'de> for ResolveOpenLoopAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            open_loop_id: OpenLoopId,
            owner: OpenLoopOwner,
            metadata: ActionMetadata,
        }

        let wire = Wire::deserialize(deserializer)?;
        Self::with_metadata(wire.open_loop_id, wire.owner, wire.metadata)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartGoalAction {
    pub draft: GoalDraft,
    pub metadata: ActionMetadata,
}

impl StartGoalAction {
    pub fn new(draft: GoalDraft) -> Result<Self, ActionValidationError> {
        Self::with_metadata(draft, ActionMetadata::new()?)
    }

    pub fn with_metadata(
        draft: GoalDraft,
        metadata: ActionMetadata,
    ) -> Result<Self, ActionValidationError> {
        let action = Self { draft, metadata };
        action.validate()?;
        Ok(action)
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        self.metadata.validate()?;
        self.draft.validate().map_err(ActionValidationError::Goal)
    }

    metadata_accessors!();
}

impl<'de> Deserialize<'de> for StartGoalAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            draft: GoalDraft,
            metadata: ActionMetadata,
        }

        let wire = Wire::deserialize(deserializer)?;
        Self::with_metadata(wire.draft, wire.metadata).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CancelGoalAction {
    pub goal_id: GoalId,
    pub owner: GoalOwner,
    pub metadata: ActionMetadata,
}

impl CancelGoalAction {
    pub fn new(goal_id: GoalId, owner: GoalOwner) -> Result<Self, ActionValidationError> {
        Self::with_metadata(goal_id, owner, ActionMetadata::new()?)
    }

    pub fn with_metadata(
        goal_id: GoalId,
        owner: GoalOwner,
        metadata: ActionMetadata,
    ) -> Result<Self, ActionValidationError> {
        let action = Self {
            goal_id,
            owner,
            metadata,
        };
        action.validate()?;
        Ok(action)
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        self.metadata.validate()
    }

    metadata_accessors!();
}

impl<'de> Deserialize<'de> for CancelGoalAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            goal_id: GoalId,
            owner: GoalOwner,
            metadata: ActionMetadata,
        }

        let wire = Wire::deserialize(deserializer)?;
        Self::with_metadata(wire.goal_id, wire.owner, wire.metadata)
            .map_err(serde::de::Error::custom)
    }
}

/// A platform-neutral side effect proposed by Core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ProposedAction {
    /// 表达（台账 §1）。
    Speak(SpeakAction),
    /// 作为（台账 §1）。
    UseTool(ToolAction),
    CreateOpenLoop(CreateOpenLoopAction),
    ResolveOpenLoop(ResolveOpenLoopAction),
    StartGoal(StartGoalAction),
    CancelGoal(CancelGoalAction),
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
        ToolAction::new(tool_name, input, scope).map(Self::UseTool)
    }

    pub fn create_open_loop(draft: OpenLoopDraft) -> Result<Self, ActionValidationError> {
        CreateOpenLoopAction::new(draft).map(Self::CreateOpenLoop)
    }

    pub fn resolve_open_loop(
        open_loop_id: OpenLoopId,
        owner: OpenLoopOwner,
    ) -> Result<Self, ActionValidationError> {
        ResolveOpenLoopAction::new(open_loop_id, owner).map(Self::ResolveOpenLoop)
    }

    pub fn start_goal(draft: GoalDraft) -> Result<Self, ActionValidationError> {
        StartGoalAction::new(draft).map(Self::StartGoal)
    }

    pub fn cancel_goal(goal_id: GoalId, owner: GoalOwner) -> Result<Self, ActionValidationError> {
        CancelGoalAction::new(goal_id, owner).map(Self::CancelGoal)
    }

    /// Stamp the trusted actor supplied by the host event onto an action.
    /// Model intents intentionally do not get to choose this value.
    #[must_use]
    pub fn with_actor(mut self, actor: PersonId) -> Self {
        match &mut self {
            Self::Speak(action) => action.metadata.actor = Some(actor),
            Self::UseTool(action) => action.metadata.actor = Some(actor),
            Self::CreateOpenLoop(action) => action.metadata.actor = Some(actor),
            Self::ResolveOpenLoop(action) => action.metadata.actor = Some(actor),
            Self::StartGoal(action) => action.metadata.actor = Some(actor),
            Self::CancelGoal(action) => action.metadata.actor = Some(actor),
            Self::Noop => {}
        }
        self
    }

    pub fn validate(&self) -> Result<(), ActionValidationError> {
        match self {
            Self::Speak(action) => action.validate(),
            Self::UseTool(action) => action.validate(),
            Self::CreateOpenLoop(action) => action.validate(),
            Self::ResolveOpenLoop(action) => action.validate(),
            Self::StartGoal(action) => action.validate(),
            Self::CancelGoal(action) => action.validate(),
            Self::Noop => Ok(()),
        }
    }

    #[must_use]
    pub const fn action_id(&self) -> Option<ActionId> {
        match self {
            Self::Speak(action) => Some(action.action_id()),
            Self::UseTool(action) => Some(action.action_id()),
            Self::CreateOpenLoop(action) => Some(action.action_id()),
            Self::ResolveOpenLoop(action) => Some(action.action_id()),
            Self::StartGoal(action) => Some(action.action_id()),
            Self::CancelGoal(action) => Some(action.action_id()),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub fn idempotency_key(&self) -> Option<&str> {
        match self {
            Self::Speak(action) => Some(action.idempotency_key()),
            Self::UseTool(action) => Some(action.idempotency_key()),
            Self::CreateOpenLoop(action) => Some(action.idempotency_key()),
            Self::ResolveOpenLoop(action) => Some(action.idempotency_key()),
            Self::StartGoal(action) => Some(action.idempotency_key()),
            Self::CancelGoal(action) => Some(action.idempotency_key()),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn issued_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Speak(action) => Some(action.issued_at()),
            Self::UseTool(action) => Some(action.issued_at()),
            Self::CreateOpenLoop(action) => Some(action.issued_at()),
            Self::ResolveOpenLoop(action) => Some(action.issued_at()),
            Self::StartGoal(action) => Some(action.issued_at()),
            Self::CancelGoal(action) => Some(action.issued_at()),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Speak(action) => action.expires_at(),
            Self::UseTool(action) => action.expires_at(),
            Self::CreateOpenLoop(action) => action.expires_at(),
            Self::ResolveOpenLoop(action) => action.expires_at(),
            Self::StartGoal(action) => action.expires_at(),
            Self::CancelGoal(action) => action.expires_at(),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn generation(&self) -> Option<u64> {
        match self {
            Self::Speak(action) => Some(action.generation()),
            Self::UseTool(action) => Some(action.generation()),
            Self::CreateOpenLoop(action) => Some(action.generation()),
            Self::ResolveOpenLoop(action) => Some(action.generation()),
            Self::StartGoal(action) => Some(action.generation()),
            Self::CancelGoal(action) => Some(action.generation()),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn actor(&self) -> Option<PersonId> {
        match self {
            Self::Speak(action) => action.actor(),
            Self::UseTool(action) => action.actor(),
            Self::CreateOpenLoop(action) => action.actor(),
            Self::ResolveOpenLoop(action) => action.actor(),
            Self::StartGoal(action) => action.actor(),
            Self::CancelGoal(action) => action.actor(),
            Self::Noop => None,
        }
    }

    #[must_use]
    pub const fn scope(&self) -> ActionScope {
        match self {
            Self::Speak(action) => action.target.scope(),
            Self::UseTool(action) => action.scope,
            Self::CreateOpenLoop(action) => ActionScope::for_open_loop_owner(action.draft.owner()),
            Self::ResolveOpenLoop(action) => ActionScope::for_open_loop_owner(action.owner),
            Self::StartGoal(action) => ActionScope::for_goal_owner(action.draft.owner()),
            Self::CancelGoal(action) => ActionScope::for_goal_owner(action.owner),
            Self::Noop => ActionScope::Global,
        }
    }

    /// The §1.2 classification point: what this action *is*, and which of its
    /// properties Core owns.
    ///
    /// **This `match` deliberately has no `_` arm.** Adding an action variant
    /// is a compile error here until somebody answers, on the spot, "is this
    /// expression or an act? is it this turn's own output?". A catch-all looks
    /// cheaper, but there is no safe place for it to land:
    ///
    /// - falling through to *expression* hands an unreviewed action the
    ///   ceiling exemption of §6.1;
    /// - falling through to *act* makes an action whose host never declared it
    ///   fail closed — and can quietly kill the invariant that a reply always
    ///   leaves;
    /// - falling through to *commitment*/*silence* drops it out of the
    ///   accounting altogether.
    ///
    /// A no-`_` match only guarantees somebody **made** a decision, not that the
    /// decision is **right** — the criterion is the ledger §1.2. The half that
    /// catches a wrong decision is
    /// `arbiter::tests::action_classes_and_authorization_slots_are_decided_per_variant`,
    /// which pins one line per variant.
    #[must_use]
    pub fn classify(&self) -> ActionClass<'_> {
        match self {
            Self::Speak(action) => ActionClass::Expression {
                is_turn_output: action.is_turn_output,
            },
            Self::UseTool(action) => ActionClass::Act {
                tool_name: &action.tool_name,
            },
            Self::CreateOpenLoop(_)
            | Self::ResolveOpenLoop(_)
            | Self::StartGoal(_)
            | Self::CancelGoal(_) => ActionClass::Commitment,
            Self::Noop => ActionClass::Silence,
        }
    }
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
    /// **Commitment** (台账 §1). Changes Core's own state: open loops, goals,
    /// reminders.
    Commitment,
    /// **Silence** (台账 §1). No expression and no act.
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
    use crate::{GoalKind, OpenLoopKind};
    use chrono::Duration;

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
                MessageContent::sticker("cat", "猫猫歪头"),
                ProactiveMotive::Share,
                SpeakMedium::Call,
                ActionMetadata::new().expect("metadata"),
            )
            .expect_err("电话承载不了表情"),
            ActionValidationError::Proactive(crate::ProactiveValidationError::CallRequiresSpeech)
        );
        assert!(
            SpeakAction::proactive(
                PersonId::new(),
                MessageContent::sticker("cat", "猫猫歪头"),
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
                SpeakMedium::Call,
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
                SpeakMedium::Call,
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
    #[test]
    fn the_speak_target_and_medium_survive_a_round_trip() {
        let person = PersonId::new();
        let action = SpeakAction::proactive(
            person,
            MessageContent::text("喂，是我"),
            ProactiveMotive::CheckIn,
            SpeakMedium::Call,
        )
        .expect("valid action");
        assert_eq!(action.medium, SpeakMedium::Call);
        assert_eq!(action.target, SpeakTarget::Person(person));
        assert_eq!(action.person_id(), Some(person));
        assert_eq!(action.conversation_id(), None);

        let encoded = serde_json::to_string(&ProposedAction::Speak(action.clone()))
            .expect("serialize action");
        let decoded: ProposedAction = serde_json::from_str(&encoded).expect("deserialize action");
        match decoded {
            ProposedAction::Speak(decoded) => {
                assert_eq!(decoded.medium, SpeakMedium::Call, "媒介在动作往返里丢了");
                assert_eq!(decoded.target, SpeakTarget::Person(person), "目标丢了");
                assert_eq!(decoded, action);
            }
            other => panic!("解出来不是 Speak: {other:?}"),
        }

        // 老动作载荷（没有 medium）必须当成消息。
        let legacy = encoded.replace(",\"medium\":\"call\"", "");
        assert_ne!(legacy, encoded, "老载荷构造失败，判据失效");
        let decoded: ProposedAction = serde_json::from_str(&legacy).expect("老载荷该能读");
        match decoded {
            ProposedAction::Speak(decoded) => assert_eq!(decoded.medium, SpeakMedium::Message),
            other => panic!("解出来不是 Speak: {other:?}"),
        }
    }

    #[test]
    fn proposed_action_serializes_with_stable_variant_names() {
        let action = ProposedAction::speak(
            SpeakTarget::Person(PersonId::new()),
            SpeakMedium::Call,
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
    fn management_and_tool_actions_have_validated_scopes_and_stable_serde() {
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let open_loop = OpenLoopDraft::new(
            OpenLoopOwner::Conversation(conversation_id),
            OpenLoopKind::FollowUp,
            "ask again",
        )
        .expect("open-loop draft");
        let goal = GoalDraft::new(
            GoalOwner::Person(person_id),
            GoalKind::Personal,
            "learn Rust",
        )
        .expect("goal draft");
        let actions = vec![
            ProposedAction::use_tool(
                "weather.current",
                r#"{"city":"Shanghai"}"#,
                ActionScope::Global,
            )
            .expect("tool action"),
            ProposedAction::create_open_loop(open_loop).expect("create open loop"),
            ProposedAction::resolve_open_loop(
                OpenLoopId::new(),
                OpenLoopOwner::Conversation(conversation_id),
            )
            .expect("resolve open loop"),
            ProposedAction::start_goal(goal).expect("start goal"),
            ProposedAction::cancel_goal(GoalId::new(), GoalOwner::Person(person_id))
                .expect("cancel goal"),
        ];

        assert_eq!(actions[0].scope(), ActionScope::Global);
        assert_eq!(
            actions[1].scope(),
            ActionScope::Conversation(conversation_id)
        );
        assert_eq!(actions[3].scope(), ActionScope::Person(person_id));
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
