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

use crate::ports::CoreServices;
use crate::{
    ActionScope, AffectTransition, CognitiveState, EventScope, OpenLoopId, Owner, PersonId,
    PlannerInput, StateUpdateProposal, WorldEvent,
};
use chrono::Utc;
use std::sync::Arc;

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

/// 一次状态更新的执行者：提案进，落库出。
///
/// 判据（[`StateWriteScope`]）先过，才轮到它——它只负责"写"，不判断"该不该写"。
/// Core 的端口是并列且各自独立的，所以这里是 **fail-fast**：一条失败就停，并把
/// "此前已经写进去几条"如实报出来，而不是假装这一批是原子的。
pub struct StateReducer<'a> {
    /// Core 的端口集合；没接服务时任何需要落库的更新都会失败（与搬家前一致）。
    services: Option<Arc<CoreServices>>,
    /// 内存态：话题与未结之事的演化都走它——`CognitiveState` 是唯一被允许改状态的写法。
    cognitive: &'a mut CognitiveState,
    /// 情绪演化入口。
    affect_transition: &'a AffectTransition,
}

/// 这一轮写入所需的上下文（搬家前散在 `apply_state_updates` 的参数里）。
pub struct TurnWrites<'a> {
    /// 这一轮水合出来的输入。
    pub input: &'a PlannerInput,
    /// 这一轮的事件属于谁。
    pub person_id: Option<PersonId>,
    /// 这一轮已经决定要推迟结案的未结之事：遇到它就跳过。
    pub deferred_open_loop_resolution: Option<OpenLoopId>,
}

/// 一条更新的处置：真写进去了，还是这一轮本来就不该写。
///
/// 这个区分不是装饰：`apply_all` 的返回是"真写了几条"，而"读不到快照所以不写"
/// 不该算数——搬家前它靠 `continue` 跳过计数，现在由这个枚举把同一件事说清楚。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// 真写进去了。
    Written,
    /// 这一轮本来就不该写（快照读不到 / 已决定推迟结案）。
    Skipped,
}

/// 一条更新没写进去：哪个变体、为什么、此前已经写了几条。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateUpdateFailure {
    /// 变体名。
    pub kind: &'static str,
    /// 为什么失败（端口错误会带上原因）。
    pub message: String,
    /// 失败之前已经写进去几条。
    pub applied_before_failure: usize,
}

impl StateUpdateFailure {
    #[must_use]
    pub fn new(
        kind: &'static str,
        message: impl Into<String>,
        applied_before_failure: usize,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            applied_before_failure,
        }
    }
}

impl<'a> StateReducer<'a> {
    #[must_use]
    pub fn new(
        services: Option<Arc<CoreServices>>,
        cognitive: &'a mut CognitiveState,
        affect_transition: &'a AffectTransition,
    ) -> Self {
        Self {
            services,
            cognitive,
            affect_transition,
        }
    }

    /// 逐条应用，返回**真正写进去的条数**（被跳过的更新不算）。
    pub async fn apply_all(
        &mut self,
        updates: &[StateUpdateProposal],
        turn: &TurnWrites<'_>,
    ) -> Result<usize, StateUpdateFailure> {
        // Core service ports are intentionally independent. We therefore use
        // fail-fast commits and report how many earlier proposals were already
        // applied instead of pretending the batch is transactional.
        //
        // NOTE（P1 搬迁时发现，行为未改）：`StateInput::SetTopic` /
        // `ResolveOpenLoop` 两条走 `CognitiveState::apply`，它返回的 `Vec<StateChange>`
        // 在今天这条路径上被丢掉——于是这两种由提案触发的迁移不进 transition_log。
        // 把它们接进 `note_state_transition` 是**诊断面的行为变化**，留给单独一个 commit。
        let mut applied_updates = 0;
        for update in updates {
            if self.apply(update, turn, applied_updates).await? == ApplyOutcome::Written {
                applied_updates += 1;
            }
        }
        Ok(applied_updates)
    }

    /// 应用一条更新。`applied_updates` 只用于组装失败文案（此前已经写进去几条）。
    async fn apply(
        &mut self,
        update: &StateUpdateProposal,
        turn: &TurnWrites<'_>,
        applied_updates: usize,
    ) -> Result<ApplyOutcome, StateUpdateFailure> {
        match update {
            StateUpdateProposal::Affect(affect) => {
                // 情绪快照没读到：本轮不写。写下去的就是"她此刻是中性的"，
                // 而库里那份真实的情绪会被直接覆盖。
                if !turn.input.affect_read.is_writable() {
                    return Ok(ApplyOutcome::Skipped);
                }
                let person_id = turn.person_id.ok_or_else(|| {
                    StateUpdateFailure::new(
                        "affect",
                        "the event has no person identity",
                        applied_updates,
                    )
                })?;
                let services = self.services.clone().ok_or_else(|| {
                    StateUpdateFailure::new(
                        "affect",
                        "Core services are unavailable",
                        applied_updates,
                    )
                })?;
                // **模型提的是意图，不是"把情绪设成这个值"。** 它走同一个
                // 演化入口、按一个有界的速率靠拢，于是它和别的动因是相加
                // 关系——而不是由它整行覆盖掉刚刚发生的那一记落空。
                let current = match services.affect.get(person_id).await {
                    Ok(current) => current,
                    // 读不到当前状态时**不写**：写下去的就是"她此刻刚好是
                    // 模型提的那个值"，而库里那份真实情绪会被直接覆盖。
                    Err(error) => {
                        return Err(StateUpdateFailure::new(
                            "affect",
                            error.to_string(),
                            applied_updates,
                        ));
                    }
                };
                let next = self
                    .affect_transition
                    .evolve(current, &[crate::AffectInfluence::Deliberate(*affect)]);
                services
                    .affect
                    .set(person_id, next)
                    .await
                    .map_err(|error| {
                        StateUpdateFailure::new("affect", error.to_string(), applied_updates)
                    })?;
            }
            StateUpdateProposal::Relation(relation) => {
                // 关系快照没读到：本轮不写。整行回写会把这个人的关系抹成
                // "刚认识"，而漂移、证据、历史熟悉度都建立在那一行上。
                if !turn.input.relation_read.is_writable() {
                    return Ok(ApplyOutcome::Skipped);
                }
                let person_id = turn.person_id.ok_or_else(|| {
                    StateUpdateFailure::new(
                        "relation",
                        "the event has no person identity",
                        applied_updates,
                    )
                })?;
                if relation.person_id != person_id {
                    return Err(StateUpdateFailure::new(
                        "relation",
                        "the update targets a different person",
                        applied_updates,
                    ));
                }
                let services = self.services.clone().ok_or_else(|| {
                    StateUpdateFailure::new(
                        "relation",
                        "Core services are unavailable",
                        applied_updates,
                    )
                })?;
                services.relations.set(*relation).await.map_err(|error| {
                    StateUpdateFailure::new("relation", error.to_string(), applied_updates)
                })?;
            }
            StateUpdateProposal::SetTopic {
                conversation_id,
                topic,
            } => {
                self.cognitive
                    .apply(
                        crate::StateInput::SetTopic {
                            conversation_id: *conversation_id,
                            topic,
                        },
                        Utc::now(),
                        crate::AffectTuning::default(),
                    )
                    .map_err(|error| {
                        StateUpdateFailure::new("set_topic", error.to_string(), applied_updates)
                    })?;
            }
            StateUpdateProposal::ConversationDirective { .. } => {}
            StateUpdateProposal::ResolveOpenLoop { open_loop_id } => {
                if turn.deferred_open_loop_resolution == Some(*open_loop_id) {
                    return Ok(ApplyOutcome::Skipped);
                }
                let services = self.services.clone().ok_or_else(|| {
                    StateUpdateFailure::new(
                        "resolve_open_loop",
                        "Core services are unavailable",
                        applied_updates,
                    )
                })?;
                services
                    .open_loops
                    .resolve(*open_loop_id, Utc::now())
                    .await
                    .map_err(|error| {
                        StateUpdateFailure::new(
                            "resolve_open_loop",
                            error.to_string(),
                            applied_updates,
                        )
                    })?;
                self.cognitive
                    .apply(
                        crate::StateInput::ResolveOpenLoop {
                            open_loop_id: *open_loop_id,
                        },
                        Utc::now(),
                        crate::AffectTuning::default(),
                    )
                    .map_err(|error| {
                        StateUpdateFailure::new(
                            "resolve_open_loop",
                            error.to_string(),
                            applied_updates,
                        )
                    })?;
            }
            StateUpdateProposal::CreateOpenLoop { draft } => {
                let services = self.services.clone().ok_or_else(|| {
                    StateUpdateFailure::new(
                        "create_open_loop",
                        "Core services are unavailable",
                        applied_updates,
                    )
                })?;
                // 落盘才是真的：工作态里那条引用由下一轮的水合从 store 读回来
                // （`plan` 里按 owner `list` 一次），这里不另记一份可能会失同步的。
                services.open_loops.create(draft).await.map_err(|error| {
                    StateUpdateFailure::new("create_open_loop", error.to_string(), applied_updates)
                })?;
            }
            StateUpdateProposal::StartGoal { draft } => {
                let services = self.services.clone().ok_or_else(|| {
                    StateUpdateFailure::new(
                        "start_goal",
                        "Core services are unavailable",
                        applied_updates,
                    )
                })?;
                services.goals.create(draft).await.map_err(|error| {
                    StateUpdateFailure::new("start_goal", error.to_string(), applied_updates)
                })?;
            }
            StateUpdateProposal::CancelGoal { goal_id, owner } => {
                let services = self.services.clone().ok_or_else(|| {
                    StateUpdateFailure::new(
                        "cancel_goal",
                        "Core services are unavailable",
                        applied_updates,
                    )
                })?;
                let mut goal = services
                    .goals
                    .get(*goal_id)
                    .await
                    .map_err(|error| {
                        StateUpdateFailure::new("cancel_goal", error.to_string(), applied_updates)
                    })?
                    .ok_or_else(|| {
                        StateUpdateFailure::new("cancel_goal", "goal not found", applied_updates)
                    })?;
                if goal.owner() != *owner {
                    return Err(StateUpdateFailure::new(
                        "cancel_goal",
                        "the update targets a different owner",
                        applied_updates,
                    ));
                }
                goal.transition(crate::GoalState::Cancelled, Utc::now())
                    .map_err(|error| {
                        StateUpdateFailure::new("cancel_goal", error.to_string(), applied_updates)
                    })?;
                services.goals.update(&goal).await.map_err(|error| {
                    StateUpdateFailure::new("cancel_goal", error.to_string(), applied_updates)
                })?;
            }
            StateUpdateProposal::DeferOpenLoop {
                open_loop_id,
                due_at,
            } => {
                let services = self.services.clone().ok_or_else(|| {
                    StateUpdateFailure::new(
                        "defer_open_loop",
                        "Core services are unavailable",
                        applied_updates,
                    )
                })?;
                services
                    .open_loops
                    .defer(*open_loop_id, *due_at, Utc::now())
                    .await
                    .map_err(|error| {
                        StateUpdateFailure::new(
                            "defer_open_loop",
                            error.to_string(),
                            applied_updates,
                        )
                    })?;
            }
        }
        Ok(ApplyOutcome::Written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AffectState, AutonomousConversationTickEvent, ConversationId, ConversationKind,
        ConversationTurnDirective, EventPriority, GoalId, MessageContent, MessageId,
        MessageReceivedEvent, OpenLoop, OpenLoopDraft, OpenLoopKind, PersonStateRead,
        PlannerStateSnapshot, RelationState, WorkingState, WorkingStateConfig, WorldEvent,
        WorldEventKind,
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

    fn cognitive_state() -> CognitiveState {
        CognitiveState::new(
            AffectState::default(),
            WorkingState::new(WorkingStateConfig::default()).expect("valid working state config"),
        )
    }

    fn turn_writes<'a>(input: &'a PlannerInput, person_id: PersonId) -> TurnWrites<'a> {
        TurnWrites {
            input,
            person_id: Some(person_id),
            deferred_open_loop_resolution: None,
        }
    }

    /// 没接端口时，需要落库的更新必须**大声失败**，而不是悄悄跳过。
    #[tokio::test]
    async fn a_write_without_ports_fails_loudly() {
        let sender = PersonId::new();
        let input = input_for(message_event(sender, ConversationId::new()), Vec::new());
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let mut reducer = StateReducer::new(None, &mut cognitive, &affect);
        let failure = reducer
            .apply_all(
                &[StateUpdateProposal::Affect(AffectState::default())],
                &turn_writes(&input, sender),
            )
            .await
            .expect_err("no ports means no write");
        assert_eq!(failure.kind, "affect");
        assert_eq!(failure.message, "Core services are unavailable");
        assert_eq!(failure.applied_before_failure, 0);
    }

    /// 被跳过的更新**不算写进去**：读不到关系快照时那条更新本来就不该写。
    #[tokio::test]
    async fn a_skipped_update_is_not_counted() {
        let sender = PersonId::new();
        let mut input = input_for(message_event(sender, ConversationId::new()), Vec::new());
        input.relation_read = PersonStateRead::Unavailable;
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let mut reducer = StateReducer::new(None, &mut cognitive, &affect);
        let applied = reducer
            .apply_all(
                &[StateUpdateProposal::Relation(RelationState::new(sender))],
                &turn_writes(&input, sender),
            )
            .await
            .expect("a skipped update is not a failure");
        assert_eq!(applied, 0);
    }

    /// 计数是"真写进去几条"：不需要端口的空操作也算一条，失败时如实报"此前写了几条"。
    #[tokio::test]
    async fn the_failure_reports_how_many_updates_were_already_written() {
        let sender = PersonId::new();
        let conversation = ConversationId::new();
        let input = input_for(message_event(sender, conversation), Vec::new());
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let mut reducer = StateReducer::new(None, &mut cognitive, &affect);
        let failure = reducer
            .apply_all(
                &[
                    StateUpdateProposal::ConversationDirective {
                        conversation_id: conversation,
                        directive: ConversationTurnDirective::Continue,
                    },
                    StateUpdateProposal::CancelGoal {
                        goal_id: GoalId::new(),
                        owner: Owner::Person(sender),
                    },
                ],
                &turn_writes(&input, sender),
            )
            .await
            .expect_err("cancel_goal needs the goal port");
        assert_eq!(failure.kind, "cancel_goal");
        assert_eq!(failure.applied_before_failure, 1);
    }
}
