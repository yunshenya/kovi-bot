use crate::identity::ConversationKind;
use crate::perception::event::{EventPriority, WorldEvent, WorldEventKind};
use crate::perception::interpretation::SpeechAct;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionDisposition {
    Ignore,
    ObserveOnly,
    Attend,
    MustHandle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionReason {
    DirectConversation,
    AddressedToAgent,
    ReplyToAgent,
    StopRequested,
    ExplicitRequest,
    /// 对方在**纠正她**：指出她说错了、记错了、做错了。
    ///
    /// 它比"点名"更强一档：纠正是一句必须被处理的话，放过去就等于让她带着错的
    /// 说法继续往下走。判据来自解释后事件（[`crate::SpeechAct::Correction`]），
    /// 不是来自散装标记——那是言语行为，不是一个布尔能表达的。
    ///
    /// **当前状态：Core 这一侧读它，但还没有写它的人。** 契约与判定都已接好，
    /// 缺的是宿主那次会话理解把 `correction` 报上来（见 `SpeechAct` 的文档）。
    /// 与 `MessageReceivedEvent::stop_requested` 是同一类状态：一套接好线、
    /// 只缺生产者的能力。**不要**因为线上暂时不会触发就删掉这一支。
    Correction,
    /// 对方在**承诺**：答应自己会做什么。
    ///
    /// 它是"要她等"的那一类，不是"要她做"的那一类，所以只抬到 `Attend`：
    /// 值得记、值得在之后的预期对账里用上，但不必当场花一轮。
    ///
    /// **当前状态与 [`AttentionReason::Correction`] 相同**：Core 这一侧读它，
    /// 生产端（会话理解报 `promise`）还没接。
    Promise,
    ReliableTask,
    ProspectiveMemory,
    CriticalEvent,
    RelevantEvent,
    BackgroundObservation,
    Maintenance,
    /// 这一档是宿主为它的种类声明的，不是 Core 认出来的（台账 §1.3）。
    ///
    /// 单列一个 reason 是为了让日志与诊断分得清"Core 判的"与"宿主声明的"：
    /// 一条宿主事件按 MustHandle 处理时，读日志的人要知道那是谁的判断。
    HostDeclared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionResult {
    pub disposition: AttentionDisposition,
    pub reason: AttentionReason,
    pub salience: u8,
}

impl AttentionResult {
    /// Whether this observation is important enough to spend a planner turn.
    /// Ignore and observe-only events still update bounded working state, but
    /// are intentionally handled entirely by the Rust runtime.
    #[must_use]
    pub const fn should_invoke_planner(self) -> bool {
        matches!(
            self.disposition,
            AttentionDisposition::Attend | AttentionDisposition::MustHandle
        )
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AttentionSystem;

impl AttentionSystem {
    #[must_use]
    pub fn evaluate(&self, event: &WorldEvent) -> AttentionResult {
        if event.priority() == EventPriority::Critical {
            return must_handle(AttentionReason::CriticalEvent);
        }

        match event.kind() {
            WorldEventKind::MessageReceived(message) => {
                // **主链上"解释结果"那一格的唯一读法。** 宿主挂了解释结果就用它，
                // 没挂就按散装标记退回推导（`WorldEvent::interpreted`）——两者都从
                // 这里进来，所以注意力不必分别认识五个布尔与六种言语行为。
                //
                // 先读标记、再读言语行为，是有意的顺序：标记是宿主**当场**判的，
                // 言语行为可能来自之后那次会话理解；同一条消息两者不一致时，
                // 按更具体的那一个（标记）走。
                let interpreted = event.interpreted().unwrap_or_default();
                if message.conversation_kind == ConversationKind::Direct {
                    must_handle(AttentionReason::DirectConversation)
                } else if message.stop_requested || interpreted.speech_act == SpeechAct::Refusal {
                    must_handle(AttentionReason::StopRequested)
                } else if message.replies_to_agent {
                    must_handle(AttentionReason::ReplyToAgent)
                } else if message.addressed_to_agent || interpreted.target.is_agent() {
                    must_handle(AttentionReason::AddressedToAgent)
                } else if message.explicit_request || interpreted.speech_act == SpeechAct::Request {
                    must_handle(AttentionReason::ExplicitRequest)
                } else if interpreted.speech_act == SpeechAct::Correction {
                    must_handle(AttentionReason::Correction)
                } else if interpreted.speech_act == SpeechAct::Promise {
                    AttentionResult {
                        disposition: AttentionDisposition::Attend,
                        reason: AttentionReason::Promise,
                        salience: 65,
                    }
                } else if event.priority() == EventPriority::High {
                    AttentionResult {
                        disposition: AttentionDisposition::Attend,
                        reason: AttentionReason::RelevantEvent,
                        salience: 70,
                    }
                } else {
                    AttentionResult {
                        disposition: AttentionDisposition::ObserveOnly,
                        reason: AttentionReason::BackgroundObservation,
                        salience: 20,
                    }
                }
            }
            WorldEventKind::InteractionCuesObserved(_) => AttentionResult {
                disposition: AttentionDisposition::Attend,
                reason: AttentionReason::RelevantEvent,
                salience: 60,
            },
            // **晚到的解释结果**：与 cues 一样是观察型事件（运行时不为它买模型轮），
            // 所以这一档是**记录**而不是开销。档位按言语行为给：
            // "纠正"是一条必须被处理的话，"承诺"是要她等，"请求/拒绝"本来就是要回应的；
            // 陈述与未知只补齐上下文，不该在诊断面上冒充一次值得处理的事。
            WorldEventKind::MessageInterpreted(interpreted) => {
                match interpreted.interpretation.speech_act {
                    SpeechAct::Correction => must_handle(AttentionReason::Correction),
                    SpeechAct::Refusal => must_handle(AttentionReason::StopRequested),
                    SpeechAct::Request => must_handle(AttentionReason::ExplicitRequest),
                    SpeechAct::Promise => AttentionResult {
                        disposition: AttentionDisposition::Attend,
                        reason: AttentionReason::Promise,
                        salience: 65,
                    },
                    SpeechAct::Statement | SpeechAct::Unknown => AttentionResult {
                        disposition: AttentionDisposition::ObserveOnly,
                        reason: AttentionReason::BackgroundObservation,
                        salience: 20,
                    },
                }
            }
            WorldEventKind::ToolCompleted(_)
            | WorldEventKind::ToolFailed(_)
            | WorldEventKind::ReminderDue(_)
            | WorldEventKind::GoalCompleted(_) => must_handle(AttentionReason::ReliableTask),
            WorldEventKind::ProspectiveMemoryDue(_) => AttentionResult {
                disposition: AttentionDisposition::Attend,
                reason: AttentionReason::ProspectiveMemory,
                salience: 80,
            },
            WorldEventKind::AutonomousConversationTick(_) => AttentionResult {
                disposition: AttentionDisposition::Attend,
                reason: AttentionReason::RelevantEvent,
                salience: 55,
            },
            WorldEventKind::MaintenanceTick => AttentionResult {
                disposition: AttentionDisposition::Ignore,
                reason: AttentionReason::Maintenance,
                salience: 0,
            },
            WorldEventKind::IdleTick => AttentionResult {
                disposition: AttentionDisposition::ObserveOnly,
                reason: AttentionReason::BackgroundObservation,
                salience: 10,
            },
            // **知觉的分类点：宿主声明的种类，按声明的属性处理。**
            //
            // Core 不认识 `kind` 里的那个名字，也不需要认识——它只读宿主声明的
            // 注意力档，和输出侧"这个工具能走多远"读 `effect` 是同一件事
            // （台账 §1.3）。加一个新的知觉种类因此不需要动 Core 一行。
            WorldEventKind::HostDeclared(host) => AttentionResult {
                disposition: host.attention(),
                reason: AttentionReason::HostDeclared,
                salience: host_attention_salience(host.attention()),
            },
            // 剩下这几个都是**记录性**事件：她自己动作的回执、别人的动静、
            // 宿主生命周期。它们只在"这件事被标成高优先级"时才值得花一轮。
            //
            // 这些分支**故意逐个写出来、不留 `_` 兜底**：新增一个 Core 认识的
            // 事件种类时编译器会在这里拦住，逼着人当场判一遍"它该占多少注意力、
            // 要不要花一轮"（台账 §1.2.1 的两半机制，知觉侧的那一半）。留兜底
            // 看着省事，但兜到哪一边都是错的：兜到"忽略"会让一个该处理的事件
            // 悄悄消失；兜到"关注"会让每一类新事件都多跑一轮模型。
            WorldEventKind::MessageSent(_)
            | WorldEventKind::MessageCollisionDetected(_)
            | WorldEventKind::GoalUpdated(_)
            | WorldEventKind::ActionSucceeded(_)
            | WorldEventKind::ActionFailed(_)
            | WorldEventKind::ActionRejected(_)
            | WorldEventKind::HostStarted
            | WorldEventKind::HostStopping => background(event),
        }
    }
}

/// 宿主声明的注意力档 → 显著性分值。
///
/// 分值只服务排序与诊断，档位本身才决定要不要花一轮（`should_invoke_planner`）。
/// 它按档位取固定值，不额外读 `EventPriority`：声明了哪一档就是哪一档。
const fn host_attention_salience(attention: AttentionDisposition) -> u8 {
    match attention {
        AttentionDisposition::Ignore => 0,
        AttentionDisposition::ObserveOnly => 20,
        AttentionDisposition::Attend => 70,
        AttentionDisposition::MustHandle => 100,
    }
}

/// 记录性事件的默认档：高优先级才关注，否则只观察。
fn background(event: &WorldEvent) -> AttentionResult {
    if event.priority() == EventPriority::High {
        AttentionResult {
            disposition: AttentionDisposition::Attend,
            reason: AttentionReason::RelevantEvent,
            salience: 70,
        }
    } else {
        AttentionResult {
            disposition: AttentionDisposition::ObserveOnly,
            reason: AttentionReason::BackgroundObservation,
            salience: 30,
        }
    }
}

const fn must_handle(reason: AttentionReason) -> AttentionResult {
    AttentionResult {
        disposition: AttentionDisposition::MustHandle,
        reason,
        salience: 100,
    }
}

#[cfg(test)]
mod tests {
    use super::{AttentionDisposition, AttentionReason, AttentionSystem};
    use crate::executive::plan::InteractionCues;
    use crate::identity::{ConversationId, ConversationKind, MessageId, PersonId};
    use crate::perception::event::{
        AutonomousConversationTickEvent, EventPriority, EventScope, InteractionCuesObservedEvent,
        MessageContent, MessageInterpretedEvent, MessageReceivedEvent, ProspectiveMemoryEvent,
        ReminderDueEvent, ToolCompletedEvent, ToolFailedEvent, WorldEvent, WorldEventKind,
    };
    use crate::perception::interpretation::{
        InterpretationEvidence, InterpretationTarget, InterpretedMessage, SpeechAct,
    };
    use chrono::Utc;

    fn message(kind: ConversationKind, addressed: bool, replied: bool) -> WorldEvent {
        WorldEvent::message_received(
            EventPriority::Normal,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id: ConversationId::new(),
                sender: PersonId::new(),
                content: MessageContent::text("hello"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: kind,
                addressed_to_agent: addressed,
                replies_to_agent: replied,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        )
    }

    /// 穷举两档会话形态 × 五个散装布尔的全部组合。
    fn boolean_sweep() -> Vec<(ConversationKind, bool, bool, bool, bool, bool)> {
        let mut cases = Vec::new();
        for kind in [ConversationKind::Direct, ConversationKind::Group] {
            for addressed in [false, true] {
                for replied in [false, true] {
                    for continuation in [false, true] {
                        for stop in [false, true] {
                            for request in [false, true] {
                                cases.push((kind, addressed, replied, continuation, stop, request));
                            }
                        }
                    }
                }
            }
        }
        cases
    }

    fn sweep_message(
        case: (ConversationKind, bool, bool, bool, bool, bool),
    ) -> MessageReceivedEvent {
        let (kind, addressed, replied, continuation, stop, request) = case;
        MessageReceivedEvent {
            message_id: MessageId::new(),
            conversation_id: ConversationId::new(),
            sender: PersonId::new(),
            content: MessageContent::text("hello"),
            reply_to: None,
            timestamp: Utc::now(),
            conversation_kind: kind,
            addressed_to_agent: addressed,
            replies_to_agent: replied,
            continuation_to_agent: continuation,
            stop_requested: stop,
            explicit_request: request,
            visible_reply_allowed: true,
        }
    }

    /// 宿主按**规则**交过来的解释结果，形状与 `plugins/model` 的
    /// `inbound_interpretation` 相同：它只报规则认得出的那两类，其余填 `Unknown`。
    fn host_rule_reading(message: &MessageReceivedEvent) -> InterpretedMessage {
        let (speech_act, confidence) = if message.stop_requested {
            (SpeechAct::Refusal, 1.0)
        } else if message.explicit_request {
            (SpeechAct::Request, 1.0)
        } else {
            (SpeechAct::Unknown, 0.0)
        };
        let target = if message.addressed_to_agent || message.replies_to_agent {
            InterpretationTarget::Agent
        } else if message.continuation_to_agent {
            InterpretationTarget::Conversation(message.conversation_id)
        } else {
            InterpretationTarget::Unspecified
        };
        InterpretedMessage::new(
            speech_act,
            target,
            InterpretationEvidence::HostRule,
            confidence,
        )
    }

    /// **迁移的安全网：把解释结果接上注意力，判定必须逐位不变。**
    ///
    /// 宿主交过来的规则读法与"没交、Core 按标记退回推导"是同一件事的两种说法；
    /// 两者只要有一处不一致，这个穷举就会红。它同时钉住了改造前那份行为的等价性：
    /// 旧实现只读五个布尔，所以任何一格组合的判定都必须与那时相同——
    /// 换句话说，这条测试红了就说明这次接线**改变了门控**，那要单独决策，不能混进来。
    #[test]
    fn a_host_rule_reading_never_changes_the_attention_a_message_gets() {
        let attention = AttentionSystem;
        for case in boolean_sweep() {
            let message = sweep_message(case);
            let without = attention.evaluate(&WorldEvent::message_received(
                EventPriority::Normal,
                message.clone(),
            ));
            let with = attention.evaluate(
                &WorldEvent::message_received(EventPriority::Normal, message.clone())
                    .with_interpretation(host_rule_reading(&message)),
            );
            assert_eq!(without, with, "挂了宿主规则读法之后判定变了：{case:?}");
            // 退回推导与宿主规则读法也必须是同一个答案：两者差一格，就说明
            // "Core 自己推"与"宿主报"这两条路会给出不同的门控。
            assert_eq!(
                InterpretedMessage::from_legacy_markers(&message).speech_act,
                host_rule_reading(&message).speech_act,
                "同一条消息，Core 退回推导与宿主规则读法认出的言语行为必须一样：{case:?}"
            );
        }
    }

    /// 言语行为能表达散装布尔表达不了的东西：**纠正**与**承诺**。
    ///
    /// 这两格不是"更严格的点名"：纠正是一句必须被处理的话（否则她会带着错的
    /// 说法继续往下走），承诺是"要她等"而不是"要她做"，所以只抬到 `Attend`，
    /// 不当场花一轮。
    #[test]
    fn a_declared_speech_act_can_raise_attention_beyond_the_booleans() {
        let attention = AttentionSystem;
        let base = sweep_message((ConversationKind::Group, false, false, false, false, false));
        assert_eq!(
            attention
                .evaluate(&WorldEvent::message_received(
                    EventPriority::Normal,
                    base.clone()
                ))
                .disposition,
            AttentionDisposition::ObserveOnly,
            "前提：没有任何标记的群消息只被观察"
        );

        for (speech_act, disposition, reason) in [
            (
                SpeechAct::Correction,
                AttentionDisposition::MustHandle,
                AttentionReason::Correction,
            ),
            (
                SpeechAct::Promise,
                AttentionDisposition::Attend,
                AttentionReason::Promise,
            ),
        ] {
            let interpreted = InterpretedMessage::new(
                speech_act,
                InterpretationTarget::Unspecified,
                InterpretationEvidence::HostModel,
                0.9,
            );
            let result = attention.evaluate(
                &WorldEvent::message_received(EventPriority::Normal, base.clone())
                    .with_interpretation(interpreted),
            );
            assert_eq!(result.disposition, disposition, "{speech_act:?}");
            assert_eq!(result.reason, reason, "{speech_act:?}");
        }
    }

    /// 讲话人**不是一个布尔能表达的**那一格：`target` 指认对象时才抬档，
    /// 而"冲着整个会话"的公共发言不抬——否则群里每句话都会买一轮模型。
    #[test]
    fn a_targeted_interpretation_raises_attention_but_a_public_one_does_not() {
        let attention = AttentionSystem;
        let base = sweep_message((ConversationKind::Group, false, false, false, false, false));

        let public_statement = InterpretedMessage::new(
            SpeechAct::Statement,
            InterpretationTarget::Conversation(base.conversation_id),
            InterpretationEvidence::HostModel,
            0.9,
        );
        assert_eq!(
            attention
                .evaluate(
                    &WorldEvent::message_received(EventPriority::Normal, base.clone())
                        .with_interpretation(public_statement)
                )
                .disposition,
            AttentionDisposition::ObserveOnly
        );

        let pointed_at_her = InterpretedMessage::new(
            SpeechAct::Statement,
            InterpretationTarget::Person(PersonId::new()),
            InterpretationEvidence::HostModel,
            0.9,
        );
        assert_eq!(
            attention
                .evaluate(
                    &WorldEvent::message_received(EventPriority::Normal, base.clone())
                        .with_interpretation(pointed_at_her)
                )
                .disposition,
            AttentionDisposition::ObserveOnly,
            "指认第三方不是指认她"
        );

        // 正向判据：没有任何标记，但解释结果**指名道姓冲她来**——这一格必须抬档，
        // 否则 `target` 就是只写不读的装饰。
        let at_her = InterpretedMessage::new(
            SpeechAct::Statement,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            0.9,
        );
        let raised = attention.evaluate(
            &WorldEvent::message_received(EventPriority::Normal, base.clone())
                .with_interpretation(at_her),
        );
        assert_eq!(raised.disposition, AttentionDisposition::MustHandle);
        assert_eq!(raised.reason, AttentionReason::AddressedToAgent);
    }

    /// 晚到的解释结果**按言语行为定档**：纠正 / 拒绝 / 请求是该处理的，
    /// 承诺只到 `Attend`（要她等，不是要她做），陈述与未知只补齐上下文。
    ///
    /// 这一档同时是**记录**而不是开销：运行时对这条事件走
    /// `observed_without_planning`（与 cues 同一档），所以档位高低不买模型轮。
    #[test]
    fn a_late_interpretation_is_graded_by_its_speech_act() {
        let attention = AttentionSystem;
        for (speech_act, disposition, reason) in [
            (
                SpeechAct::Correction,
                AttentionDisposition::MustHandle,
                AttentionReason::Correction,
            ),
            (
                SpeechAct::Refusal,
                AttentionDisposition::MustHandle,
                AttentionReason::StopRequested,
            ),
            (
                SpeechAct::Request,
                AttentionDisposition::MustHandle,
                AttentionReason::ExplicitRequest,
            ),
            (
                SpeechAct::Promise,
                AttentionDisposition::Attend,
                AttentionReason::Promise,
            ),
            (
                SpeechAct::Statement,
                AttentionDisposition::ObserveOnly,
                AttentionReason::BackgroundObservation,
            ),
            (
                SpeechAct::Unknown,
                AttentionDisposition::ObserveOnly,
                AttentionReason::BackgroundObservation,
            ),
        ] {
            let person_id = PersonId::new();
            let interpretation = InterpretedMessage::new(
                speech_act,
                InterpretationTarget::Unspecified,
                InterpretationEvidence::HostModel,
                0.9,
            );
            let event = WorldEvent::new(
                Utc::now(),
                EventScope::Person { person_id },
                EventPriority::Normal,
                WorldEventKind::MessageInterpreted(MessageInterpretedEvent::new(
                    person_id,
                    None,
                    None,
                    interpretation,
                )),
            );
            let result = attention.evaluate(&event);
            assert_eq!(result.disposition, disposition, "{speech_act:?}");
            assert_eq!(result.reason, reason, "{speech_act:?}");
        }
    }

    #[test]
    fn direct_and_addressed_messages_must_be_handled() {
        let attention = AttentionSystem;
        let direct = attention.evaluate(&message(ConversationKind::Direct, false, false));
        let addressed = attention.evaluate(&message(ConversationKind::Group, true, false));
        let replied = attention.evaluate(&message(ConversationKind::Group, false, true));

        assert_eq!(direct.disposition, AttentionDisposition::MustHandle);
        assert_eq!(direct.reason, AttentionReason::DirectConversation);
        assert_eq!(addressed.disposition, AttentionDisposition::MustHandle);
        assert_eq!(replied.disposition, AttentionDisposition::MustHandle);
    }

    #[test]
    fn ordinary_group_message_is_observation_only() {
        let result = AttentionSystem.evaluate(&message(ConversationKind::Group, false, false));

        assert_eq!(result.disposition, AttentionDisposition::ObserveOnly);
        assert_eq!(result.reason, AttentionReason::BackgroundObservation);
        assert!(!result.should_invoke_planner());
    }

    #[test]
    fn semantic_cue_events_are_attended() {
        let person_id = PersonId::new();
        let observed = InteractionCuesObservedEvent::new(
            person_id,
            InteractionCues {
                sentiment_confidence: 0.8,
                ..InteractionCues::default()
            },
        )
        .expect("bounded cues");
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Person { person_id },
            EventPriority::Normal,
            WorldEventKind::InteractionCuesObserved(observed),
        );

        let result = AttentionSystem.evaluate(&event);
        assert_eq!(result.disposition, AttentionDisposition::Attend);
        assert_eq!(result.reason, AttentionReason::RelevantEvent);
        assert!(result.should_invoke_planner());
    }

    #[test]
    fn high_priority_group_message_is_attended_without_becoming_mandatory() {
        let message = match message(ConversationKind::Group, false, false)
            .kind()
            .clone()
        {
            WorldEventKind::MessageReceived(message) => message,
            _ => unreachable!("helper always creates a received message"),
        };
        let result =
            AttentionSystem.evaluate(&WorldEvent::message_received(EventPriority::High, message));

        assert_eq!(result.disposition, AttentionDisposition::Attend);
        assert_eq!(result.reason, AttentionReason::RelevantEvent);
        assert!(result.should_invoke_planner());
    }

    #[test]
    fn stop_requests_and_reliable_tasks_must_be_handled() {
        let stop = match message(ConversationKind::Group, false, false)
            .kind()
            .clone()
        {
            WorldEventKind::MessageReceived(mut message) => {
                message.stop_requested = true;
                WorldEvent::message_received(EventPriority::Normal, message)
            }
            _ => unreachable!("helper always creates a received message"),
        };
        let reminder = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::ReminderDue(ReminderDueEvent {
                reference: "reminder".to_string(),
            }),
        );

        assert_eq!(
            AttentionSystem.evaluate(&stop).disposition,
            AttentionDisposition::MustHandle
        );
        assert_eq!(
            AttentionSystem.evaluate(&reminder).disposition,
            AttentionDisposition::MustHandle
        );
    }

    #[test]
    fn normal_priority_tool_results_are_must_handle() {
        let completed = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::ToolCompleted(ToolCompletedEvent {
                operation: "weather.lookup".to_owned(),
                output: String::new(),
                requires_follow_up: false,
            }),
        );
        let failed = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::ToolFailed(ToolFailedEvent {
                operation: "weather.lookup".to_owned(),
                error_category: "upstream_timeout".to_owned(),
                detail: String::new(),
                requires_follow_up: false,
            }),
        );

        for event in [&completed, &failed] {
            let result = AttentionSystem.evaluate(event);
            assert_eq!(result.disposition, AttentionDisposition::MustHandle);
            assert_eq!(result.reason, AttentionReason::ReliableTask);
            assert!(result.should_invoke_planner());
        }
    }

    #[test]
    fn prospective_memory_is_attended_without_implying_delivery() {
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::High,
            WorldEventKind::ProspectiveMemoryDue(ProspectiveMemoryEvent {
                open_loop_id: crate::OpenLoopId::new(),
            }),
        );
        let result = AttentionSystem.evaluate(&event);
        assert_eq!(result.disposition, AttentionDisposition::Attend);
        assert_eq!(result.reason, AttentionReason::ProspectiveMemory);
    }

    #[test]
    fn autonomous_conversation_ticks_invoke_the_planner() {
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation {
                conversation_id: ConversationId::new(),
            },
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(AutonomousConversationTickEvent::default()),
        );

        let result = AttentionSystem.evaluate(&event);
        assert_eq!(result.disposition, AttentionDisposition::Attend);
        assert_eq!(result.reason, AttentionReason::RelevantEvent);
        assert!(result.should_invoke_planner());
    }

    /// 台账 §1.3 / §8：**加一个新的知觉种类，Core 改动 0 处。**
    ///
    /// 这条测试本身就是那个度量：两种 Core 从来没听说过的种类，各自只带一条
    /// 声明，注意力档与"要不要花一轮"就完全按声明走。基线是 `CallEnded` 那次的
    /// 6–8 处（`WorldEventKind` + `EventType` + 映射 + 注意力档 + 默认决心 +
    /// 路由 + 提示词 + 落盘取值）——这里一处都没有。它后来也搬到了这条通道上：
    /// 现在 Core 里既没有那个变体，也没有那个结局枚举。
    #[test]
    fn a_new_perception_kind_costs_core_nothing() {
        let conversation_id = ConversationId::new();
        let host_event = |kind: &str, attention| {
            WorldEvent::new(
                Utc::now(),
                EventScope::Conversation { conversation_id },
                EventPriority::Normal,
                WorldEventKind::HostDeclared(
                    crate::HostDeclaredEvent::new(kind, attention, "宿主自己写的摘要")
                        .expect("valid host event"),
                ),
            )
        };

        // 一档一档来：声明了哪一档就是哪一档，与事件优先级无关。
        for (attention, expected_planner) in [
            (AttentionDisposition::Ignore, false),
            (AttentionDisposition::ObserveOnly, false),
            (AttentionDisposition::Attend, true),
            (AttentionDisposition::MustHandle, true),
        ] {
            let result = AttentionSystem.evaluate(&host_event("build.failed", attention));
            assert_eq!(
                result.disposition, attention,
                "声明的档位必须原样生效（{attention:?}）"
            );
            assert_eq!(result.reason, AttentionReason::HostDeclared);
            assert_eq!(
                result.should_invoke_planner(),
                expected_planner,
                "要不要花一轮只看档位（{attention:?}）"
            );
        }

        // 两个不同的种类共用同一个 `EventType`，但各自按自己的声明被对待。
        let loud =
            AttentionSystem.evaluate(&host_event("sensor.tripped", AttentionDisposition::Attend));
        let quiet =
            AttentionSystem.evaluate(&host_event("heartbeat", AttentionDisposition::Ignore));
        assert!(loud.should_invoke_planner());
        assert!(!quiet.should_invoke_planner());
        assert_eq!(
            host_event("sensor.tripped", AttentionDisposition::Attend)
                .kind()
                .event_type(),
            crate::EventType::HostDeclared
        );
    }

    /// 优先级仍然是"必须处理"这条硬判据：宿主声明不能把它降下来。
    #[test]
    fn critical_priority_still_overrides_a_quiet_declaration() {
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation {
                conversation_id: ConversationId::new(),
            },
            EventPriority::Critical,
            WorldEventKind::HostDeclared(
                crate::HostDeclaredEvent::new(
                    "heartbeat",
                    AttentionDisposition::Ignore,
                    "看起来无关紧要",
                )
                .expect("valid host event"),
            ),
        );
        let result = AttentionSystem.evaluate(&event);
        assert_eq!(result.disposition, AttentionDisposition::MustHandle);
        assert_eq!(result.reason, AttentionReason::CriticalEvent);
    }

    /// 记录性事件（她自己的回执、宿主生命周期）仍然按优先级走。
    ///
    /// 这条守的是"把兜底拆成显式分支"这件事本身：逐类写出来之后，行为必须与
    /// 原来那条 `_ if priority == High` 完全一致。
    #[test]
    fn background_kinds_still_follow_priority() {
        for kind in [
            WorldEventKind::MessageSent(crate::MessageSentEvent {
                message_id: crate::MessageId::new(),
                conversation_id: ConversationId::new(),
                timestamp: Utc::now(),
                content: None,
            }),
            WorldEventKind::HostStarted,
            WorldEventKind::HostStopping,
            WorldEventKind::ActionFailed(crate::ActionFailedEvent {
                idempotency_key: "k".to_owned(),
                error_category: "transport".to_owned(),
            }),
        ] {
            for (priority, expected) in [
                (EventPriority::Normal, AttentionDisposition::ObserveOnly),
                (EventPriority::High, AttentionDisposition::Attend),
            ] {
                let event = WorldEvent::new(Utc::now(), EventScope::Global, priority, kind.clone());
                assert_eq!(
                    AttentionSystem.evaluate(&event).disposition,
                    expected,
                    "{kind:?} @ {priority:?}"
                );
            }
        }
    }
}
