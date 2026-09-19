//! 状态转换（state transition）：一个回合里"状态能改成什么"的判据入口。
//!
//! v2 把状态写入收敛成一条通道——所有状态变化都经过 `StateChange` / `StateReducer`。
//! 每一轮，规划器提出的每一条
//! [`StateUpdateProposal`] 都要先过 [`StateWriteScope::validate`]，判它写的是不是
//! **这一轮看得见的东西**；通过整批预检后，由 [`StateReducer`] 调用 Core 端口落库，
//! 以成功回执同步认知状态并产出变更记录。runtime 负责调用顺序、记录变更和报告错误，
//! 即使后续写入失败，也必须保留此前已经提交的变更。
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

use crate::platform::ports::CoreServices;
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
            StateUpdateProposal::InteractionCues { person_id, .. }
                if !matches!(event.kind(), crate::WorldEventKind::MessageReceived(message)
                    if message.sender == *person_id) =>
            {
                return Err(StateUpdateViolation::new(
                    "interaction_cues",
                    "semantic cues must describe this turn's incoming message",
                ));
            }
            StateUpdateProposal::InteractionCues { .. } => {}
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
        crate::WorldEventKind::MessageInterpreted(interpreted) => Some(interpreted.person_id),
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
    /// 这一批更新真的改出来的状态差分。
    ///
    /// 两条走 `CognitiveState::apply` 的更新（话题、了结未结之事）会**产出**差分；
    /// 搬家前它们在这里被丢掉，于是这两种由提案触发的迁移永远不进 `transition_log`
    /// （别处同样的调用都会 `note_state_transition`）。现在收在这里，交给调用方记账。
    changes: Vec<crate::StateChange>,
    /// 内存态：话题与未结之事的演化都走它——`CognitiveState` 是唯一被允许改状态的写法。
    cognitive: &'a mut CognitiveState,
    /// 情绪演化入口。
    affect_transition: &'a AffectTransition,
}

/// Retry progress for independent ports. Only acknowledged commits advance it.
/// This is in-process progress, not crash recovery or an idempotency ledger
/// for writes whose commit succeeded but whose receipt was lost.
#[derive(Debug)]
pub(crate) struct PendingPredictionMiss {
    pub(crate) error: crate::PredictionError,
    affect_committed: bool,
    relation_committed: bool,
}

impl PendingPredictionMiss {
    pub(crate) fn new(error: crate::PredictionError) -> Self {
        Self {
            affect_committed: !error.domain.moves_affect(),
            relation_committed: !error.domain.moves_relation(),
            error,
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.affect_committed && self.relation_committed
    }
}

fn prediction_owner(
    person_id: PersonId,
    error: &crate::PredictionError,
) -> crate::state::cognitive::PersonStateOwner {
    crate::state::cognitive::PersonStateOwner {
        person_id,
        conversation_id: match error.scope {
            crate::ExecutiveScope::Conversation { conversation_id } => Some(conversation_id),
            _ => None,
        },
    }
}

/// 取消目标时，最多扫这个主人的多少条未结之事去找那条跟踪条。
///
/// 端口没有"按去重键查"的方法，所以这里是线性扫；一个主人手上同时活着的未结之事
/// 是个位数到几十条，64 足够，且扫不到也只是"少取消一条"（见助手的注释）。
const TRACKING_LOOP_SCAN: usize = 64;

/// 这一轮写入所需的上下文（搬家前散在 `apply_state_updates` 的参数里）。
pub struct TurnWrites<'a> {
    /// 这一轮水合出来的输入。
    pub input: &'a PlannerInput,
    /// 这一轮的事件属于谁。
    pub person_id: Option<PersonId>,
    /// 这一轮已经决定要推迟结案的未结之事：遇到它就跳过。
    pub deferred_open_loop_resolution: Option<OpenLoopId>,
    /// 账本里积压的未消化误差（`Predictions::pressure_for`，`0..=1`）。
    ///
    /// 它是**读数**不是误差对象：由 runtime 算好交给这一轮；门槛与映射在
    /// [`crate::AffectTransition`] 的参数表里（积压读数本身不知道关于谁、也没有方向）。
    pub prediction_pressure: f32,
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
            changes: Vec::new(),
        }
    }

    /// 这一批更新改出来的状态差分（调用方拿它去记 `transition_log`）。
    #[must_use]
    pub fn into_changes(self) -> Vec<crate::StateChange> {
        self.changes
    }

    /// Stores project their own elapsed time. Refresh the whole owned pair
    /// atomically in memory; a scheduler interval is not a persistence clock.
    pub(crate) async fn refresh_person_state(&mut self) -> Result<(), StateUpdateFailure> {
        let Some(owner) = self.cognitive.person_owner() else {
            return Ok(());
        };
        let services = self.services.clone().ok_or_else(|| {
            StateUpdateFailure::new("person_state_refresh", "Core services are unavailable", 0)
        })?;
        let affect = services
            .affect
            .get(owner.person_id)
            .await
            .map_err(|error| StateUpdateFailure::new("affect_refresh", error.to_string(), 0))?;
        let relation = match services.relations.get(owner.person_id).await {
            Ok(relation) => relation,
            Err(crate::RelationStoreError::Unavailable) => None,
            Err(error) => {
                return Err(StateUpdateFailure::new(
                    "relation_refresh",
                    error.to_string(),
                    0,
                ));
            }
        };
        self.cognitive
            .hydrate_person_state(Some(owner), affect, relation);
        Ok(())
    }

    /// Observe intrinsic interaction effects independently of reply/planner gates.
    ///
    /// 演化算法不在这里：它问 [`crate::CognitiveState::propose_person_state`] 要一份
    /// 意图（与内存路径同一个函数），落库之后用**回执**收口。
    pub(crate) async fn observe_interaction(
        &mut self,
        input: &PlannerInput,
    ) -> Result<usize, StateUpdateFailure> {
        let Some(services) = self.services.clone() else {
            return Ok(0);
        };
        match input.event.kind() {
            crate::WorldEventKind::MessageReceived(message) => {
                let proposal = self
                    .cognitive
                    .propose_person_state(
                        crate::StateInput::Message { message },
                        crate::PersonStateBase {
                            affect: input.affect,
                            relation: input.relation,
                        },
                    )
                    .map_err(|error| StateUpdateFailure::new("affect", error.to_string(), 0))?;
                let mut applied = 0;
                if input.affect_read.is_writable()
                    && let Some((before, next)) = proposal.affect
                {
                    let confirmed =
                        services
                            .affect
                            .set(message.sender, next)
                            .await
                            .map_err(|error| {
                                StateUpdateFailure::new("affect", error.to_string(), applied)
                            })?;
                    self.changes.extend(self.cognitive.record_committed_affect(
                        before,
                        confirmed,
                        crate::StateCause::Message,
                        Utc::now(),
                    ));
                    applied += 1;
                }
                if input.relation_read.is_writable()
                    && let Some((_, next)) = proposal.relation
                {
                    let confirmed = services.relations.set(next).await.map_err(|error| {
                        StateUpdateFailure::new("relation", error.to_string(), applied)
                    })?;
                    self.changes
                        .extend(self.cognitive.record_committed_relation(
                            confirmed,
                            crate::StateCause::Message,
                            Utc::now(),
                        ));
                    applied += 1;
                }
                Ok(applied)
            }
            crate::WorldEventKind::InteractionCuesObserved(observed) => {
                self.apply_cues(input, observed.person_id, observed.cues(), 0)
                    .await
            }
            _ => Ok(0),
        }
    }

    async fn apply_cues(
        &mut self,
        input: &PlannerInput,
        person_id: PersonId,
        cues: crate::InteractionCues,
        applied: usize,
    ) -> Result<usize, StateUpdateFailure> {
        cues.validate().map_err(|error| {
            StateUpdateFailure::new("interaction_cues", error.to_string(), applied)
        })?;
        if !input.affect_read.is_writable() || cues == crate::InteractionCues::default() {
            return Ok(0);
        }
        let services = self.services.clone().ok_or_else(|| {
            StateUpdateFailure::new("interaction_cues", "Core services are unavailable", applied)
        })?;
        // Understanding may finish after other evidence has arrived. Apply
        // cues to the latest state, never to the model's input snapshot.
        let current = services.affect.get(person_id).await.map_err(|error| {
            StateUpdateFailure::new("interaction_cues", error.to_string(), applied)
        })?;
        let proposal = self
            .cognitive
            .propose_person_state(
                crate::StateInput::Cues { person_id, cues },
                crate::PersonStateBase {
                    affect: current,
                    relation: None,
                },
            )
            .map_err(|error| {
                StateUpdateFailure::new("interaction_cues", error.to_string(), applied)
            })?;
        let Some((before, next)) = proposal.affect else {
            return Ok(0);
        };
        let confirmed = services
            .affect
            .set(person_id, next)
            .await
            .map_err(|error| {
                StateUpdateFailure::new("interaction_cues", error.to_string(), applied)
            })?;
        self.changes.extend(self.cognitive.record_committed_affect(
            before,
            confirmed,
            crate::StateCause::Cues,
            Utc::now(),
        ));
        Ok(1)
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
        let mut applied_updates = 0;
        for update in updates {
            if self.apply(update, turn, applied_updates).await? == ApplyOutcome::Written {
                applied_updates += 1;
            }
        }
        // 提案走完之后，把**积压读数**也交给状态转换（v2：状态转换把预测误差转化为状态变化）。
        // 门槛在参数表里：压力没到门槛时这一步一个字段都不动，所以平常那种"一条落空"
        // 不会被这里再改一遍（口径见 `UnsettledPressureTuning` 的文档）。
        let pressure_changes = self
            .cognitive
            .apply(
                crate::StateInput::PredictionPressure {
                    pressure: turn.prediction_pressure,
                },
                Utc::now(),
                crate::AffectTuning::default(),
            )
            .map_err(|error| {
                StateUpdateFailure::new("prediction_pressure", error.to_string(), applied_updates)
            })?;
        self.changes.extend(pressure_changes);
        Ok(applied_updates)
    }

    /// Commit one remaining port effect. Returning after each receipt lets the
    /// runtime publish its changes before awaiting another independent write.
    pub(crate) async fn apply_prediction_miss(
        &mut self,
        person_id: PersonId,
        pending: &mut PendingPredictionMiss,
    ) -> Result<(), StateUpdateFailure> {
        let applied = usize::from(pending.error.domain.moves_affect() && pending.affect_committed);
        let services = self.services.clone().ok_or_else(|| {
            StateUpdateFailure::new("prediction_miss", "Core services are unavailable", applied)
        })?;
        let relationship = match services.relations.get(person_id).await {
            Ok(relation) => relation,
            // A lightweight host may intentionally omit relations. A failed
            // installed store is different: never replace its context with None.
            Err(crate::RelationStoreError::Unavailable) => None,
            Err(error) => {
                return Err(StateUpdateFailure::new(
                    "prediction_relation",
                    error.to_string(),
                    applied,
                ));
            }
        };
        if !pending.affect_committed {
            let current = services.affect.get(person_id).await.map_err(|error| {
                StateUpdateFailure::new("prediction_affect", error.to_string(), applied)
            })?;
            // 演化算法仍然只有一处（`propose_person_state`）：这里只把它算出来的情绪
            // 意图写进端口，再按回执收口。关系那一半走端口自己的**增量**接口
            // （`relations.nudge`），不是整行回写，所以不走这条收口。
            let proposal = self
                .cognitive
                .propose_person_state(
                    crate::StateInput::PredictionMiss {
                        error: &pending.error,
                        person_id: Some(person_id),
                        transition: *self.affect_transition,
                    },
                    crate::PersonStateBase {
                        affect: current,
                        relation: relationship,
                    },
                )
                .map_err(|error| {
                    StateUpdateFailure::new("prediction_affect", error.to_string(), applied)
                })?;
            let Some((before, next)) = proposal.affect else {
                // 这个域不许碰情绪：没有要写的东西，这一步就算完成。
                pending.affect_committed = true;
                return Ok(());
            };
            let confirmed = services
                .affect
                .set(person_id, next)
                .await
                .map_err(|error| {
                    StateUpdateFailure::new("prediction_affect", error.to_string(), applied)
                })?;
            pending.affect_committed = true;
            self.cognitive.hydrate_person_state(
                Some(prediction_owner(person_id, &pending.error)),
                before,
                relationship,
            );
            self.changes.extend(self.cognitive.record_committed_affect(
                before,
                confirmed,
                crate::StateCause::Prediction,
                Utc::now(),
            ));
            return Ok(());
        }
        if !pending.relation_committed {
            // Another person's turn may have replaced the working copy while
            // this write waited. Refresh this person's affect, without evolving it again.
            let current_affect = services.affect.get(person_id).await.map_err(|error| {
                StateUpdateFailure::new("prediction_affect", error.to_string(), applied)
            })?;
            if let Some(relation) = relationship {
                let nudge =
                    crate::state::relation::prediction_tension_nudge(&pending.error, relation);
                let confirmed =
                    services
                        .relations
                        .nudge(person_id, nudge)
                        .await
                        .map_err(|error| {
                            StateUpdateFailure::new(
                                "prediction_relation",
                                error.to_string(),
                                applied,
                            )
                        })?;
                self.cognitive.hydrate_person_state(
                    Some(prediction_owner(person_id, &pending.error)),
                    current_affect,
                    relationship,
                );
                if let Some(confirmed) = confirmed {
                    self.changes
                        .extend(self.cognitive.record_committed_relation(
                            confirmed,
                            crate::StateCause::Prediction,
                            Utc::now(),
                        ));
                } else {
                    self.cognitive.hydrate_person_state(
                        Some(prediction_owner(person_id, &pending.error)),
                        current_affect,
                        None,
                    );
                }
            } else {
                self.cognitive.hydrate_person_state(
                    Some(prediction_owner(person_id, &pending.error)),
                    current_affect,
                    None,
                );
            }
            pending.relation_committed = true;
        }
        Ok(())
    }

    /// 取消某个目标那条跟踪用的未结之事（按 `goal:<id>` 去重键找回）。
    ///
    /// 找不到就算了：跟踪条是被 `StartGoal` 派生出来的，只有"目标建成功、派生没落库"
    /// 这种半截状态才会没有它，而那种情况下本来也没有东西要取消。
    async fn cancel_goal_tracking_loop(
        &self,
        services: &Arc<CoreServices>,
        goal_id: crate::GoalId,
        owner: Owner,
        applied_updates: usize,
    ) -> Result<(), StateUpdateFailure> {
        let key = format!("goal:{goal_id}");
        // `list` 是"按主人查"的（端口里没有"按去重键查"的方法——加方法要宿主一起改），
        // 而取消目标时我们本来就知道主人是谁。
        let loops = services
            .open_loops
            .list(&owner, TRACKING_LOOP_SCAN)
            .await
            .map_err(|error| {
                StateUpdateFailure::new("cancel_goal", error.to_string(), applied_updates)
            })?;
        if let Some(tracking) = loops
            .into_iter()
            .find(|item| item.dedupe_key() == Some(key.as_str()))
        {
            services
                .open_loops
                .cancel(tracking.id(), Utc::now())
                .await
                .map_err(|error| {
                    StateUpdateFailure::new("cancel_goal", error.to_string(), applied_updates)
                })?;
        }
        Ok(())
    }

    /// 应用一条更新。`applied_updates` 只用于组装失败文案（此前已经写进去几条）。
    async fn apply(
        &mut self,
        update: &StateUpdateProposal,
        turn: &TurnWrites<'_>,
        applied_updates: usize,
    ) -> Result<ApplyOutcome, StateUpdateFailure> {
        match update {
            StateUpdateProposal::InteractionCues { person_id, cues } => {
                return self
                    .apply_cues(turn.input, *person_id, *cues, applied_updates)
                    .await
                    .map(|applied| {
                        if applied == 0 {
                            ApplyOutcome::Skipped
                        } else {
                            ApplyOutcome::Written
                        }
                    });
            }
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
                let proposal = self
                    .cognitive
                    .propose_person_state(
                        crate::StateInput::Deliberate {
                            affect: *affect,
                            transition: *self.affect_transition,
                        },
                        crate::PersonStateBase {
                            affect: current,
                            relation: None,
                        },
                    )
                    .map_err(|error| {
                        StateUpdateFailure::new("affect", error.to_string(), applied_updates)
                    })?;
                let Some((before, next)) = proposal.affect else {
                    return Ok(ApplyOutcome::Skipped);
                };
                let confirmed = services
                    .affect
                    .set(person_id, next)
                    .await
                    .map_err(|error| {
                        StateUpdateFailure::new("affect", error.to_string(), applied_updates)
                    })?;
                self.changes.extend(self.cognitive.record_committed_affect(
                    before,
                    confirmed,
                    crate::StateCause::Proposal,
                    Utc::now(),
                ));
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
                let confirmed = services.relations.set(*relation).await.map_err(|error| {
                    StateUpdateFailure::new("relation", error.to_string(), applied_updates)
                })?;
                // Stores may preserve evidence-owned fields instead of
                // accepting the proposal verbatim. Their receipt is canonical.
                self.changes
                    .extend(self.cognitive.record_committed_relation(
                        confirmed,
                        crate::StateCause::Proposal,
                        Utc::now(),
                    ));
            }
            StateUpdateProposal::SetTopic {
                conversation_id,
                topic,
            } => {
                let changes = self
                    .cognitive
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
                self.changes.extend(changes);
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
                let changes = self
                    .cognitive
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
                self.changes.extend(changes);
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
                let goal = services.goals.create(draft).await.map_err(|error| {
                    StateUpdateFailure::new("start_goal", error.to_string(), applied_updates)
                })?;
                // v2 的动机层是 `goal → open_loop`：目标一立，就有一条跟踪它的交代。
                // 未结之事那侧的去重键是 `goal:<id>`，所以同一个目标反复派生只会得到一条。
                let tracking = crate::open_loop_draft_for_goal(&goal).map_err(|error| {
                    StateUpdateFailure::new("start_goal", error.to_string(), applied_updates)
                })?;
                if let Some(tracking) = tracking {
                    services
                        .open_loops
                        .create(&tracking)
                        .await
                        .map_err(|error| {
                            StateUpdateFailure::new(
                                "start_goal",
                                error.to_string(),
                                applied_updates,
                            )
                        })?;
                }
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
                // 目标取消了，它那条跟踪用的交代也就不该再活着——否则它会一直把
                // 她叫回来做一件她已经决定不做的事。按去重键找回那一条再取消。
                self.cancel_goal_tracking_loop(&services, *goal_id, *owner, applied_updates)
                    .await?;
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
    use chrono::DateTime;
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

    #[test]
    fn semantic_proposals_are_scoped_to_the_incoming_sender() {
        let sender = PersonId::new();
        let input = input_for(message_event(sender, ConversationId::new()), Vec::new());
        let scope = StateWriteScope::for_turn(&input);
        let update = StateUpdateProposal::InteractionCues {
            person_id: sender,
            cues: crate::InteractionCues::default(),
        };
        assert!(scope.validate(&update).is_ok());
        assert!(
            scope
                .validate(&StateUpdateProposal::InteractionCues {
                    person_id: PersonId::new(),
                    cues: crate::InteractionCues::default(),
                })
                .is_err()
        );
        let non_message = input_for(
            WorldEvent::new(
                Utc::now(),
                EventScope::Person { person_id: sender },
                EventPriority::Normal,
                WorldEventKind::InteractionCuesObserved(
                    crate::InteractionCuesObservedEvent::new(
                        sender,
                        crate::InteractionCues::default(),
                    )
                    .expect("valid cues"),
                ),
            ),
            Vec::new(),
        );
        assert!(
            StateWriteScope::for_turn(&non_message)
                .validate(&update)
                .is_err()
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
            prediction_pressure: 0.0,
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

    /// 用一个"从不说话"的模型把端口凑齐：这两条用例只关心目标与未结之事的落库。
    struct SilentModel;

    impl crate::model::ModelBackend for SilentModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> crate::model::ModelBackendFuture<'a> {
            Box::pin(async move {
                Ok(crate::DecisionPlan {
                    disposition: crate::DecisionDisposition::Silent,
                    intents: Vec::new(),
                    state_updates: Vec::new(),
                    expectations: Vec::new(),
                    goal: None,
                })
            })
        }
    }

    /// 目标与未结之事的两个内存账本：只实现这两条用例用到的方法
    /// （端口 trait 的其余方法有默认实现，会返回"存储不可用"）。
    #[derive(Default)]
    struct GoalBook {
        goals: std::sync::Mutex<Vec<crate::Goal>>,
    }

    impl crate::platform::ports::GoalStore for GoalBook {
        fn create<'a>(
            &'a self,
            draft: &'a crate::GoalDraft,
        ) -> crate::platform::ports::GoalStoreFuture<'a, crate::Goal> {
            let goal = crate::Goal::from_draft(crate::GoalId::new(), draft, Utc::now())
                .expect("a validated draft makes a valid goal");
            self.goals
                .lock()
                .expect("goal book lock")
                .push(goal.clone());
            Box::pin(async move { Ok(goal) })
        }

        fn get<'a>(
            &'a self,
            id: crate::GoalId,
        ) -> crate::platform::ports::GoalStoreFuture<'a, Option<crate::Goal>> {
            let found = self
                .goals
                .lock()
                .expect("goal book lock")
                .iter()
                .find(|goal| goal.id() == id)
                .cloned();
            Box::pin(async move { Ok(found) })
        }

        fn update<'a>(
            &'a self,
            goal: &'a crate::Goal,
        ) -> crate::platform::ports::GoalStoreFuture<'a, crate::Goal> {
            let mut book = self.goals.lock().expect("goal book lock");
            if let Some(slot) = book.iter_mut().find(|existing| existing.id() == goal.id()) {
                *slot = goal.clone();
                let updated = goal.clone();
                drop(book);
                return Box::pin(async move { Ok(updated) });
            }
            drop(book);
            let id = goal.id();
            Box::pin(async move { Err(crate::platform::ports::GoalStoreError::NotFound { id }) })
        }

        fn list<'a>(
            &'a self,
            owner: &'a Owner,
            limit: usize,
        ) -> crate::platform::ports::GoalStoreFuture<'a, Vec<crate::Goal>> {
            let owned: Vec<crate::Goal> = self
                .goals
                .lock()
                .expect("goal book lock")
                .iter()
                .filter(|goal| goal.owner() == *owner)
                .take(limit)
                .cloned()
                .collect();
            Box::pin(async move { Ok(owned) })
        }
    }

    #[derive(Default)]
    struct LoopBook {
        loops: std::sync::Mutex<Vec<crate::OpenLoop>>,
        cancelled: std::sync::Mutex<Vec<crate::OpenLoopId>>,
    }

    impl crate::platform::ports::OpenLoopStore for LoopBook {
        fn create<'a>(
            &'a self,
            draft: &'a crate::OpenLoopDraft,
        ) -> crate::platform::ports::OpenLoopStoreFuture<'a, crate::OpenLoop> {
            let open_loop =
                crate::OpenLoop::from_draft(crate::OpenLoopId::new(), draft, Utc::now())
                    .expect("a validated draft makes a valid open loop");
            self.loops
                .lock()
                .expect("loop book lock")
                .push(open_loop.clone());
            Box::pin(async move { Ok(open_loop) })
        }

        fn list<'a>(
            &'a self,
            owner: &'a Owner,
            limit: usize,
        ) -> crate::platform::ports::OpenLoopStoreFuture<'a, Vec<crate::OpenLoop>> {
            let owned: Vec<crate::OpenLoop> = self
                .loops
                .lock()
                .expect("loop book lock")
                .iter()
                .filter(|open_loop| open_loop.owner() == *owner)
                .take(limit)
                .cloned()
                .collect();
            Box::pin(async move { Ok(owned) })
        }

        fn cancel(
            &self,
            id: crate::OpenLoopId,
            _now: DateTime<Utc>,
        ) -> crate::platform::ports::OpenLoopStoreFuture<'_, crate::OpenLoop> {
            self.cancelled.lock().expect("cancel book lock").push(id);
            let found = self
                .loops
                .lock()
                .expect("loop book lock")
                .iter()
                .find(|open_loop| open_loop.id() == id)
                .cloned();
            Box::pin(async move {
                found.ok_or_else(|| crate::platform::ports::OpenLoopStoreError::NotFound { id })
            })
        }

        /// 这几条本用例用不到：返回"什么都没有"的诚实答案，而不是伪造成功。
        fn get<'a>(
            &'a self,
            id: crate::OpenLoopId,
        ) -> crate::platform::ports::OpenLoopStoreFuture<'a, Option<crate::OpenLoop>> {
            let found = self
                .loops
                .lock()
                .expect("loop book lock")
                .iter()
                .find(|open_loop| open_loop.id() == id)
                .cloned();
            Box::pin(async move { Ok(found) })
        }

        fn claim_due(
            &self,
            _now: DateTime<Utc>,
            _limit: usize,
        ) -> crate::platform::ports::OpenLoopStoreFuture<'_, Vec<crate::OpenLoop>> {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn defer(
            &self,
            id: crate::OpenLoopId,
            _due_at: Option<DateTime<Utc>>,
            _now: DateTime<Utc>,
        ) -> crate::platform::ports::OpenLoopStoreFuture<'_, crate::OpenLoop> {
            Box::pin(
                async move { Err(crate::platform::ports::OpenLoopStoreError::NotFound { id }) },
            )
        }

        fn resolve(
            &self,
            id: crate::OpenLoopId,
            _now: DateTime<Utc>,
        ) -> crate::platform::ports::OpenLoopStoreFuture<'_, crate::OpenLoop> {
            Box::pin(
                async move { Err(crate::platform::ports::OpenLoopStoreError::NotFound { id }) },
            )
        }

        fn recover_stale_triggered(
            &self,
            _now: DateTime<Utc>,
            _limit: usize,
        ) -> crate::platform::ports::OpenLoopStoreFuture<'_, usize> {
            Box::pin(async move { Ok(0) })
        }
    }

    fn services() -> (
        Arc<crate::platform::ports::CoreServices>,
        Arc<GoalBook>,
        Arc<LoopBook>,
    ) {
        let goals = Arc::new(GoalBook::default());
        let loops = Arc::new(LoopBook::default());
        let mut core = crate::platform::ports::CoreServices::new(Arc::new(SilentModel));
        core.goals = goals.clone();
        core.open_loops = loops.clone();
        (Arc::new(core), goals, loops)
    }

    /// v2 的 `goal → open_loop`：目标一立，就有一条跟踪它的交代（1:1），
    /// 而且带着 `goal:<id>` 去重键——同一个目标反复派生只会得到一条。
    #[tokio::test]
    async fn starting_a_goal_also_creates_its_tracking_open_loop() {
        let sender = PersonId::new();
        let input = input_for(message_event(sender, ConversationId::new()), Vec::new());
        let (services, _goals, _loops) = services();
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let mut reducer = StateReducer::new(Some(services.clone()), &mut cognitive, &affect);
        let draft = crate::GoalDraft::new(
            Owner::Person(sender),
            crate::GoalKind::FollowUp,
            "问她体检结果",
        )
        .expect("bounded goal draft");

        let applied = reducer
            .apply_all(
                &[StateUpdateProposal::StartGoal { draft }],
                &turn_writes(&input, sender),
            )
            .await
            .expect("starting a goal writes both books");
        assert_eq!(applied, 1);

        let goals = services
            .goals
            .list(&Owner::Person(sender), 8)
            .await
            .expect("goal list");
        assert_eq!(goals.len(), 1, "目标落库了");
        let listed = services
            .open_loops
            .list(&Owner::Person(sender), 8)
            .await
            .expect("open loop list");
        assert_eq!(listed.len(), 1, "目标派生了一条跟踪用的交代");
        assert_eq!(
            listed[0].dedupe_key(),
            Some(format!("goal:{}", goals[0].id()).as_str())
        );
    }

    /// 目标取消之后，那条跟踪用的交代不该继续活着——否则她会一直被叫回来做
    /// 一件她已经决定不做的事。
    #[tokio::test]
    async fn cancelling_a_goal_also_cancels_its_tracking_open_loop() {
        let sender = PersonId::new();
        let input = input_for(message_event(sender, ConversationId::new()), Vec::new());
        let (services, _goals, loops) = services();
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let mut reducer = StateReducer::new(Some(services.clone()), &mut cognitive, &affect);
        let draft = crate::GoalDraft::new(
            Owner::Person(sender),
            crate::GoalKind::Project,
            "把海报画完",
        )
        .expect("bounded goal draft");
        let turn = turn_writes(&input, sender);
        reducer
            .apply_all(&[StateUpdateProposal::StartGoal { draft }], &turn)
            .await
            .expect("goal starts");
        let goal_id = services
            .goals
            .list(&Owner::Person(sender), 8)
            .await
            .expect("goal list")[0]
            .id();

        reducer
            .apply_all(
                &[StateUpdateProposal::CancelGoal {
                    goal_id,
                    owner: Owner::Person(sender),
                }],
                &turn,
            )
            .await
            .expect("goal cancels");

        let tracking = services
            .open_loops
            .list(&Owner::Person(sender), 8)
            .await
            .expect("open loop list");
        assert_eq!(tracking.len(), 1);
        assert_eq!(
            loops.cancelled.lock().expect("cancel book lock").as_slice(),
            &[tracking[0].id()],
            "取消目标要把它的跟踪条一并取消"
        );
    }

    /// 由提案触发的迁移也要留下差分：`SetTopic` 走 `CognitiveState::apply`，
    /// 它返回的状态差分以前在落库路径上被丢掉，`transition_log` 里是空的。
    #[tokio::test]
    async fn a_proposal_driven_transition_reports_its_state_changes() {
        let sender = PersonId::new();
        let conversation = ConversationId::new();
        let input = input_for(message_event(sender, conversation), Vec::new());
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let mut reducer = StateReducer::new(None, &mut cognitive, &affect);
        let applied = reducer
            .apply_all(
                &[StateUpdateProposal::SetTopic {
                    conversation_id: conversation,
                    topic: "换个话题".to_owned(),
                }],
                &turn_writes(&input, sender),
            )
            .await
            .expect("setting a topic is a valid write");
        assert_eq!(applied, 1);
        let changes = reducer.into_changes();
        assert!(
            !changes.is_empty(),
            "话题迁移要产出状态差分，否则 transition_log 里永远看不到它"
        );
        assert!(
            changes
                .iter()
                .any(|change| matches!(change, crate::StateChange::Working { .. })),
            "改话题落在工作状态上：{changes:?}"
        );
    }

    /// 一条预测误差（社交域：到点了没来）。
    fn a_missed_expectation(now: DateTime<Utc>) -> crate::PredictionError {
        let mut expectation = crate::world_model::Expectation::new(
            crate::ActionId::new(),
            crate::world_model::ExpectedEventPattern::EventType(crate::EventType::MessageReceived),
            0.8,
            Some(now),
        );
        expectation.status = crate::world_model::ExpectationStatus::Expired;
        let resolved = crate::world_model::ResolvedExpectation {
            expectation,
            status: crate::world_model::ExpectationStatus::Expired,
            scope: crate::ExecutiveScope::Global,
        };
        crate::PredictionError::from_resolved(
            &resolved,
            None,
            now,
            crate::ExpectationTuning::default(),
        )
        .expect("逾期是一条误差")
    }

    /// v2 指名的那一跳：**状态转换把预测误差转化为状态变化**（`StateCause::Prediction`）。
    #[tokio::test]
    async fn a_prediction_miss_becomes_a_state_change_here() {
        struct PredictionPorts;
        impl crate::AffectStore for PredictionPorts {
            fn get<'a>(&'a self, _: PersonId) -> crate::AffectStoreFuture<'a, AffectState> {
                Box::pin(async { Ok(AffectState::default()) })
            }
            fn set<'a>(
                &'a self,
                _: PersonId,
                state: AffectState,
            ) -> crate::AffectStoreFuture<'a, AffectState> {
                Box::pin(async move { Ok(state) })
            }
        }
        impl crate::RelationStore for PredictionPorts {
            fn get<'a>(
                &'a self,
                _: PersonId,
            ) -> crate::RelationStoreFuture<'a, Option<RelationState>> {
                Box::pin(async { Ok(None) })
            }
            fn set<'a>(
                &'a self,
                _: RelationState,
            ) -> crate::RelationStoreFuture<'a, RelationState> {
                Box::pin(async { panic!("a prediction must not create a relation") })
            }
        }
        let sender = PersonId::new();
        let now = Utc::now();
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let services = CoreServices::with_model(SilentModel)
            .with_affect(Arc::new(PredictionPorts))
            .with_relations(Arc::new(PredictionPorts));
        let mut reducer = StateReducer::new(Some(Arc::new(services)), &mut cognitive, &affect);
        let mut pending = PendingPredictionMiss::new(a_missed_expectation(now));

        reducer
            .apply_prediction_miss(sender, &mut pending)
            .await
            .expect("affect commits");
        reducer
            .apply_prediction_miss(sender, &mut pending)
            .await
            .expect("an absent relation stays absent");
        assert!(pending.is_complete());
        let changes = reducer.into_changes();
        assert!(
            !changes.is_empty(),
            "社交域的误差应当改到状态上（工具域才什么都不改）"
        );
        assert!(
            changes.iter().any(|change| matches!(
                change,
                crate::StateChange::Affect {
                    cause: crate::StateCause::Prediction,
                    ..
                }
            )),
            "这一跳要留下 `StateCause::Prediction` 的差分：{changes:?}"
        );
    }

    /// 积压读数越过门槛时，要真的落到状态上（v2：状态转换把预测误差转化为状态变化）。
    ///
    /// 这是 P6 追加的那条规则：账本压力不是某一条落空，它没有落点也没有方向，
    /// 所以只做一件事——她整体上更不安一点（效价往下、唤醒往上）。
    #[tokio::test]
    async fn unsettled_pressure_above_the_onset_moves_affect() {
        let sender = PersonId::new();
        let input = input_for(message_event(sender, ConversationId::new()), Vec::new());
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let before = cognitive.affect();
        let mut reducer = StateReducer::new(None, &mut cognitive, &affect);
        let mut turn = turn_writes(&input, sender);
        turn.prediction_pressure = 0.9;

        let applied = reducer
            .apply_all(&[], &turn)
            .await
            .expect("积压读数是纯计算");
        assert_eq!(applied, 0, "没有提案，写进去的条数就是 0");
        let changes = reducer.into_changes();
        let moved = changes
            .iter()
            .find_map(|change| match change {
                crate::StateChange::Affect {
                    cause,
                    before,
                    after,
                } => Some((cause, before, after)),
                _ => None,
            })
            .expect("越过门槛的积压要产出情绪差分");
        assert_eq!(*moved.0, crate::StateCause::Prediction, "它与落空同族");
        assert!(moved.2.valence < moved.1.valence, "效价往下");
        assert!(moved.2.arousal > moved.1.arousal, "唤醒往上");
        assert!(
            moved.2.valence < before.valence,
            "而且要真的比这一轮开始时更低：{before:?} → {:?}",
            moved.2
        );
    }

    /// **门槛之下一个字段都不动**——这是"不把同一批落空算两次"的守门。
    ///
    /// 平常那种"一条预期落空"已经由域内解释改过情绪了；如果这里不看门槛也跟着改，
    /// 同一件事就会被计两遍（强度与衰减都会变）。
    #[tokio::test]
    async fn unsettled_pressure_below_the_onset_changes_nothing() {
        let sender = PersonId::new();
        let input = input_for(message_event(sender, ConversationId::new()), Vec::new());
        let mut cognitive = cognitive_state();
        let affect = AffectTransition::default();
        let mut reducer = StateReducer::new(None, &mut cognitive, &affect);
        let mut turn = turn_writes(&input, sender);
        turn.prediction_pressure = 0.1;

        reducer
            .apply_all(&[], &turn)
            .await
            .expect("积压读数是纯计算");
        assert!(
            reducer.into_changes().is_empty(),
            "门槛之下不该有任何状态变化"
        );
    }
}
