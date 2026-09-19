//! Platform-neutral cognitive intents.

use crate::action::action::{
    ActAction, ActionMetadata, ActionScope, ActionValidationError, ProposedAction, SpeakAction,
    SpeakMedium, SpeakTarget,
};
use crate::proactive::{ProactiveMotive, ProactiveValidationError};
use crate::{ConversationId, MessageContent, MessageId, PersonId};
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
    /// 作为（台账 §1）。
    #[serde(rename = "act")]
    Act {
        tool_name: String,
        input: String,
        scope: ActionScope,
        notification_policy: ToolNotificationPolicy,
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
                medium: SpeakMedium,
                content: MessageContent,
                is_turn_output: bool,
                #[serde(default)]
                reply_to: Option<MessageId>,
                #[serde(default)]
                motive: Option<ProactiveMotive>,
            },
            #[serde(rename = "act")]
            Act {
                tool_name: String,
                input: String,
                scope: ActionScope,
                notification_policy: ToolNotificationPolicy,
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
            Wire::Act {
                tool_name,
                input,
                scope,
                notification_policy,
            } => Self::Act {
                tool_name,
                input,
                scope,
                notification_policy,
            },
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
        Self::Act {
            tool_name: tool_name.into(),
            input: input.into(),
            scope,
            notification_policy,
        }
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
                medium.clone(),
                content.clone(),
                *is_turn_output,
                *reply_to,
                *motive,
            )
            .map(|_| ())
            .map_err(IntentValidationError::Action),
            Self::Act {
                tool_name,
                input,
                scope,
                ..
            } => ActAction::new(tool_name.clone(), input.clone(), *scope)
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
                medium.clone(),
                content.clone(),
                *is_turn_output,
                *reply_to,
                *motive,
            )
            .map(ProposedAction::Speak)
            .map_err(IntentValidationError::Action),
            Self::Act {
                tool_name,
                input,
                scope,
                ..
            } => ActAction::new(tool_name.clone(), input.clone(), *scope)
                .map(ProposedAction::Act)
                .map_err(IntentValidationError::Action),
            Self::Noop => Ok(ProposedAction::Noop),
        }
    }

    #[must_use]
    pub const fn action_scope(&self) -> ActionScope {
        match self {
            Self::Speak { target, .. } => target.scope(),
            Self::Act { scope, .. } => *scope,
            Self::Noop => ActionScope::Global,
        }
    }

    #[must_use]
    pub const fn tool_notification_policy(&self) -> Option<ToolNotificationPolicy> {
        match self {
            Self::Act {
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
    use crate::{PersonId, ProactiveMotive};

    use crate::HostMedium;

    /// 测试用的宿主声明媒介：**会响、只能出声**（就是通话那类）。
    ///
    /// 走声明而不是 Core 变体是有意的——它同时验证了"Core 只按属性判，不按名字判"。
    fn call_medium() -> SpeakMedium {
        SpeakMedium::HostDeclared(HostMedium::new("test.call", true, true).expect("valid medium"))
    }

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
            call_medium(),
        );
        let ProposedAction::Speak(action) = intent.propose_action().expect("valid intent") else {
            panic!("intent should become a speak action");
        };
        assert_eq!(action.target, SpeakTarget::Person(person));
        assert!(!action.is_turn_output);
        assert_eq!(action.motive, Some(ProactiveMotive::Share));
        assert_eq!(action.medium, call_medium());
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
            CognitiveIntent::reply(conversation_id, MessageContent::text("answer")),
            CognitiveIntent::proactive(
                person_id,
                MessageContent::text("checking in"),
                ProactiveMotive::FollowUp,
                call_medium(),
            ),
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

    /// 意图是宿主与 Core 之间的在线载荷，两端同仓同发：**没有旧拼写、没有缺省字段**。
    ///
    /// 少一个字段或用一个改过名的种类，都必须当场读失败——否则"这个字段是什么"会在
    /// 升级窗口里出现两种答案（一边按缺省、一边按显式值），而它们本该是同一个东西。
    #[test]
    fn tool_intents_have_one_spelling_and_no_field_defaults() {
        let scope = ActionScope::Global;
        assert!(
            serde_json::from_value::<CognitiveIntent>(serde_json::json!({
                "type": "use_tool",
                "payload": {
                    "tool_name": "weather.current",
                    "input": "{}",
                    "scope": scope,
                    "notification_policy": "final"
                }
            }))
            .is_err(),
            "旧种类名 use_tool 必须读不出来"
        );
        assert!(
            serde_json::from_value::<CognitiveIntent>(serde_json::json!({
                "type": "act",
                "payload": {
                    "tool_name": "weather.current",
                    "input": "{}",
                    "scope": scope
                }
            }))
            .is_err(),
            "缺 notification_policy 的意图必须读不出来"
        );
        // `speak` 的 medium 同样没有缺省。**从一条完整载荷里拿掉字段**来钉，不手写
        // 载荷——手写的话别的字段本来就不合法，测试会因为别的原因失败，就咬不住了。
        let complete = serde_json::to_value(CognitiveIntent::reply(
            ConversationId::new(),
            MessageContent::text("在吗"),
        ))
        .expect("serialize intent");
        let mut without_medium = complete.clone();
        without_medium["payload"]
            .as_object_mut()
            .expect("intent payload")
            .remove("medium");
        assert!(
            serde_json::from_value::<CognitiveIntent>(without_medium).is_err(),
            "缺 medium 的表达意图必须读不出来"
        );
        let decoded: CognitiveIntent = serde_json::from_value(serde_json::json!({
            "type": "act",
            "payload": {
                "tool_name": "weather.current",
                "input": "{}",
                "scope": scope,
                "notification_policy": "final"
            }
        }))
        .expect("字段齐全的意图该能读");
        assert_eq!(
            decoded.tool_notification_policy(),
            Some(ToolNotificationPolicy::Final)
        );
    }
}
