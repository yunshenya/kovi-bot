use crate::event::{EventPriority, WorldEvent, WorldEventKind};
use crate::identity::ConversationKind;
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
                if message.conversation_kind == ConversationKind::Direct {
                    must_handle(AttentionReason::DirectConversation)
                } else if message.stop_requested {
                    must_handle(AttentionReason::StopRequested)
                } else if message.replies_to_agent {
                    must_handle(AttentionReason::ReplyToAgent)
                } else if message.addressed_to_agent {
                    must_handle(AttentionReason::AddressedToAgent)
                } else if message.explicit_request {
                    must_handle(AttentionReason::ExplicitRequest)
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
            WorldEventKind::ToolCompleted(_)
            | WorldEventKind::ToolFailed(_)
            | WorldEventKind::ReminderDue(_)
            | WorldEventKind::GoalCompleted(_) => must_handle(AttentionReason::ReliableTask),
            WorldEventKind::ProspectiveMemoryDue(_) => AttentionResult {
                disposition: AttentionDisposition::Attend,
                reason: AttentionReason::ProspectiveMemory,
                salience: 80,
            },
            // 通话结束。只有一种情况需要她**做点什么**：她自己拨出去、对方没接——
            // 那时正确的收尾往往是改发一条消息。别人打来的电话结束了、或者话已经
            // 通过，记下来就够了，不该为它花一次规划（她刚说完话，没什么可补的）。
            // 这里必须是 `ObserveOnly` 而不是 `Attend`：`should_invoke_planner` 对
            // `Attend` 也返回真，用它会让她在**每一通电话之后**都多跑一轮模型。
            // `ObserveOnly` 仍然把事件记进有界工作状态（"刚打过"她记得住），
            // 只是不为它花钱规划。
            WorldEventKind::CallEnded(call) => {
                if call.initiated_by_self && call.outcome == crate::CallOutcome::Unanswered {
                    must_handle(AttentionReason::ReliableTask)
                } else {
                    AttentionResult {
                        disposition: AttentionDisposition::ObserveOnly,
                        reason: AttentionReason::RelevantEvent,
                        salience: 40,
                    }
                }
            }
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
    use crate::event::{
        AutonomousConversationTickEvent, CallEndedEvent, CallOutcome, EventPriority, EventScope,
        InteractionCuesObservedEvent, MessageContent, MessageReceivedEvent, ProspectiveMemoryEvent,
        ReminderDueEvent, ToolCompletedEvent, ToolFailedEvent, WorldEvent, WorldEventKind,
    };
    use crate::identity::{ConversationId, ConversationKind, MessageId, PersonId};
    use crate::planner::InteractionCues;
    use chrono::Utc;

    fn call_ended(initiated_by_self: bool, outcome: CallOutcome) -> WorldEvent {
        let peer = PersonId::new();
        WorldEvent::new(
            Utc::now(),
            EventScope::Person { person_id: peer },
            EventPriority::Normal,
            WorldEventKind::CallEnded(CallEndedEvent {
                peer,
                initiated_by_self,
                outcome,
                duration_secs: 30,
            }),
        )
    }

    /// 只有"自己拨出去、没接通"这一种通话结局值得花一轮规划。
    ///
    /// 判据错了的代价很具体：如果所有通话结束都 MustHandle，她会在**每通电话之后**
    /// 都多跑一次模型（刚说完话，没什么可补的），白花钱且容易生成废话；反过来如果
    /// 一律不处理，外呼没人接就没有任何收尾，那通电话等于白打。
    #[test]
    fn only_an_unanswered_self_initiated_call_requires_action() {
        let system = AttentionSystem;

        let follow_up = system.evaluate(&call_ended(true, CallOutcome::Unanswered));
        assert!(follow_up.should_invoke_planner());
        assert_eq!(follow_up.disposition, AttentionDisposition::MustHandle);

        for quiet in [
            call_ended(true, CallOutcome::Completed),
            call_ended(false, CallOutcome::Completed),
            call_ended(false, CallOutcome::Unanswered),
            call_ended(false, CallOutcome::Refused),
        ] {
            let result = system.evaluate(&quiet);
            assert!(
                !result.should_invoke_planner(),
                "这种通话结局不该占用一次规划：{:?}",
                quiet.kind()
            );
        }
    }

    /// 结局的取值要稳定：它进日志、进事件载荷，改名等于改口径。
    #[test]
    fn call_outcomes_have_stable_names() {
        for (outcome, name) in [
            (CallOutcome::Completed, "completed"),
            (CallOutcome::Unanswered, "unanswered"),
            (CallOutcome::Refused, "refused"),
        ] {
            assert_eq!(outcome.as_str(), name);
            let encoded = serde_json::to_string(&outcome).expect("serialize outcome");
            assert_eq!(encoded, format!("\"{name}\""));
        }
    }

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
    /// 路由 + 提示词 + 落盘取值）——这里一处都没有。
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
