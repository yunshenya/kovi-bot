//! 状态转换（state transition）：一个回合里"状态能改成什么"的判据入口。
//!
//! v2 把状态写入收敛成一条通道——所有状态变化都经过 `StateChange` / `StateReducer`。
//! 这个模块是那条通道的**判据半边**：每一轮，规划器提出的每一条
//! [`StateUpdateProposal`] 都要先过 [`StateWriteScope::validate`]，判它写的是不是
//! **这一轮看得见的东西**；过了才轮到 runtime 落库（那边才有 Core services 与端口）。
//!
//! # 为什么这份判据要独立成一层
//!
//! 它是越界防线，而越界是**静默**的：一条状态更新写错人、写错会话，没有编译错误、
//! 没有测试红，只是别人的情绪被改了、别的群的话题被换了。所以这里刻意保留 runtime
//! 原有的两半机制——每个变体先是"带判据"的那一条，再跟一条"这个变体不需要额外判据"；
//! **不留 `_` 兜底**。于是新增一个状态更新变体时编译器会在这里拦住，逼着人当场判一遍
//! "它能写到谁的头上"（同一个分类点上的两半机制也用在动作轴上）。兜底看着省事，
//! 但兜到"放行"意味着一个没人审过的更新可以越界写别人的状态。
//!
//! # 与 `StateChange` 的分工
//!
//! [`StateUpdateProposal`] 是**意图**（模型/规划器提的，跨宿主边界序列化，所以它必须
//! 可序列化、且不知道"改成什么值之前是什么"）；`StateChange` 是**记录**（一次原子迁移
//! 的前后对照，供诊断面观察，`Copy` 且不序列化）。两者是同一件事的两端，不该并成一个
//! 枚举：意图里没有"之前是什么"，记录里也不该有"我打算"。它们统一在这个模块的入口上
//! ——**提案进、记录出**，中间只有一个 reducer。

use crate::{
    ActionScope, EventScope, OpenLoopId, Owner, PersonId, PlannerInput, StateUpdateProposal,
    WorldEvent,
};

/// 这一轮允许写谁的状态。
///
/// 它是**这一轮水合进来的那份真实状态**的视图：规划器只能改这一轮看得见的东西，
/// 否则一条靠后的坏提案会让前面的更新已经落库、后面的却越界——既不是原子的，
/// 也越过了会话/人的边界。
#[derive(Debug, Clone, Copy)]
pub struct StateWriteScope<'a> {
    input: &'a PlannerInput,
}

/// 一条状态更新越界了：哪个变体、为什么。
///
/// 只带静态文案：判据本身不构造字符串，调用方（runtime）负责把它包成自己的错误类型
/// 并补上"失败前已经写进去几条"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateUpdateViolation {
    /// 变体名（写进错误里的 `kind`）。
    pub kind: &'static str,
    /// 为什么不行。
    pub message: &'static str,
}

impl StateUpdateViolation {
    const fn new(kind: &'static str, message: &'static str) -> Self {
        Self { kind, message }
    }
}

impl<'a> StateWriteScope<'a> {
    /// 取这一轮的作用域视图。
    #[must_use]
    pub const fn for_turn(input: &'a PlannerInput) -> Self {
        Self { input }
    }

    /// 这一轮的事件属于谁（没有就是 `None`）。
    fn person_id(&self) -> Option<PersonId> {
        let event = &self.input.event;
        event_person_id(event).or_else(|| match event.scope() {
            EventScope::Person { person_id } => Some(person_id),
            _ => None,
        })
    }

    /// 判一条更新写的是不是这一轮看得见的东西。
    ///
    /// 顺序即语义：先把"必须有人/必须同一个人"的变体判掉，再判"必须在这一轮水合范围内"
    /// 的变体（未结之事、目标、承诺），最后是那些只影响她自己的变体。
    pub fn validate(&self, update: &StateUpdateProposal) -> Result<(), StateUpdateViolation> {
        let event = &self.input.event;
        let person_id = self.person_id();
        match update {
            StateUpdateProposal::Affect(_) if person_id.is_none() => {
                return Err(StateUpdateViolation::new(
                    "affect",
                    "the event has no person identity",
                ));
            }
            StateUpdateProposal::Affect(_) => {}
            StateUpdateProposal::Relation(relation) if person_id != Some(relation.person_id) => {
                return Err(StateUpdateViolation::new(
                    "relation",
                    "the update targets a person outside this turn",
                ));
            }
            StateUpdateProposal::Relation(_) => {}
            StateUpdateProposal::SetTopic {
                conversation_id, ..
            } if event.scope().conversation_id() != Some(*conversation_id) => {
                return Err(StateUpdateViolation::new(
                    "set_topic",
                    "the update targets a conversation outside this turn",
                ));
            }
            StateUpdateProposal::SetTopic { .. } => {}
            StateUpdateProposal::ConversationDirective {
                conversation_id, ..
            } if event.scope().conversation_id() != Some(*conversation_id) => {
                return Err(StateUpdateViolation::new(
                    "conversation_directive",
                    "the update targets a conversation outside this turn",
                ));
            }
            // 指令只影响她**下次何时说话**，落点由 `ConversationDirective` 自己
            // 在应用阶段消费；它不像上面几条那样改别人的状态。
            StateUpdateProposal::ConversationDirective { .. } => {}
            StateUpdateProposal::ResolveOpenLoop { open_loop_id }
                if !planner_input_contains_open_loop(self.input, *open_loop_id) =>
            {
                return Err(StateUpdateViolation::new(
                    "resolve_open_loop",
                    "the update targets an open loop outside this turn",
                ));
            }
            StateUpdateProposal::ResolveOpenLoop { .. } => {}
            StateUpdateProposal::DeferOpenLoop { open_loop_id, .. }
                if !planner_input_contains_open_loop(self.input, *open_loop_id) =>
            {
                return Err(StateUpdateViolation::new(
                    "defer_open_loop",
                    "the update targets an open loop outside this turn",
                ));
            }
            StateUpdateProposal::DeferOpenLoop { .. } => {}
            // 承诺只能建在**这一轮属于她**的落点上：和动作一样，一个回合
            // 不该凭空往别的会话/别的目标上写状态。
            StateUpdateProposal::CreateOpenLoop { draft }
                if !scope_matches_action_scope(
                    event.scope(),
                    ActionScope::for_owner(draft.owner()),
                ) =>
            {
                return Err(StateUpdateViolation::new(
                    "create_open_loop",
                    "the update targets an owner outside this turn",
                ));
            }
            StateUpdateProposal::CreateOpenLoop { .. } => {}
            StateUpdateProposal::StartGoal { draft }
                if !scope_matches_action_scope(
                    event.scope(),
                    ActionScope::for_owner(draft.owner()),
                ) =>
            {
                return Err(StateUpdateViolation::new(
                    "start_goal",
                    "the update targets an owner outside this turn",
                ));
            }
            StateUpdateProposal::StartGoal { .. } => {}
            StateUpdateProposal::CancelGoal { owner, .. }
                if !scope_matches_action_scope(event.scope(), ActionScope::for_owner(*owner)) =>
            {
                return Err(StateUpdateViolation::new(
                    "cancel_goal",
                    "the update targets an owner outside this turn",
                ));
            }
            StateUpdateProposal::CancelGoal { .. } => {}
        }
        Ok(())
    }
}

/// 这条未结之事是不是**这一轮水合进来的**（而且它的主人对这条事件可见）。
pub(crate) fn planner_input_contains_open_loop(
    input: &PlannerInput,
    open_loop_id: OpenLoopId,
) -> bool {
    input.open_loops.iter().any(|open_loop| {
        open_loop.id() == open_loop_id
            && open_loop_owner_is_visible(open_loop.owner(), &input.event)
    })
}

fn open_loop_owner_is_visible(owner: Owner, event: &WorldEvent) -> bool {
    match owner {
        Owner::Person(owner) => {
            event_person_id(event) == Some(owner)
                || matches!(event.scope(), EventScope::Person { person_id } if person_id == owner)
        }
        Owner::Conversation(conversation) => event.scope().conversation_id() == Some(conversation),
        Owner::Global => true,
    }
}

pub(crate) fn event_person_id(event: &WorldEvent) -> Option<PersonId> {
    match event.kind() {
        crate::WorldEventKind::MessageReceived(message) => Some(message.sender),
        crate::WorldEventKind::InteractionCuesObserved(cues) => Some(cues.person_id),
        crate::WorldEventKind::AutonomousConversationTick(tick) => tick.person_id,
        _ => None,
    }
}

/// 事件作用域与动作落点是不是同一个地方。
///
/// 这是**唯一**一份实现：runtime 的动作轴断言（`invariants`）与这里的状态越界判据都用它，
/// 免得两处各写一遍"什么算同一个地方"而慢慢分叉。
pub(crate) fn scope_matches_action_scope(
    event_scope: EventScope,
    action_scope: ActionScope,
) -> bool {
    match (event_scope, action_scope) {
        (EventScope::Global, ActionScope::Global) => true,
        (EventScope::Conversation { conversation_id }, ActionScope::Conversation(target)) => {
            conversation_id == target
        }
        (EventScope::Person { person_id }, ActionScope::Person(target)) => person_id == target,
        (EventScope::Goal { .. }, ActionScope::Global) => false,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AutonomousConversationTickEvent, ConversationId, ConversationKind, EventPriority,
        MessageContent, MessageId, MessageReceivedEvent, OpenLoop, OpenLoopDraft, OpenLoopKind,
        PlannerStateSnapshot, RelationState, WorldEvent, WorldEventKind,
    };
    use chrono::Utc;

    fn message_event(sender: PersonId, conversation: ConversationId) -> WorldEvent {
        WorldEvent::new(
            Utc::now(),
            EventScope::Person { person_id: sender },
            EventPriority::Normal,
            WorldEventKind::MessageReceived(MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id: conversation,
                sender,
                content: MessageContent::text("在吗"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Direct,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: true,
                visible_reply_allowed: true,
            }),
        )
    }

    fn input_for(event: WorldEvent, open_loops: Vec<OpenLoop>) -> PlannerInput {
        let mut input = PlannerInput::new(event, PlannerStateSnapshot::default());
        input.open_loops = open_loops;
        input
    }

    /// 写别人的关系必须被挡下——越界写状态是静默的，只有这道判据拦得住。
    #[test]
    fn an_update_aimed_at_another_person_is_rejected() {
        let sender = PersonId::new();
        let other = PersonId::new();
        let conversation = ConversationId::new();
        let input = input_for(message_event(sender, conversation), Vec::new());
        let scope = StateWriteScope::for_turn(&input);
        let update = StateUpdateProposal::Relation(RelationState::new(other));
        assert_eq!(
            scope.validate(&update),
            Err(StateUpdateViolation::new(
                "relation",
                "the update targets a person outside this turn"
            ))
        );
    }

    /// 写别的会话的话题同样要挡下（同一个判据的另一半）。
    #[test]
    fn an_update_aimed_at_another_conversation_is_rejected() {
        let sender = PersonId::new();
        let conversation = ConversationId::new();
        let input = input_for(message_event(sender, conversation), Vec::new());
        let scope = StateWriteScope::for_turn(&input);
        let update = StateUpdateProposal::SetTopic {
            conversation_id: ConversationId::new(),
            topic: "换个话题".to_owned(),
        };
        assert_eq!(
            scope.validate(&update),
            Err(StateUpdateViolation::new(
                "set_topic",
                "the update targets a conversation outside this turn"
            ))
        );
    }

    /// 没水合进来的未结之事不能结案：它是"这一轮看得见什么"的边界。
    #[test]
    fn resolving_an_open_loop_outside_the_turn_is_rejected() {
        let sender = PersonId::new();
        let conversation = ConversationId::new();
        let input = input_for(message_event(sender, conversation), Vec::new());
        let scope = StateWriteScope::for_turn(&input);
        let update = StateUpdateProposal::ResolveOpenLoop {
            open_loop_id: OpenLoopId::new(),
        };
        assert_eq!(
            scope.validate(&update),
            Err(StateUpdateViolation::new(
                "resolve_open_loop",
                "the update targets an open loop outside this turn"
            ))
        );
    }

    /// 水合进来的未结之事可以结案——否则上面那条判据会把正常路径也一起挡掉。
    #[test]
    fn resolving_a_hydrated_open_loop_passes() {
        let sender = PersonId::new();
        let conversation = ConversationId::new();
        let draft = OpenLoopDraft::new(
            Owner::Person(sender),
            OpenLoopKind::FollowUp,
            "陪她挑生日礼物",
        )
        .expect("bounded draft");
        let id = OpenLoopId::new();
        let open_loop = OpenLoop::from_draft(id, &draft, Utc::now()).expect("bounded open loop");
        let input = input_for(message_event(sender, conversation), vec![open_loop]);
        let scope = StateWriteScope::for_turn(&input);
        assert_eq!(
            scope.validate(&StateUpdateProposal::ResolveOpenLoop { open_loop_id: id }),
            Ok(())
        );
    }

    /// 没有人的事件不能写情绪：写下去的就是"她此刻是中性的"。
    #[test]
    fn affect_without_a_person_is_rejected() {
        let input = input_for(
            WorldEvent::new(
                Utc::now(),
                EventScope::Conversation {
                    conversation_id: ConversationId::new(),
                },
                EventPriority::Low,
                WorldEventKind::AutonomousConversationTick(AutonomousConversationTickEvent {
                    conversation_kind: Some(ConversationKind::Direct),
                    person_id: None,
                    ..Default::default()
                }),
            ),
            Vec::new(),
        );
        let scope = StateWriteScope::for_turn(&input);
        assert_eq!(
            scope.validate(&StateUpdateProposal::Affect(crate::AffectState::default())),
            Err(StateUpdateViolation::new(
                "affect",
                "the event has no person identity"
            ))
        );
    }
}
