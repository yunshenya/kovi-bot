//! Platform-neutral cognitive intents.

use crate::action::{
    ActionMetadata, ActionScope, ActionValidationError, CancelGoalAction, CreateOpenLoopAction,
    ProposedAction, ResolveOpenLoopAction, SpeakAction, SpeakMedium, SpeakTarget, StartGoalAction,
    ToolAction,
};
use crate::goal::{GoalDraft, GoalOwner};
use crate::open_loop::{OpenLoopDraft, OpenLoopOwner};
use crate::proactive::{ProactiveMotive, ProactiveValidationError};
use crate::{ConversationId, GoalId, MessageContent, MessageId, OpenLoopId, PersonId};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolNotificationPolicy {
    #[default]
    Final,
    Each,
    EachAndFinal,
}

/// A high-level thing Yunxi wants to accomplish.  Intents do not imply that a
/// delivery channel exists; conversion into a proposed action is still
/// subject to host capabilities and arbiter policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum CognitiveIntent {
    /// 表达（台账 §1）：把某个东西说出来，给某个目标，用某种媒介。
    ///
    /// 以前这里是 `SendMessage` 与 `ReachOut` 两个变体，于是目标与媒介被编码进
    /// **种类**里；现在它们是数据，加一个新落点或新媒介不需要动 Core 的类型。
    Speak {
        target: SpeakTarget,
        medium: SpeakMedium,
        content: MessageContent,
        /// 是不是**这一轮**她自己的可见产出（回复）。见台账 §6.1 / §6.2。
        is_turn_output: bool,
        reply_to: Option<MessageId>,
        /// 主动接触的动机。非本轮产出必须有。
        motive: Option<ProactiveMotive>,
    },
    UseTool {
        tool_name: String,
        input: String,
        scope: ActionScope,
        #[serde(default)]
        notification_policy: ToolNotificationPolicy,
    },
    CreateOpenLoop(OpenLoopDraft),
    ResolveOpenLoop {
        open_loop_id: OpenLoopId,
        owner: OpenLoopOwner,
    },
    StartGoal(GoalDraft),
    CancelGoal {
        goal_id: GoalId,
        owner: GoalOwner,
    },
    Noop,
}

impl<'de> Deserialize<'de> for CognitiveIntent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "type", content = "payload", rename_all = "snake_case")]
        #[serde(deny_unknown_fields)]
        enum Wire {
            Speak {
                target: SpeakTarget,
                /// 老载荷里没有这个字段；缺省即"发消息"，所以是向后兼容的。
                #[serde(default)]
                medium: SpeakMedium,
                content: MessageContent,
                is_turn_output: bool,
                #[serde(default)]
                reply_to: Option<MessageId>,
                #[serde(default)]
                motive: Option<ProactiveMotive>,
            },
            UseTool {
                tool_name: String,
                input: String,
                scope: ActionScope,
                #[serde(default)]
                notification_policy: ToolNotificationPolicy,
            },
            CreateOpenLoop(OpenLoopDraft),
            ResolveOpenLoop {
                open_loop_id: OpenLoopId,
                owner: OpenLoopOwner,
            },
            StartGoal(GoalDraft),
            CancelGoal {
                goal_id: GoalId,
                owner: GoalOwner,
            },
            Noop,
        }

        let intent = match Wire::deserialize(deserializer)? {
            Wire::Speak {
                target,
                medium,
                content,
                is_turn_output,
                reply_to,
                motive,
            } => Self::Speak {
                target,
                medium,
                content,
                is_turn_output,
                reply_to,
                motive,
            },
            Wire::UseTool {
                tool_name,
                input,
                scope,
                notification_policy,
            } => Self::UseTool {
                tool_name,
                input,
                scope,
                notification_policy,
            },
            Wire::CreateOpenLoop(draft) => Self::CreateOpenLoop(draft),
            Wire::ResolveOpenLoop {
                open_loop_id,
                owner,
            } => Self::ResolveOpenLoop {
                open_loop_id,
                owner,
            },
            Wire::StartGoal(draft) => Self::StartGoal(draft),
            Wire::CancelGoal { goal_id, owner } => Self::CancelGoal { goal_id, owner },
            Wire::Noop => Self::Noop,
        };
        intent.validate().map_err(serde::de::Error::custom)?;
        Ok(intent)
    }
}

impl CognitiveIntent {
    /// 回复：这一轮的可见产出（台账 §6.2）。
    #[must_use]
    pub fn reply(conversation_id: ConversationId, content: MessageContent) -> Self {
        Self::Speak {
            target: SpeakTarget::Conversation(conversation_id),
            medium: SpeakMedium::Message,
            content,
            is_turn_output: true,
            reply_to: None,
            motive: None,
        }
    }

    #[must_use]
    pub fn respond_to(
        conversation_id: ConversationId,
        content: MessageContent,
        reply_to: Option<MessageId>,
    ) -> Self {
        Self::Speak {
            target: SpeakTarget::Conversation(conversation_id),
            medium: SpeakMedium::Message,
            content,
            is_turn_output: true,
            reply_to,
            motive: None,
        }
    }

    /// 主动接触一个人：不是本轮产出，因此带动机。
    #[must_use]
    pub fn proactive(
        person_id: PersonId,
        content: MessageContent,
        motive: ProactiveMotive,
        medium: SpeakMedium,
    ) -> Self {
        Self::Speak {
            target: SpeakTarget::Person(person_id),
            medium,
            content,
            is_turn_output: false,
            reply_to: None,
            motive: Some(motive),
        }
    }

    #[must_use]
    pub fn use_tool(
        tool_name: impl Into<String>,
        input: impl Into<String>,
        scope: ActionScope,
    ) -> Self {
        Self::use_tool_with_notification_policy(
            tool_name,
            input,
            scope,
            ToolNotificationPolicy::Final,
        )
    }

    #[must_use]
    pub fn use_tool_with_notification_policy(
        tool_name: impl Into<String>,
        input: impl Into<String>,
        scope: ActionScope,
        notification_policy: ToolNotificationPolicy,
    ) -> Self {
        Self::UseTool {
            tool_name: tool_name.into(),
            input: input.into(),
            scope,
            notification_policy,
        }
    }

    #[must_use]
    pub fn create_open_loop(draft: OpenLoopDraft) -> Self {
        Self::CreateOpenLoop(draft)
    }

    #[must_use]
    pub const fn resolve_open_loop(open_loop_id: OpenLoopId, owner: OpenLoopOwner) -> Self {
        Self::ResolveOpenLoop {
            open_loop_id,
            owner,
        }
    }

    #[must_use]
    pub fn start_goal(draft: GoalDraft) -> Self {
        Self::StartGoal(draft)
    }

    #[must_use]
    pub const fn cancel_goal(goal_id: GoalId, owner: GoalOwner) -> Self {
        Self::CancelGoal { goal_id, owner }
    }

    #[must_use]
    pub const fn noop() -> Self {
        Self::Noop
    }

    pub fn validate(&self) -> Result<(), IntentValidationError> {
        match self {
            Self::Speak {
                target,
                medium,
                content,
                is_turn_output,
                reply_to,
                motive,
            } => speak_action(
                *target,
                *medium,
                content.clone(),
                *is_turn_output,
                *reply_to,
                *motive,
            )
            .map(|_| ())
            .map_err(IntentValidationError::Action),
            Self::UseTool {
                tool_name,
                input,
                scope,
                ..
            } => ToolAction::new(tool_name.clone(), input.clone(), *scope)
                .map(|_| ())
                .map_err(IntentValidationError::Action),
            Self::CreateOpenLoop(draft) => CreateOpenLoopAction::new(draft.clone())
                .map(|_| ())
                .map_err(IntentValidationError::Action),
            Self::ResolveOpenLoop {
                open_loop_id,
                owner,
            } => ResolveOpenLoopAction::new(*open_loop_id, *owner)
                .map(|_| ())
                .map_err(IntentValidationError::Action),
            Self::StartGoal(draft) => StartGoalAction::new(draft.clone())
                .map(|_| ())
                .map_err(IntentValidationError::Action),
            Self::CancelGoal { goal_id, owner } => CancelGoalAction::new(*goal_id, *owner)
                .map(|_| ())
                .map_err(IntentValidationError::Action),
            Self::Noop => Ok(()),
        }
    }

    pub fn propose_action(&self) -> Result<ProposedAction, IntentValidationError> {
        self.validate()?;
        match self {
            Self::Speak {
                target,
                medium,
                content,
                is_turn_output,
                reply_to,
                motive,
            } => speak_action(
                *target,
                *medium,
                content.clone(),
                *is_turn_output,
                *reply_to,
                *motive,
            )
            .map(ProposedAction::Speak)
            .map_err(IntentValidationError::Action),
            Self::UseTool {
                tool_name,
                input,
                scope,
                ..
            } => ToolAction::new(tool_name.clone(), input.clone(), *scope)
                .map(ProposedAction::UseTool)
                .map_err(IntentValidationError::Action),
            Self::CreateOpenLoop(draft) => CreateOpenLoopAction::new(draft.clone())
                .map(ProposedAction::CreateOpenLoop)
                .map_err(IntentValidationError::Action),
            Self::ResolveOpenLoop {
                open_loop_id,
                owner,
            } => ResolveOpenLoopAction::new(*open_loop_id, *owner)
                .map(ProposedAction::ResolveOpenLoop)
                .map_err(IntentValidationError::Action),
            Self::StartGoal(draft) => StartGoalAction::new(draft.clone())
                .map(ProposedAction::StartGoal)
                .map_err(IntentValidationError::Action),
            Self::CancelGoal { goal_id, owner } => CancelGoalAction::new(*goal_id, *owner)
                .map(ProposedAction::CancelGoal)
                .map_err(IntentValidationError::Action),
            Self::Noop => Ok(ProposedAction::Noop),
        }
    }

    #[must_use]
    pub const fn action_scope(&self) -> ActionScope {
        match self {
            Self::Speak { target, .. } => target.scope(),
            Self::UseTool { scope, .. } => *scope,
            Self::CreateOpenLoop(draft) => ActionScope::for_open_loop_owner(draft.owner()),
            Self::ResolveOpenLoop { owner, .. } => ActionScope::for_open_loop_owner(*owner),
            Self::StartGoal(draft) => ActionScope::for_goal_owner(draft.owner()),
            Self::CancelGoal { owner, .. } => ActionScope::for_goal_owner(*owner),
            Self::Noop => ActionScope::Global,
        }
    }

    #[must_use]
    pub const fn tool_notification_policy(&self) -> Option<ToolNotificationPolicy> {
        match self {
            Self::UseTool {
                notification_policy,
                ..
            } => Some(*notification_policy),
            _ => None,
        }
    }
}

/// 意图 → 表达动作。校验只写一份，`validate` 与 `propose_action` 都走它。
fn speak_action(
    target: SpeakTarget,
    medium: SpeakMedium,
    content: MessageContent,
    is_turn_output: bool,
    reply_to: Option<MessageId>,
    motive: Option<ProactiveMotive>,
) -> Result<SpeakAction, ActionValidationError> {
    SpeakAction::with_metadata(
        target,
        medium,
        content,
        is_turn_output,
        reply_to,
        motive,
        ActionMetadata::new()?,
    )
}

impl TryFrom<CognitiveIntent> for ProposedAction {
    type Error = IntentValidationError;

    fn try_from(intent: CognitiveIntent) -> Result<Self, Self::Error> {
        intent.propose_action()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IntentValidationError {
    #[error(transparent)]
    Action(#[from] ActionValidationError),
    #[error(transparent)]
    Proactive(#[from] ProactiveValidationError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GoalKind, OpenLoopKind, PersonId, ProactiveMotive};

    #[test]
    fn intent_conversion_keeps_platform_neutral_targets() {
        let conversation = ConversationId::new();
        let intent = CognitiveIntent::respond_to(
            conversation,
            MessageContent::text("answer"),
            Some(MessageId::new()),
        );
        let ProposedAction::Speak(action) = intent.propose_action().expect("valid intent") else {
            panic!("intent should become a speak action");
        };
        assert_eq!(action.target, SpeakTarget::Conversation(conversation));
        assert!(action.is_turn_output);
        assert!(action.reply_to.is_some());
    }

    #[test]
    fn proactive_intent_conversion_preserves_target_motive_and_medium() {
        let person = PersonId::new();
        let intent = CognitiveIntent::proactive(
            person,
            MessageContent::text("look"),
            ProactiveMotive::Share,
            SpeakMedium::Call,
        );
        let ProposedAction::Speak(action) = intent.propose_action().expect("valid intent") else {
            panic!("intent should become a speak action");
        };
        assert_eq!(action.target, SpeakTarget::Person(person));
        assert!(!action.is_turn_output);
        assert_eq!(action.motive, Some(ProactiveMotive::Share));
        assert_eq!(action.medium, SpeakMedium::Call);
    }

    #[test]
    fn an_intent_cannot_be_both_output_and_proactive() {
        // 两个属性互斥，而且错的形状必须**构造不出来**，不是等宿主去猜。
        let target = SpeakTarget::Conversation(ConversationId::new());
        assert!(matches!(
            speak_action(
                target,
                SpeakMedium::Message,
                MessageContent::text("hi"),
                false,
                None,
                None,
            ),
            Err(ActionValidationError::ProactiveContactNeedsAMotive)
        ));
        assert!(matches!(
            speak_action(
                SpeakTarget::Person(PersonId::new()),
                SpeakMedium::Message,
                MessageContent::text("hi"),
                true,
                None,
                None,
            ),
            Err(ActionValidationError::TurnOutputMustBeAMessageToAConversation)
        ));
    }

    #[test]
    fn intent_deserialization_cannot_bypass_content_validation() {
        let intent = CognitiveIntent::reply(ConversationId::new(), MessageContent::text("hello"));
        let mut encoded = serde_json::to_value(intent).expect("serialize intent");
        encoded["payload"]["content"]["text"] = serde_json::json!(" ");
        assert!(serde_json::from_value::<CognitiveIntent>(encoded).is_err());
    }

    #[test]
    fn new_intents_validate_and_convert_without_losing_scope() {
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let intents = vec![
            CognitiveIntent::use_tool("calendar.read", "{}", ActionScope::Person(person_id)),
            CognitiveIntent::create_open_loop(
                OpenLoopDraft::new(
                    OpenLoopOwner::Conversation(conversation_id),
                    OpenLoopKind::FollowUp,
                    "continue later",
                )
                .expect("open loop"),
            ),
            CognitiveIntent::resolve_open_loop(
                OpenLoopId::new(),
                OpenLoopOwner::Conversation(conversation_id),
            ),
            CognitiveIntent::start_goal(
                GoalDraft::new(GoalOwner::Person(person_id), GoalKind::Personal, "practice")
                    .expect("goal"),
            ),
            CognitiveIntent::cancel_goal(GoalId::new(), GoalOwner::Person(person_id)),
        ];

        for intent in intents {
            let scope = intent.action_scope();
            let encoded = serde_json::to_string(&intent).expect("serialize intent");
            let decoded = serde_json::from_str::<CognitiveIntent>(&encoded)
                .expect("deserialize validated intent");
            assert_eq!(decoded.action_scope(), scope);
            assert_eq!(decoded.propose_action().expect("propose").scope(), scope);
        }
    }

    #[test]
    fn legacy_tool_intents_default_to_final_notification() {
        let scope = ActionScope::Global;
        let legacy = serde_json::json!({
            "type": "use_tool",
            "payload": {
                "tool_name": "weather.current",
                "input": "{}",
                "scope": scope
            }
        });
        let decoded: CognitiveIntent =
            serde_json::from_value(legacy).expect("legacy tool intent should deserialize");
        assert_eq!(
            decoded.tool_notification_policy(),
            Some(ToolNotificationPolicy::Final)
        );
    }
}
