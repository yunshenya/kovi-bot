//! 认知状态聚合与**唯一**的状态迁移入口。
//!
//! # 为什么要有这一层
//!
//! 在此之前，"她现在是什么状态"散在好几处，而且每一处的更新方式都不一样：
//! `WorkingState::observe` 就地改工作状态；情绪由宿主直接调
//! `planner::evolve_interaction_state` / `apply_interaction_cues` /
//! `drift_affect_state` 再写回端口；关系同理。于是"她为什么是这个状态"要翻好几处
//! 代码，而且没有任何一处能回答"这一轮到底改了什么"。
//!
//! 这一层把那条链路收成一个方向：
//!
//! ```text
//! Event → Perception(AttentionResult) → StateTransition → CognitiveState → 后续认知过程
//! ```
//!
//! **状态更新的合法路径**：
//!
//! 1. [`CognitiveState::propose_person_state`]——**演化的唯一算法所在地**：一条
//!    [`StateInput`] 在「她自己那份状态」（情绪 + 关系）上提出什么改动，只在这里
//!    回答一次。它只算，不落库、不改聚合。
//! 2. [`CognitiveState::apply`] / [`transition`]——内存路径的一次**演化**：拿上一条
//!    算出来的意图落到聚合上，产出 [`StateChange`] 记录，说明"发生了什么、把哪一项
//!    从什么改成了什么"；
//! 3. `hydrate_*`——一次**注水**，把端口里读回来的权威值取回聚合。它不产生
//!    `StateChange`，因为它不是演化。
//! 4. `record_committed_*`——**落库路径**的收口：`StateReducer` 拿第 1 步的意图去写
//!    端口，再按**回执**同步工作副本并记录实际变更及其来源；失败的写入不能走这条路。
//!    两条路径共用第 1 步，所以它们不可能"各算一套、慢慢漂开"。
//!
//! 聚合的字段是私有的，外部只能读。
//!
//! # 不放进来的东西
//!
//! 端口与基础设施**不属于**认知状态：`MemoryStore`、数据库连接、模型客户端、
//! 运行时调度器、各种账本（预期/校准/痕迹）都不在这里。这里的判据是
//! "**能由 `old_state + 输入` 重新算出来的东西**"，持久化与 I/O 不满足它。
//!
//! # 复用的是既有演化，不是新写一套
//!
//! [`CognitiveState::propose_person_state`] 每一支都直接调用已经成熟的那个函数：
//! 消息结构走 [`crate::evolve_interaction_state`]，语义线索走
//! [`crate::apply_interaction_cues`]，情绪各支走 [`AffectTransition::evolve`]，
//! 预测误差的关系那一半走 `prediction_tension_nudge`；时间流逝走
//! [`crate::drift_affect_state_with`] 与 [`crate::drift_relation_state`]，事件观察走
//! [`WorkingState::observe`]。这一层只负责"什么时候按什么顺序调用它们、以及把结果
//! 记下来"。

use crate::executive::plan::{
    AffectInfluence, AffectState, AffectTransition, AffectTuning, InteractionCueValidationError,
    InteractionCues, RelationState, apply_interaction_cues, drift_affect_state_with,
    drift_relation_state, evolve_interaction_state,
};
use crate::identity::{ConversationId, EventId, OpenLoopId, PersonId};
use crate::perception::attention::{AttentionDisposition, AttentionReason, AttentionResult};
use crate::perception::event::{MessageReceivedEvent, WorldEvent};
use crate::prediction::PredictionError;
use crate::state::working::{StateUpdate, WorkingState, WorkingStateConfig, WorkingStateError};
use crate::state::working_memory::{PlannerWorkingMemory, WorkingAttempt, WorkingObservation};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::time::Duration;
use thiserror::Error;

/// 一次迁移最多产生多少条变更记录。
///
/// 变更记录是给人看的诊断面，不是账本：一次迁移最多动四项（注意、情绪、关系、
/// 工作状态），留一点余量即可。
pub const MAX_STATE_CHANGES: usize = 8;

/// [`StateTransition::describe`] 的输出长度上限。
pub const MAX_TRANSITION_DESCRIBE_CHARS: usize = 240;

/// 这次变更**因为什么**发生。
///
/// 只是一个标签：它让诊断面能回答"这一轮是谁改的"，而不必把带引用的
/// [`StateInput`] 存下来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StateCause {
    /// 只有时间流逝，没有任何事件。
    Elapsed,
    /// 一条世界事件被观察。
    Event,
    /// 一条入站消息的**结构**信号。
    Message,
    /// 宿主那一次语义理解的结果。
    Cues,
    /// 现实与某一条预期差了这一段（预测误差落到状态上）。
    Prediction,
    /// 一趟任务的工作记忆被更新（试过什么、要做什么）。
    Task,
    /// 一趟任务结束，它的工作记忆被丢掉。
    TaskEnded,
    /// 一个模型提议被采纳、落进状态（改话题、清掉已了结的未完成引用）。
    ///
    /// 与 [`Self::Event`] 分开：这一支没有"发生了一件事"，是宿主那一次理解主动提的
    /// 改写，诊断面上必须能区分"世界推着变"与"她决定这么记"。
    Proposal,
    /// 数据擦除控制路径要求清掉某个范围的痕迹。
    ///
    /// 它不是一次演化（没有任何输入推着状态变），但确实改了状态，所以也要留痕。
    Erasure,
}

impl StateCause {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Elapsed => "elapsed",
            Self::Event => "event",
            Self::Message => "message",
            Self::Cues => "cues",
            Self::Prediction => "prediction",
            Self::Task => "task",
            Self::TaskEnded => "task_ended",
            Self::Proposal => "proposal",
            Self::Erasure => "erasure",
        }
    }
}

/// 注意力的**持久**部分。
///
/// 只放"没有别的地方存"的东西：连续多少条事件没被真正注意到、累计注意到多少条。
///
/// **最近一次判定不在这里**：`WorkingState` 记的每条事件自带
/// [`AttentionDisposition`]（见 `working_state::CompactEvent::disposition`），
/// 聚合经 [`CognitiveState::last_attention`] 直接读它——再存一份就是第二个 owner。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AttentionState {
    unattended_streak: u32,
    attended_total: u64,
}

impl AttentionState {
    /// 连续未被真正注意到（`Ignore` / `ObserveOnly`）的条数。
    #[must_use]
    pub const fn unattended_streak(self) -> u32 {
        self.unattended_streak
    }

    /// 累计被真正注意到（`Attend` / `MustHandle`）的条数。
    #[must_use]
    pub const fn attended_total(self) -> u64 {
        self.attended_total
    }

    fn record(&mut self, attended: bool) {
        if attended {
            self.unattended_streak = 0;
            self.attended_total = self.attended_total.saturating_add(1);
        } else {
            self.unattended_streak = self.unattended_streak.saturating_add(1);
        }
    }
}

/// 运行状态（认知负荷）。
///
/// 只记状态机自己的账：迁移了几次、上一次是什么时候、因为什么、累计演进过多久。
/// **它不是第二个 `arousal`**——唤醒度是情绪的一维（[`AffectState::arousal`]），
/// 这里记的是"这台状态机跑了多久、最近动过没有"。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CognitiveLoad {
    transitions: u64,
    last_transition_at: Option<DateTime<Utc>>,
    last_cause: Option<StateCause>,
    elapsed_millis: u64,
}

impl CognitiveLoad {
    /// 这个聚合被应用过多少次迁移。
    #[must_use]
    pub const fn transitions(self) -> u64 {
        self.transitions
    }

    /// 最后一次迁移的时刻。
    #[must_use]
    pub const fn last_transition_at(self) -> Option<DateTime<Utc>> {
        self.last_transition_at
    }

    /// 最后一次迁移因为什么。
    #[must_use]
    pub const fn last_cause(self) -> Option<StateCause> {
        self.last_cause
    }

    /// 累计演进过多少时间（只统计 [`StateInput::Elapsed`] 那一支）。
    #[must_use]
    pub const fn elapsed_millis(self) -> u64 {
        self.elapsed_millis
    }

    fn advance(&mut self, now: DateTime<Utc>, cause: StateCause, elapsed: Duration) {
        self.transitions = self.transitions.saturating_add(1);
        self.last_transition_at = Some(now);
        self.last_cause = Some(cause);
        self.elapsed_millis = self
            .elapsed_millis
            .saturating_add(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    }
}

/// 一次状态迁移的输入。
///
/// 每一项都是**发生了什么**，不是"把某个值改成多少"——所以
/// `valence = -0.3` 这种写法在类型上就写不出来，它必须先说清是哪一类动因。
#[derive(Debug, Clone, Copy)]
pub enum StateInput<'a> {
    /// 只有时间流逝，没有任何事件。
    Elapsed { elapsed: Duration },
    /// 一条世界事件，以及知觉给出的注意判定。
    Event {
        event: &'a WorldEvent,
        attention: AttentionResult,
    },
    /// 一条入站消息的**结构**信号（长短、标点、私聊还是群聊、有没有要求她停）。
    ///
    /// 语义那一半在 [`StateInput::Cues`]：两边各写一次，不重复计入。
    Message { message: &'a MessageReceivedEvent },
    /// 宿主那一次语义理解的结果。
    Cues {
        person_id: PersonId,
        cues: InteractionCues,
    },
    /// 一条预测误差落到状态上。
    ///
    /// 误差本身是**事实**，这一支负责把它交给**域内解释**：先问这个域许碰什么
    /// （[`crate::PredictionDomain::moves_affect`] / [`crate::PredictionDomain::moves_relation`]），
    /// 再问碰多少。工具超时是工具的事，不是"她今天不顺"——域这一层就是那道闸，
    /// 没有它，所有误差都会走进同一条解释、把情绪与关系一起改掉。
    PredictionMiss {
        error: &'a PredictionError,
        /// 这条预期关于谁。只有它与聚合当前的关系对象是同一个人时，才可能落到
        /// 关系上；`None` 表示"找不到落点"，那时误差照样算数，但不改某个人的关系。
        person_id: Option<PersonId>,
        /// 情绪那一支的判据表。它是这次输入的属性，不是聚合的状态：
        /// "她多容易被现实改变"与"她现在什么状态"是两件事。
        transition: AffectTransition,
    },
    /// 一个模型提议被采纳：把这个会话的当前话题定下来。
    ///
    /// 主题借用进来而不是拿走一个 `String`：`StateInput` 是逐轮传下去的瞬时值，
    /// 让它 `Copy` 比让它持有堆内存更省事，也更难被误存起来。
    /// **账本里积压的未消化误差**（P6 追加的那条规则：压力越过门槛就落到状态上）。
    ///
    /// 与 [`Self::PredictionMiss`] 分开：那一条有落点、有方向、过域内解释的闸门；
    /// 这一格只有总量读数。门槛与映射都在 [`AffectTransition`] 的参数表里，
    /// 这里只负责把读数递进去。
    PredictionPressure { pressure: f32 },
    /// 她自己（模型）提出的情绪更新。
    ///
    /// 它**不是**"把情绪设成这个值"，而是一次有界的靠拢：走同一条混合公式，
    /// 于是它和别的动因是相加关系，而不是"后者盖前者"。
    ///
    /// 判据表随输入带进来，与 [`Self::PredictionMiss`] 同一个理由：它是**这次输入的
    /// 属性**，不是聚合的状态。
    Deliberate {
        affect: AffectState,
        transition: AffectTransition,
    },
    SetTopic {
        conversation_id: ConversationId,
        topic: &'a str,
    },
    /// 一个模型提议被采纳：一条持久的未完成事项已经了结。
    ///
    /// 持久化那一侧由端口负责（`OpenLoopStore::resolve`）；这里只管把**工作副本**里
    /// 已经陈旧的引用清掉，免得下一轮又照着它去提一件早就做完的事。
    ResolveOpenLoop { open_loop_id: OpenLoopId },
}

impl StateInput<'_> {
    #[must_use]
    pub const fn cause(&self) -> StateCause {
        match self {
            Self::Elapsed { .. } => StateCause::Elapsed,
            Self::Event { .. } => StateCause::Event,
            Self::Message { .. } => StateCause::Message,
            Self::Cues { .. } => StateCause::Cues,
            Self::PredictionMiss { .. } => StateCause::Prediction,
            Self::PredictionPressure { .. } => StateCause::Prediction,
            Self::Deliberate { .. } => StateCause::Proposal,
            Self::SetTopic { .. } | Self::ResolveOpenLoop { .. } => StateCause::Proposal,
        }
    }
}

/// 一次演化落在**哪一份**「她自己那份状态」上。
///
/// 为什么显式传、而不是让算法直接读聚合自己：两条路的基态来源本来就不一样。
/// 内存路径（[`CognitiveState::apply`]）用聚合当前值；落库路径必须用**此刻端口里
/// 那一份**——语义理解可能在别的证据到账之后才回来，拿回合开始时的快照当基态，
/// 会把中间到账的那几笔抹掉（见 `StateReducer::apply_cues`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PersonStateBase {
    /// 情绪基态。
    pub affect: AffectState,
    /// 关系基态；`None` 表示这一轮没有落点人。
    pub relation: Option<RelationState>,
}

/// 一条输入对「她自己那份状态」提出的改动：**意图，不是已落库的事实**。
///
/// 它只回答"从什么变成什么"，不碰端口、不改聚合。落库由 `StateReducer` 做，
/// 写成功之后再由**回执**调 `record_committed_*` 收口——所以库里那一份永远是权威，
/// 而两条路径（内存 / 落库）用的是同一个 [`CognitiveState::propose_person_state`]。
///
/// `Some` 的语义是"这条输入要写这一格"（落库路径据此决定发不发这一次写），
/// 不是"这一格真的变了"；前后相等的格子照样是 `Some`，只是不产生 [`StateChange`]。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PersonStateProposal {
    /// 这条输入的动因（写进 [`StateChange`]）。
    pub cause: StateCause,
    /// 情绪：`(before, after)`。
    pub affect: Option<(AffectState, AffectState)>,
    /// 关系：`(before, after)`。
    ///
    /// `before` 一定与 `after` 是**同一个人**：拿聚合里别人的那一行当改前值，
    /// 会记下一次并不存在的迁移。
    pub relation: Option<(RelationState, RelationState)>,
}

impl PersonStateProposal {
    /// 这条输入一格都不动。
    #[must_use]
    pub const fn none(cause: StateCause) -> Self {
        Self {
            cause,
            affect: None,
            relation: None,
        }
    }

    /// 这条输入要写情绪那一格。
    #[must_use]
    pub const fn writes_affect(&self) -> bool {
        self.affect.is_some()
    }

    /// 这条输入要写关系那一格。
    #[must_use]
    pub const fn writes_relation(&self) -> bool {
        self.relation.is_some()
    }
}

/// 一趟任务的工作记忆可以收到的三种更新。
///
/// 它们**都没有失败模式**：不校验、不碰端口、不依赖时钟。所以它们不走
/// [`CognitiveState::apply`] 那条返回 `Result` 的路——用一个永远不为 `Err` 的
/// `Result` 包着，只会让每个调用方养成吞错误的习惯（`let _ = ...`）。
#[derive(Debug, Clone)]
pub enum TaskUpdate<'a> {
    /// 一条预期的结算结果（如期 / 逾期 / 被违反 / 被撤回）。
    Observation(WorkingObservation),
    /// 这一轮真的试过的那些调用。
    Attempts(&'a [WorkingAttempt]),
    /// 这趟任务是为了什么。**第一次说的话算数**，后来的不覆盖。
    Goal(&'a str),
    /// 这一轮她想到的事（[`crate::thought`]）。**它只进工作记忆，不进动作。**
    Thoughts(&'a crate::thought::ThoughtSet),
}

/// [`StateChange::Task`] 里的那一个标签：这一次是哪种更新。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskChangeKind {
    Observation,
    Attempts,
    Goal,
    Thoughts,
}

impl TaskChangeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observation => "observation",
            Self::Attempts => "attempts",
            Self::Goal => "goal",
            Self::Thoughts => "thoughts",
        }
    }
}

/// 一次原子变更的记录。
///
/// 这是"一次迁移可以被观察"的载体：它同时给出了**改了什么**与**从什么改成什么**，
/// 而且不持有任何引用，可以原样存进诊断面。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StateChange {
    /// 时间流逝带来的漂移。
    Elapsed {
        seconds: i64,
        affect_before: AffectState,
        affect_after: AffectState,
    },
    /// 注意判定被记下。
    Attention {
        disposition: AttentionDisposition,
        reason: AttentionReason,
        salience: u8,
        attended: bool,
        unattended_streak: u32,
    },
    /// 情绪被某类动因改动。
    Affect {
        cause: StateCause,
        before: AffectState,
        after: AffectState,
    },
    /// 关系被改动。
    Relation {
        cause: StateCause,
        before: RelationState,
        after: RelationState,
    },
    /// 工作状态被改动。
    ///
    /// 带上完整的 [`StateUpdate`] 而不是几个字段：运行时要把这份更新原样交给
    /// 宿主（`RuntimeObservation.state`），重新拼一个只会多出一处会失同步的写法。
    ///
    /// `cause` 显式带着：这一支有两个来源（观察到事件、采纳模型提议），写死成
    /// [`StateCause::Event`] 会让诊断面把"她决定改了话题"报成"世界发生了一件事"。
    Working {
        cause: StateCause,
        update: StateUpdate,
        global_events: usize,
        conversations: usize,
    },
    /// 一条持久未完成事项的了结被反映到工作状态。
    OpenLoopReference {
        open_loop_id: OpenLoopId,
        /// 工作副本里**确实**有这条引用可清吗；没有就是一次空操作，如实记 `false`。
        resolved: bool,
    },
    /// 某个人的痕迹被清洗出工作状态（数据擦除）。
    PersonPurged {
        person_id: PersonId,
        conversations_removed: usize,
    },
    /// 若干会话的痕迹被清洗出工作状态（数据擦除）。
    ConversationsPurged { conversations_removed: usize },
    /// 一趟任务的工作记忆被更新。
    Task {
        root: EventId,
        kind: TaskChangeKind,
        entries: usize,
    },
    /// 一趟任务结束，它的工作记忆被丢掉。
    TaskEnded { root: EventId },
}

impl StateChange {
    #[must_use]
    pub const fn cause(&self) -> StateCause {
        match self {
            Self::Elapsed { .. } => StateCause::Elapsed,
            Self::Attention { .. } => StateCause::Event,
            Self::Affect { cause, .. } => *cause,
            Self::Relation { cause, .. } => *cause,
            Self::Working { cause, .. } => *cause,
            Self::OpenLoopReference { .. } => StateCause::Proposal,
            Self::PersonPurged { .. } | Self::ConversationsPurged { .. } => StateCause::Erasure,
            Self::Task { .. } => StateCause::Task,
            Self::TaskEnded { .. } => StateCause::TaskEnded,
        }
    }
}

/// 她此刻的状态。
///
/// 字段私有：外部只能读，改必须经 [`Self::apply`] 或 `hydrate_*`。
#[derive(Debug, Clone, PartialEq)]
pub struct CognitiveState {
    affect: AffectState,
    relation: Option<RelationState>,
    person_owner: Option<PersonStateOwner>,
    attention: AttentionState,
    load: CognitiveLoad,
    working: WorkingState,
    /// **任务内**的工作记忆，按 trace root 分开：一趟任务试过什么、要做什么。
    ///
    /// 与 `working` 是两件事：`WorkingState` 是"她现在什么状态"（跨任务、按会话），
    /// 这里是"这一趟任务试过什么"（任务终态即丢）。两者都不是基础设施，所以都在
    /// 聚合里；端口、账本、调度器在聚合外。
    tasks: HashMap<EventId, PlannerWorkingMemory>,
}

/// The identity behind the loaded pair, including people without a relation row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PersonStateOwner {
    pub person_id: PersonId,
    pub conversation_id: Option<ConversationId>,
}

impl CognitiveState {
    /// 用一个情绪状态与一份工作状态建起聚合。
    ///
    /// 关系是**可选的**：群聊里的一条事件往往没有"当前对话对象"，硬塞一个默认
    /// 关系进去，会让"她跟这个人什么关系"凭空多出一行零值。
    #[must_use]
    pub fn new(affect: AffectState, working: WorkingState) -> Self {
        Self {
            affect,
            relation: None,
            person_owner: None,
            attention: AttentionState::default(),
            load: CognitiveLoad::default(),
            working,
            tasks: HashMap::new(),
        }
    }

    /// 用默认判据表建一份空状态。测试与"还没有任何历史"的宿主用得上。
    pub fn with_defaults() -> Result<Self, crate::state::working::WorkingStateConfigError> {
        Ok(Self::new(
            AffectState::default(),
            WorkingState::new(WorkingStateConfig::default())?,
        ))
    }

    #[must_use]
    pub const fn affect(&self) -> AffectState {
        self.affect
    }

    #[must_use]
    pub const fn relation(&self) -> Option<RelationState> {
        self.relation
    }

    pub(crate) const fn person_owner(&self) -> Option<PersonStateOwner> {
        self.person_owner
    }

    pub(crate) fn hydrate_person_state(
        &mut self,
        owner: Option<PersonStateOwner>,
        affect: AffectState,
        relation: Option<RelationState>,
    ) {
        self.person_owner = owner;
        self.affect = affect;
        self.relation = relation.filter(|state| {
            owner.is_some_and(|owner| owner.person_id == state.person_id)
                && state.validate().is_ok()
        });
    }

    #[must_use]
    pub const fn attention(&self) -> AttentionState {
        self.attention
    }

    #[must_use]
    pub const fn load(&self) -> CognitiveLoad {
        self.load
    }

    /// 工作状态。**只读**：改它只有两条路——演化经 [`Self::apply`]，
    /// 数据擦除的清洗经 [`Self::purge_person`] / [`Self::purge_conversations`]。
    #[must_use]
    pub const fn working(&self) -> &WorkingState {
        &self.working
    }

    /// 一趟任务的工作记忆。**只读**：改它必须经 [`Self::update_task`]。
    #[must_use]
    pub fn task(&self, root: EventId) -> Option<&PlannerWorkingMemory> {
        self.tasks.get(&root)
    }

    /// 现在有多少趟任务还挂着工作记忆。
    #[must_use]
    pub fn task_count(&self) -> usize {
        self.tasks.len()
    }

    /// 现在挂着的那些任务工作记忆。**只读**，顺序不保证（诊断与测试用）。
    pub fn tasks(&self) -> impl Iterator<Item = &PlannerWorkingMemory> {
        self.tasks.values()
    }

    /// 更新一趟任务的工作记忆。
    ///
    /// 返回这次产生的变更（0 或 1 条）：`Goal` 只在**第一次说话算数**时才算一次
    /// 变更——后来那句想改目的的话不改任何东西，如实不记。
    pub fn update_task(
        &mut self,
        root: EventId,
        update: TaskUpdate<'_>,
        now: DateTime<Utc>,
    ) -> Vec<StateChange> {
        let task = self.tasks.entry(root).or_default();
        let kind = match update {
            TaskUpdate::Observation(observation) => {
                task.record_observation(observation);
                TaskChangeKind::Observation
            }
            TaskUpdate::Attempts(attempts) => {
                task.record_round(attempts);
                TaskChangeKind::Attempts
            }
            TaskUpdate::Goal(goal) => {
                if !task.set_goal_once(goal) {
                    return Vec::new();
                }
                TaskChangeKind::Goal
            }
            TaskUpdate::Thoughts(thoughts) => {
                if task.record_thoughts(thoughts) == 0 {
                    return Vec::new();
                }
                TaskChangeKind::Thoughts
            }
        };
        self.load.advance(now, StateCause::Task, Duration::ZERO);
        vec![StateChange::Task {
            root,
            kind,
            entries: task.len(),
        }]
    }

    /// 一趟任务结束：丢掉它的工作记忆。
    pub fn end_task(&mut self, root: EventId, now: DateTime<Utc>) -> Vec<StateChange> {
        if self.tasks.remove(&root).is_none() {
            return Vec::new();
        }
        self.load
            .advance(now, StateCause::TaskEnded, Duration::ZERO);
        vec![StateChange::TaskEnded { root }]
    }

    /// 最近一次注意判定。
    ///
    /// **从工作状态派生**，不另存一份：`CompactEvent` 已经带着 `disposition`。
    #[must_use]
    pub fn last_attention(&self) -> Option<AttentionDisposition> {
        self.working.latest_event().map(|event| event.disposition)
    }

    /// 注水：把端口里读回来的情绪取回聚合。
    ///
    /// 它**不是一次演化**，所以不产生 [`StateChange`]。端口仍然是持久化的 owner，
    /// 聚合是这一轮的工作副本——两者分工与 `Core 定判据、宿主落库` 同一条规矩。
    pub fn hydrate_affect(&mut self, affect: AffectState) {
        // An unscoped replacement cannot inherit the preceding turn's identity.
        self.person_owner = None;
        self.affect = affect;
    }

    /// 注水：把端口里读回来的关系取回聚合。
    pub fn hydrate_relation(&mut self, relation: Option<RelationState>) {
        self.person_owner = None;
        self.relation = relation.filter(|state| state.validate().is_ok());
    }

    pub(crate) fn record_committed_affect(
        &mut self,
        before: AffectState,
        after: AffectState,
        cause: StateCause,
        now: DateTime<Utc>,
    ) -> Option<StateChange> {
        self.affect = after;
        if before == after {
            return None;
        }
        self.load.advance(now, cause, Duration::ZERO);
        Some(StateChange::Affect {
            cause,
            before,
            after,
        })
    }

    pub(crate) fn record_committed_relation(
        &mut self,
        after: RelationState,
        cause: StateCause,
        now: DateTime<Utc>,
    ) -> Option<StateChange> {
        let before = self
            .relation
            .filter(|state| state.person_id == after.person_id);
        self.relation = Some(after);
        if before == Some(after) {
            return None;
        }
        self.load.advance(now, cause, Duration::ZERO);
        Some(StateChange::Relation {
            cause,
            before: before.unwrap_or_else(|| RelationState::new(after.person_id)),
            after,
        })
    }

    /// 注水：用一份恢复出来的工作状态替换现有的。
    pub fn hydrate_working(&mut self, working: WorkingState) {
        self.working = working;
    }

    /// 清洗：把某个人的痕迹从工作状态里去掉（数据擦除控制路径）。
    ///
    /// 它**不走 [`StateInput`]**，因为它不是一次演化：没有任何输入推着状态变，只有一个
    /// 必须照办的要求（`Event → Perception → StateTransition` 那条主干描述不了它）。
    /// 但改的确实是状态，所以照样返回变更记录、照样进 [`CognitiveLoad`]，只是标记成
    /// [`StateCause::Erasure`]，让诊断面能把它与"世界推着变"分开。
    ///
    /// 返回的是**移除了几个会话快照**；若命中的只是留存在共享会话里的 id 与文本，
    /// 那个数就是 0——清洗确实发生了，而"移除了 0 个会话"也如实。
    pub fn purge_person(
        &mut self,
        person_id: PersonId,
        conversation_ids: &[ConversationId],
        now: DateTime<Utc>,
    ) -> Result<PurgeOutcome, WorkingStateError> {
        let conversations_removed = self
            .working
            .purge_person_domain(person_id, conversation_ids)?;
        if self.person_owner.is_some_and(|owner| {
            owner.person_id == person_id
                || owner
                    .conversation_id
                    .is_some_and(|id| conversation_ids.contains(&id))
        }) || self
            .relation
            .is_some_and(|state| state.person_id == person_id)
        {
            self.hydrate_person_state(None, AffectState::default(), None);
        }
        self.load.advance(now, StateCause::Erasure, Duration::ZERO);
        Ok(PurgeOutcome {
            conversations_removed,
            changes: vec![StateChange::PersonPurged {
                person_id,
                conversations_removed,
            }],
        })
    }

    /// 清洗：把若干会话的痕迹从工作状态里去掉（数据擦除控制路径）。
    pub fn purge_conversations(
        &mut self,
        conversation_ids: &[ConversationId],
        now: DateTime<Utc>,
    ) -> Result<PurgeOutcome, WorkingStateError> {
        let conversations_removed = self.working.purge_conversation_domains(conversation_ids)?;
        if self
            .person_owner
            .and_then(|owner| owner.conversation_id)
            .is_some_and(|id| conversation_ids.contains(&id))
        {
            self.hydrate_person_state(None, AffectState::default(), None);
        }
        self.load.advance(now, StateCause::Erasure, Duration::ZERO);
        Ok(PurgeOutcome {
            conversations_removed,
            changes: vec![StateChange::ConversationsPurged {
                conversations_removed,
            }],
        })
    }

    /// 就地应用一次迁移，返回这次改了哪些东西。
    ///
    /// 这是演化唯一被允许的写法：状态只从 [`StateInput`] 说的那件事推出来，
    /// 而不是由别的模块伸手进来改某一格。
    pub fn apply(
        &mut self,
        input: StateInput<'_>,
        now: DateTime<Utc>,
        tuning: AffectTuning,
    ) -> Result<Vec<StateChange>, StateTransitionError> {
        Ok(self.step(input, now, tuning)?.changes)
    }

    /// 观察一条事件：`Event → StateTransition → CognitiveState` 那条主干。
    ///
    /// 比 [`Self::apply`] 多返回一份 [`StateUpdate`]：运行时要把"这一条事件把哪一个
    /// 会话推进到第几版"原样交给宿主，那是对外可观察的契约，不能在聚合里被吃掉。
    /// 错误类型就是这一支真会产生的那个：**不返回一个它不可能产生的 `Cue` 变体**，
    /// 调用方因此不用写一个"其实永远不会走到"的分支。
    pub fn observe_event(
        &mut self,
        event: &WorldEvent,
        attention: AttentionResult,
        now: DateTime<Utc>,
        tuning: AffectTuning,
    ) -> Result<(StateUpdate, Vec<StateChange>), WorkingStateError> {
        match self.step(StateInput::Event { event, attention }, now, tuning) {
            Ok(outcome) => {
                // 事件那一支必然产生一条 `Working` 记录：`WorkingState::observe` 成功
                // 就一定有一份 `StateUpdate`。这是同文件内的结构事实（有单测钉着），
                // 所以不假装能优雅降级——给 `StateUpdate` 编一个 `Default` 只会造出
                // 一份"v0 的假更新"。
                let update = outcome
                    .working
                    .expect("event transition always yields a working-state update");
                Ok((update, outcome.changes))
            }
            Err(StateTransitionError::Working(error)) => Err(error),
            // 结构上不可达：`Event` 那一支根本不解码语义线索。
            Err(StateTransitionError::Cue(_)) => {
                unreachable!("an event transition cannot fail on interaction cues")
            }
        }
    }

    /// **演化算法的唯一所在地。**
    ///
    /// 一条输入在「她自己那份状态」（情绪 + 关系）上提出什么改动，只在这里回答一次：
    /// 内存路径（[`Self::apply`]）拿它的结果改聚合，落库路径（`StateReducer`）拿它的
    /// 结果写端口。于是"两条路各写一套、慢慢漂开"在结构上不再可能——要盯的判据是
    /// 这一个函数，而不是两处各自的结果。
    ///
    /// 它**只算**：不碰端口、不改聚合、不推进负载。`Some` 的语义是"这条输入要写这一
    /// 格"，前后相等也照样是 `Some`（那只说明这一次写没有产生变化，不代表这一步不该
    /// 发生）；落库路径据此决定发不发那一次写。
    ///
    /// 不在这条通道上的输入原样返回 [`PersonStateProposal::none`]。这里**不留 `_`
    /// 兜底**：新增一个变体时编译器会拦在这里，逼着人当场判一遍"它动的是不是她自己
    /// 那份状态"。
    pub fn propose_person_state(
        &self,
        input: StateInput<'_>,
        base: PersonStateBase,
    ) -> Result<PersonStateProposal, StateTransitionError> {
        let cause = input.cause();
        match input {
            StateInput::Message { message } => {
                let evolution = evolve_interaction_state(message, base.relation, base.affect);
                Ok(PersonStateProposal {
                    cause,
                    affect: Some((base.affect, evolution.affect)),
                    // 之前没有关系时，"改前"要如实写成那个人的零值，不能拿"改后"顶替，
                    // 也不能拿聚合里**别人**的那一行顶替——那会记下一次并不存在的迁移。
                    relation: Some((
                        base.relation
                            .filter(|state| state.person_id == evolution.relation.person_id)
                            .unwrap_or_else(|| RelationState::new(evolution.relation.person_id)),
                        evolution.relation,
                    )),
                })
            }
            StateInput::Cues { person_id, cues } => {
                let evolution = apply_interaction_cues(person_id, base.relation, base.affect, cues)
                    .map_err(StateTransitionError::Cue)?;
                // 这条通道**只改情绪**（见 `apply_interaction_cues` 的文档）：关系那五维
                // 各自只有一个写者，语义 cues 不在其中，所以这里不产出关系那一格。
                Ok(PersonStateProposal {
                    cause,
                    affect: Some((base.affect, evolution.affect)),
                    relation: None,
                })
            }
            StateInput::PredictionMiss {
                error,
                person_id,
                transition,
            } => {
                // **域内解释分两步：先问这个域许碰什么，再问碰多少。**
                // 第一步就是下面那两个 `moves_*` 闸门；它才是"预测误差不是全局扣分器"
                // 的落点——叫的工具没回话，不该改她的心情，也不该改她跟谁的关系。
                let affect = if error.domain.moves_affect() {
                    let relationship = person_id.and_then(|person_id| {
                        base.relation
                            .filter(|relation| relation.person_id == person_id)
                    });
                    Some((
                        base.affect,
                        transition.evolve(
                            base.affect,
                            &[AffectInfluence::PredictionMiss {
                                error,
                                relationship,
                            }],
                        ),
                    ))
                } else {
                    None
                };
                let relation = if error.domain.moves_relation() {
                    base.relation
                        .filter(|relation| person_id == Some(relation.person_id))
                        .map(|relation| {
                            // **方向的符号要翻一次。** 误差里 `direction < 0` 是"比预期差"，
                            // 而关系证据里 `> 0` 才是"不友好"（见 `relation_evidence_nudge`
                            // 的符号约定）。两套约定各自都对，直接相乘会让"等的人没来"变成
                            // 一次温暖——所以共享的 prediction_tension_nudge 必须显式取反，
                            // 并由单测钉住。
                            //
                            // 只动张力，不动好感与信任：一条没被兑现的预期是"这件事还悬着"
                            // 的证据，不是"这个人有恶意"的证据。让迟到压低信任，会让"他很忙"
                            // 与"他不在乎"变得无法区分——那是另一个判据的事。
                            let nudge =
                                crate::state::relation::prediction_tension_nudge(error, relation);
                            let mut next = relation;
                            if let Some(pull) = nudge.tension {
                                next.tension = pull.apply(relation.tension);
                            }
                            (relation, next)
                        })
                } else {
                    None
                };
                Ok(PersonStateProposal {
                    cause,
                    affect,
                    relation,
                })
            }
            StateInput::PredictionPressure { pressure } => Ok(PersonStateProposal {
                cause,
                affect: Some((
                    base.affect,
                    AffectTransition::default().evolve(
                        base.affect,
                        &[AffectInfluence::UnsettledPressure { pressure }],
                    ),
                )),
                relation: None,
            }),
            StateInput::Deliberate { affect, transition } => Ok(PersonStateProposal {
                cause,
                affect: Some((
                    base.affect,
                    transition.evolve(base.affect, &[AffectInfluence::Deliberate(affect)]),
                )),
                relation: None,
            }),
            StateInput::Elapsed { .. }
            | StateInput::Event { .. }
            | StateInput::SetTopic { .. }
            | StateInput::ResolveOpenLoop { .. } => Ok(PersonStateProposal::none(cause)),
        }
    }

    /// 内存路径的收口：把 [`Self::propose_person_state`] 算出来的意图落到聚合上。
    ///
    /// 落库路径**不用它**——那边以端口**回执**为准（`record_committed_*`）：库可能不
    /// 照单全收（它会保留证据拥有的那几列），只有回执才算数。
    fn apply_person_state_proposal(
        &mut self,
        proposal: PersonStateProposal,
        changes: &mut Vec<StateChange>,
    ) {
        if let Some((before, after)) = proposal.affect {
            self.affect = after;
            if before != after {
                changes.push(StateChange::Affect {
                    cause: proposal.cause,
                    before,
                    after,
                });
            }
        }
        if let Some((before, after)) = proposal.relation {
            self.relation = Some(after);
            if before != after {
                changes.push(StateChange::Relation {
                    cause: proposal.cause,
                    before,
                    after,
                });
            }
        }
    }

    fn step(
        &mut self,
        input: StateInput<'_>,
        now: DateTime<Utc>,
        tuning: AffectTuning,
    ) -> Result<StepOutcome, StateTransitionError> {
        let cause = input.cause();
        let mut changes = Vec::new();
        let mut working_update = None;
        let elapsed = match input {
            StateInput::Elapsed { elapsed } => {
                let affect_before = self.affect;
                self.affect = drift_affect_state_with(self.affect, elapsed, tuning);
                if let Some(relation) = self.relation {
                    let drifted = drift_relation_state(relation, elapsed);
                    if drifted != relation {
                        changes.push(StateChange::Relation {
                            cause,
                            before: relation,
                            after: drifted,
                        });
                    }
                    self.relation = Some(drifted);
                }
                if self.affect != affect_before {
                    changes.push(StateChange::Affect {
                        cause,
                        before: affect_before,
                        after: self.affect,
                    });
                }
                changes.insert(
                    0,
                    StateChange::Elapsed {
                        seconds: i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX),
                        affect_before,
                        affect_after: self.affect,
                    },
                );
                elapsed
            }
            StateInput::Event { event, attention } => {
                let update = self
                    .working
                    .observe(event, attention)
                    .map_err(StateTransitionError::Working)?;
                let attended = attention.should_invoke_planner();
                self.attention.record(attended);
                changes.push(StateChange::Attention {
                    disposition: attention.disposition,
                    reason: attention.reason,
                    salience: attention.salience,
                    attended,
                    unattended_streak: self.attention.unattended_streak(),
                });
                changes.push(StateChange::Working {
                    cause,
                    update,
                    global_events: self.working.global_event_count(),
                    conversations: self.working.conversation_count(),
                });
                working_update = Some(update);
                Duration::ZERO
            }
            StateInput::Message { .. }
            | StateInput::Cues { .. }
            | StateInput::PredictionMiss { .. }
            | StateInput::PredictionPressure { .. }
            | StateInput::Deliberate { .. } => {
                // **演化只有这一处实现。** 这一支不再自己算，而是问
                // `propose_person_state` 要一份意图，再落到聚合上；落库路径
                // 问的是同一个函数，只是改用**回执**收口。
                let proposal = self.propose_person_state(
                    input,
                    PersonStateBase {
                        affect: self.affect,
                        relation: self.relation,
                    },
                )?;
                self.apply_person_state_proposal(proposal, &mut changes);
                Duration::ZERO
            }
            StateInput::SetTopic {
                conversation_id,
                topic,
            } => {
                let update = self
                    .working
                    .set_current_topic(conversation_id, topic.to_owned())
                    .map_err(StateTransitionError::Working)?;
                changes.push(StateChange::Working {
                    cause,
                    update,
                    global_events: self.working.global_event_count(),
                    conversations: self.working.conversation_count(),
                });
                working_update = Some(update);
                Duration::ZERO
            }
            StateInput::ResolveOpenLoop { open_loop_id } => {
                let resolved = self
                    .working
                    .resolve_open_loop_reference(open_loop_id)
                    .map_err(StateTransitionError::Working)?;
                changes.push(StateChange::OpenLoopReference {
                    open_loop_id,
                    resolved,
                });
                Duration::ZERO
            }
        };
        debug_assert!(
            changes.len() <= MAX_STATE_CHANGES,
            "一次迁移最多动四项：{}",
            changes.len()
        );
        self.load.advance(now, cause, elapsed);
        Ok(StepOutcome {
            changes,
            working: working_update,
        })
    }
}

/// [`CognitiveState::step`] 的原始产物：变更记录，外加事件那一支特有的工作状态更新。
#[derive(Debug, Clone, PartialEq)]
struct StepOutcome {
    changes: Vec<StateChange>,
    working: Option<StateUpdate>,
}

/// 一次清洗的产物。
///
/// 清洗走的是控制路径（`purge_*`），不是演化（[`StateInput`]），所以它不返回
/// [`StateTransition`]：没有"新状态"这回事，只有"移除了几个会话快照"与这次清洗的
/// 变更记录。两样都给出来，是因为调用方要的正是前者（擦除回执要报数），而诊断面要的
/// 是后者——让其中一个从另一个里猜，只会多出一处会失同步的写法。
#[derive(Debug, Clone, PartialEq)]
pub struct PurgeOutcome {
    conversations_removed: usize,
    changes: Vec<StateChange>,
}

impl PurgeOutcome {
    /// 移除了几个会话快照。只清掉留存在共享会话里的 id 与文本时是 0。
    #[must_use]
    pub const fn conversations_removed(&self) -> usize {
        self.conversations_removed
    }

    /// 这次清洗的变更记录（恰好一条）。
    #[must_use]
    pub fn changes(&self) -> &[StateChange] {
        &self.changes
    }

    /// 把这次清洗的变更记录取走。
    #[must_use]
    pub fn into_changes(self) -> Vec<StateChange> {
        self.changes
    }
}

/// 一次迁移的完整结果：新状态 + 它改了什么。
#[derive(Debug, Clone, PartialEq)]
pub struct StateTransition {
    state: CognitiveState,
    changes: Vec<StateChange>,
}

impl StateTransition {
    #[must_use]
    pub const fn state(&self) -> &CognitiveState {
        &self.state
    }

    #[must_use]
    pub fn into_state(self) -> CognitiveState {
        self.state
    }

    #[must_use]
    pub fn changes(&self) -> &[StateChange] {
        &self.changes
    }

    /// 这次迁移什么都没改。
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.changes.is_empty()
    }

    /// 一行可读摘要，给日志与诊断面用。
    ///
    /// 它**不持有引用**，所以可以原样存起来——一次迁移因此可以被事后观察，
    /// 而不是只在发生的那个瞬间能被看见。
    #[must_use]
    pub fn describe(&self) -> String {
        describe_changes(&self.changes)
    }
}

/// 把一批变更记录折成一行可读摘要。
///
/// 单独一个自由函数，是为了让只拿得到 `&[StateChange]` 的调用方（例如运行时的迁移
/// 日志）也用同一套措辞——两处各写一份摘要，读日志的人迟早会看到两种格式。
#[must_use]
pub fn describe_changes(changes: &[StateChange]) -> String {
    {
        let mut parts = Vec::new();
        for change in changes {
            parts.push(match change {
                StateChange::Elapsed { seconds, .. } => format!("elapsed {seconds}s"),
                StateChange::Attention {
                    disposition,
                    attended,
                    unattended_streak,
                    ..
                } => format!(
                    "attention {disposition:?} attended={attended} streak={unattended_streak}"
                ),
                StateChange::Affect {
                    cause,
                    before,
                    after,
                } => format!(
                    "affect[{}] valence {:.2}->{:.2} arousal {:.2}->{:.2}",
                    cause.as_str(),
                    before.valence,
                    after.valence,
                    before.arousal,
                    after.arousal
                ),
                StateChange::Relation {
                    cause,
                    before,
                    after,
                } => format!(
                    "relation[{}] familiarity {:.3}->{:.3} comfort {:.2}->{:.2} tension {:.2}->{:.2}",
                    cause.as_str(),
                    before.familiarity,
                    after.familiarity,
                    before.comfort,
                    after.comfort,
                    before.tension,
                    after.tension
                ),
                StateChange::Working {
                    cause,
                    update,
                    global_events,
                    conversations,
                } => format!(
                    "working[{}] v{} events={global_events} conversations={conversations}",
                    cause.as_str(),
                    update.global_version
                ),
                StateChange::OpenLoopReference {
                    open_loop_id,
                    resolved,
                } => format!(
                    "open-loop {} reference resolved={resolved}",
                    open_loop_id.as_uuid()
                ),
                StateChange::PersonPurged {
                    person_id,
                    conversations_removed,
                } => format!(
                    "erased person {} conversations={conversations_removed}",
                    person_id.as_uuid()
                ),
                StateChange::ConversationsPurged {
                    conversations_removed,
                } => format!("erased conversations={conversations_removed}"),
                StateChange::Task {
                    root,
                    kind,
                    entries,
                } => {
                    format!("task {} {kind:?} entries={entries}", root.as_uuid())
                }
                StateChange::TaskEnded { root } => {
                    format!("task {} ended", root.as_uuid())
                }
            });
        }
        let mut text = if parts.is_empty() {
            "noop".to_owned()
        } else {
            parts.join("; ")
        };
        if text.chars().count() > MAX_TRANSITION_DESCRIBE_CHARS {
            text = text.chars().take(MAX_TRANSITION_DESCRIBE_CHARS).collect();
        }
        text
    }
}

/// 纯函数形态的迁移：`old_state + 输入 → new_state`。
///
/// 与 [`CognitiveState::apply`] 是同一段逻辑的两个形态：这一个把状态吃进来、吐出去，
/// 适合"给定同一份旧状态与同一个输入，必须得到同一份新状态"这类断言。
pub fn transition(
    mut state: CognitiveState,
    input: StateInput<'_>,
    now: DateTime<Utc>,
    tuning: AffectTuning,
) -> Result<StateTransition, StateTransitionError> {
    let changes = state.apply(input, now, tuning)?;
    Ok(StateTransition { state, changes })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StateTransitionError {
    /// 工作状态拒绝了这次观察（例如事件校验不过）。
    #[error("state transition rejected by working state: {0}")]
    Working(#[from] WorkingStateError),
    /// 语义线索本身不合法。
    #[error("state transition rejected invalid interaction cues: {0}")]
    Cue(#[from] InteractionCueValidationError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{ConversationId, MessageId};
    use crate::perception::attention::AttentionSystem;
    use crate::perception::event::{EventPriority, MessageContent};
    use chrono::TimeZone;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000 + seconds, 0)
            .single()
            .expect("valid fixture timestamp")
    }

    #[test]
    fn erasure_clears_only_the_matching_person_snapshot_even_without_a_relation() -> TestResult {
        let person = PersonId::new();
        let other = PersonId::new();
        let conversation = ConversationId::new();
        let unrelated = ConversationId::new();
        let owner = PersonStateOwner {
            person_id: person,
            conversation_id: Some(conversation),
        };
        let affect = AffectState {
            valence: 0.8,
            ..AffectState::default()
        };
        for relation in [None, Some(RelationState::new(person))] {
            for (erased_person, conversations, clears) in [
                (Some(person), vec![], true),
                (Some(other), vec![], false),
                (Some(other), vec![conversation], true),
                (None, vec![conversation], true),
                (None, vec![unrelated], false),
            ] {
                let mut state = CognitiveState::with_defaults()?;
                state.hydrate_person_state(Some(owner), affect, relation);
                if let Some(person) = erased_person {
                    state.purge_person(person, &conversations, at(1))?;
                } else {
                    state.purge_conversations(&conversations, at(1))?;
                }
                if clears {
                    assert_eq!(state.person_owner(), None);
                    assert_eq!(state.affect(), AffectState::default());
                    assert_eq!(state.relation(), None);
                } else {
                    assert_eq!(state.person_owner(), Some(owner));
                    assert_eq!(state.affect(), affect);
                    assert_eq!(state.relation(), relation);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn unscoped_hydration_cannot_inherit_a_person_identity() -> TestResult {
        let owner = PersonStateOwner {
            person_id: PersonId::new(),
            conversation_id: Some(ConversationId::new()),
        };
        for replace_affect in [false, true] {
            let mut state = CognitiveState::with_defaults()?;
            state.hydrate_person_state(Some(owner), AffectState::default(), None);
            if replace_affect {
                state.hydrate_affect(AffectState::default());
            } else {
                state.hydrate_relation(None);
            }
            assert_eq!(state.person_owner(), None);
        }
        Ok(())
    }

    /// 一条入站消息：先建事件体（`StateInput::Message` 要借它），再包成世界事件。
    fn inbound(
        sender: PersonId,
        conversation_kind: crate::identity::ConversationKind,
        text: &str,
    ) -> (WorldEvent, MessageReceivedEvent) {
        let message = MessageReceivedEvent {
            message_id: MessageId::new(),
            conversation_id: ConversationId::new(),
            sender,
            content: MessageContent::text(text),
            reply_to: None,
            timestamp: at(0),
            conversation_kind,
            addressed_to_agent: false,
            replies_to_agent: false,
            continuation_to_agent: false,
            stop_requested: false,
            explicit_request: false,
            visible_reply_allowed: true,
        };
        let event = WorldEvent::message_received(EventPriority::High, message.clone());
        (event, message)
    }

    fn attention(disposition: AttentionDisposition) -> AttentionResult {
        AttentionResult {
            disposition,
            reason: AttentionReason::DirectConversation,
            salience: 40,
        }
    }

    fn fresh() -> CognitiveState {
        CognitiveState::with_defaults().expect("default working state is valid")
    }

    fn affect_changes(changes: &[StateChange]) -> Vec<StateChange> {
        changes
            .iter()
            .filter(|change| matches!(change, StateChange::Affect { .. }))
            .copied()
            .collect()
    }

    /// 一条**普通消息**不该产生异常的状态变化：数值仍在界内、只按有界的步子动、
    /// 而且不碰工作状态与注意力（那两样是事件观察的事，不是消息理解的事）。
    #[test]
    fn an_ordinary_message_does_not_produce_an_abnormal_state_change() -> TestResult {
        let mut state = fresh();
        let sender = PersonId::new();
        let (_, message) = inbound(sender, crate::identity::ConversationKind::Direct, "在吗");
        let relation_before = state
            .relation()
            .unwrap_or_else(|| RelationState::new(sender));

        let changes = state.apply(
            StateInput::Message { message: &message },
            at(1),
            AffectTuning::default(),
        )?;

        assert!(
            state.affect().validate().is_ok(),
            "普通消息之后情绪仍须在界内：{:?}",
            state.affect()
        );
        assert!(
            state
                .relation()
                .expect("消息之后必然有这一段关系")
                .validate()
                .is_ok(),
            "关系仍须在界内"
        );
        assert!(
            changes
                .iter()
                .all(|change| !matches!(change, StateChange::Working { .. })),
            "消息理解不写工作状态：那是事件观察那一支的事"
        );
        assert!(
            changes
                .iter()
                .all(|change| !matches!(change, StateChange::Attention { .. })),
            "消息理解不改注意力：那是知觉那一支的事"
        );
        assert!(changes.len() <= MAX_STATE_CHANGES);

        let relation = state.relation().expect("relation");
        let gained = relation.familiarity - relation_before.familiarity;
        assert!(gained > 0.0, "一次真实互动应当让她更熟悉对方：{gained}");
        assert!(
            gained < 0.05,
            "熟悉度必须按有界的步子走，不能一步跳到位：{gained}"
        );
        Ok(())
    }

    /// 消息（事件）能改变 attention，而且是**一条一条**记的：注意到就清零连续计数，
    /// 没注意到就累加。最近一次判定从工作状态派生，不另存一份。
    #[test]
    fn an_event_changes_attention() -> TestResult {
        let mut state = fresh();
        let sender = PersonId::new();
        let (event, _) = inbound(sender, crate::identity::ConversationKind::Direct, "喂");

        state.apply(
            StateInput::Event {
                event: &event,
                attention: attention(AttentionDisposition::Ignore),
            },
            at(1),
            AffectTuning::default(),
        )?;
        assert_eq!(state.attention().unattended_streak(), 1);
        assert_eq!(state.attention().attended_total(), 0);

        let (event, _) = inbound(sender, crate::identity::ConversationKind::Direct, "在吗");
        let changes = state.apply(
            StateInput::Event {
                event: &event,
                attention: attention(AttentionDisposition::Attend),
            },
            at(2),
            AffectTuning::default(),
        )?;

        assert_eq!(state.attention().unattended_streak(), 0, "被注意到就清零");
        assert_eq!(state.attention().attended_total(), 1);
        assert_eq!(
            state.last_attention(),
            Some(AttentionDisposition::Attend),
            "最近一次判定从工作状态派生"
        );
        let recorded = changes
            .iter()
            .find_map(|change| match change {
                StateChange::Attention {
                    disposition,
                    attended,
                    unattended_streak,
                    ..
                } => Some((*disposition, *attended, *unattended_streak)),
                _ => None,
            })
            .expect("事件迁移必然留下一条 Attention 记录");
        assert_eq!(
            recorded,
            (AttentionDisposition::Attend, true, 0),
            "变更记录要如实写出改成了什么"
        );
        Ok(())
    }

    /// 事件迁移必然产生一条 `Working` 记录——`observe_event` 的那条 `expect` 靠的就是
    /// 这条不变量。
    #[test]
    fn an_event_transition_always_reports_its_working_update() -> TestResult {
        let mut state = fresh();
        let (event, _) = inbound(
            PersonId::new(),
            crate::identity::ConversationKind::Direct,
            "你好",
        );
        let (update, changes) = state.observe_event(
            &event,
            attention(AttentionDisposition::Attend),
            at(1),
            AffectTuning::default(),
        )?;
        assert_eq!(update.global_version, state.working().global_version());
        assert_eq!(
            changes
                .iter()
                .filter(|change| matches!(change, StateChange::Working { .. }))
                .count(),
            1
        );
        Ok(())
    }

    /// 语义线索改**情绪**，不动**关系**——这是 `apply_interaction_cues` 的既定分工：
    /// 关系那五维各自只有一个写者，语义理解不在其中。
    #[test]
    fn interaction_cues_change_affect_and_leave_relation_untouched() -> TestResult {
        let mut state = fresh();
        let sender = PersonId::new();
        state.hydrate_relation(Some(RelationState {
            person_id: sender,
            familiarity: 0.4,
            affinity: 0.3,
            trust: 0.3,
            comfort: 0.2,
            tension: 0.1,
        }));
        state.hydrate_affect(AffectState {
            valence: -0.5,
            arousal: 0.0,
            social_energy: 0.5,
            curiosity: 0.5,
        });
        let relation_before = state.relation().expect("relation");
        let affect_before = state.affect();

        let changes = state.apply(
            StateInput::Cues {
                person_id: sender,
                cues: InteractionCues {
                    sentiment_valence: 0.9,
                    sentiment_arousal: 0.6,
                    sentiment_confidence: 1.0,
                    gratitude_strength: 0.8,
                },
            },
            at(1),
            AffectTuning::default(),
        )?;

        assert_ne!(state.affect(), affect_before, "语义线索必须真的改到情绪");
        assert_eq!(
            state.relation(),
            Some(relation_before),
            "语义线索不该改关系"
        );
        assert_eq!(affect_changes(&changes).len(), 1);
        assert!(
            changes
                .iter()
                .all(|change| !matches!(change, StateChange::Relation { .. })),
            "一条 Relation 记录都不该出现"
        );
        match affect_changes(&changes)[0] {
            StateChange::Affect { cause, .. } => assert_eq!(cause, StateCause::Cues),
            _ => unreachable!("上一条断言已经限定是 Affect"),
        }
        Ok(())
    }

    /// 关系的改变走**结构**那一支：一句话要求她停下，相处口径会往下走。
    #[test]
    fn a_structural_message_change_moves_relation() -> TestResult {
        let mut state = fresh();
        let sender = PersonId::new();
        let (_, message) = inbound(sender, crate::identity::ConversationKind::Direct, "别说了");
        let mut message = message;
        message.stop_requested = true;

        let relation_before = state
            .relation()
            .unwrap_or_else(|| RelationState::new(sender));
        let changes = state.apply(
            StateInput::Message { message: &message },
            at(1),
            AffectTuning::default(),
        )?;

        let relation = state.relation().expect("relation");
        assert!(
            relation.comfort < relation_before.comfort,
            "被要求停下时相处口径应当往下走：{} -> {}",
            relation_before.comfort,
            relation.comfort
        );
        assert_eq!(
            changes
                .iter()
                .filter(|change| matches!(change, StateChange::Relation { .. }))
                .count(),
            1
        );
        Ok(())
    }

    /// **改动记录里的"改前"必须与"改后"是同一个人。**
    ///
    /// 聚合里留着 A 的关系时，B 的一条消息不该把 A 那一行当成自己的改前值——
    /// 那会记下一次并不存在的迁移，而迁移记录是诊断面上唯一说得出"她为什么变成
    /// 这样"的东西。这条判据走的是统一演化入口（`propose_person_state`）。
    #[test]
    fn a_message_never_borrows_another_persons_relation_as_its_before_value() -> TestResult {
        let mut state = fresh();
        let other = PersonId::new();
        let sender = PersonId::new();
        state.hydrate_relation(Some(RelationState {
            person_id: other,
            familiarity: 0.9,
            affinity: 0.8,
            trust: 0.7,
            comfort: 0.6,
            tension: 0.5,
        }));
        let (_, message) = inbound(sender, crate::identity::ConversationKind::Direct, "在吗");

        let changes = state.apply(
            StateInput::Message { message: &message },
            at(1),
            AffectTuning::default(),
        )?;

        let before = changes
            .iter()
            .find_map(|change| match change {
                StateChange::Relation { before, .. } => Some(*before),
                _ => None,
            })
            .expect("一条入站消息一定动关系");
        assert_eq!(
            before.person_id, sender,
            "改前值必须属于这条消息的发信人，而不是聚合里恰好留着的那个人"
        );
        assert_eq!(
            before,
            RelationState::new(sender),
            "之前没有这个人的关系时，改前要如实写成那个人的零值"
        );
        Ok(())
    }

    /// 统一演化入口对"这条输入要写哪几格"的回答，是落库路径决定发不发写操作的依据。
    /// 语义线索只写情绪、时间流逝什么都不写——写错一格就是一次越界或一次多余落库。
    #[test]
    fn the_proposal_says_which_person_state_grids_an_input_writes() -> TestResult {
        let state = fresh();
        let sender = PersonId::new();
        let (_, message) = inbound(sender, crate::identity::ConversationKind::Direct, "在吗");
        let base = PersonStateBase {
            affect: AffectState {
                valence: -0.4,
                arousal: 0.2,
                social_energy: 0.5,
                curiosity: 0.5,
            },
            relation: Some(RelationState::new(sender)),
        };

        let structural =
            state.propose_person_state(StateInput::Message { message: &message }, base)?;
        assert!(structural.writes_affect(), "结构信号要写情绪");
        assert!(structural.writes_relation(), "结构信号要写关系");

        let semantic = state.propose_person_state(
            StateInput::Cues {
                person_id: sender,
                cues: InteractionCues {
                    sentiment_valence: 0.7,
                    sentiment_confidence: 1.0,
                    ..InteractionCues::default()
                },
            },
            base,
        )?;
        assert!(semantic.writes_affect(), "语义线索要写情绪");
        assert!(
            !semantic.writes_relation(),
            "语义线索的写者名单里没有关系那五维"
        );

        let passive = state.propose_person_state(
            StateInput::Elapsed {
                elapsed: Duration::from_secs(60),
            },
            base,
        )?;
        assert!(!passive.writes_affect(), "时间流逝不在这里动情绪");
        assert!(!passive.writes_relation(), "时间流逝不在这里动关系");
        Ok(())
    }

    /// 同一份旧状态 + 同一个输入 + 同一个时刻，必须得到同一份新状态与同一批变更。
    #[test]
    fn a_transition_is_repeatable() -> TestResult {
        let sender = PersonId::new();
        let (event, message) = inbound(sender, crate::identity::ConversationKind::Direct, "重复");
        let seed = {
            let mut state = fresh();
            state.hydrate_affect(AffectState {
                valence: 0.2,
                arousal: 0.3,
                social_energy: 0.7,
                curiosity: 0.4,
            });
            state.hydrate_relation(Some(RelationState::new(sender)));
            state
        };

        for input in [
            StateInput::Event {
                event: &event,
                attention: attention(AttentionDisposition::Attend),
            },
            StateInput::Message { message: &message },
            StateInput::Cues {
                person_id: sender,
                cues: InteractionCues {
                    sentiment_valence: 0.4,
                    sentiment_arousal: 0.2,
                    sentiment_confidence: 0.8,
                    gratitude_strength: 0.1,
                },
            },
            StateInput::Elapsed {
                elapsed: Duration::from_secs(3_600),
            },
        ] {
            let first = transition(seed.clone(), input, at(9), AffectTuning::default())?;
            let second = transition(seed.clone(), input, at(9), AffectTuning::default())?;
            assert_eq!(
                first,
                second,
                "同一份旧状态与同一个输入必须得到同一个结果（cause={:?}）",
                input.cause()
            );
            assert_eq!(first.state(), second.state());
            assert_eq!(first.changes(), second.changes());
            assert_eq!(first.describe(), second.describe());
        }
        Ok(())
    }

    /// **无事件、只有时间推进**：状态必须按判据表朝基线收敛，既不能越界、也不能崩成
    /// 非有限值；而工作状态一个字节都不该动（时间流逝不是事件）。
    #[test]
    fn time_passing_without_events_does_not_corrupt_state() -> TestResult {
        let mut state = fresh();
        let sender = PersonId::new();
        state.hydrate_affect(AffectState {
            valence: 1.0,
            arousal: 1.0,
            social_energy: 1.0,
            curiosity: 1.0,
        });
        state.hydrate_relation(Some(RelationState {
            person_id: sender,
            familiarity: 1.0,
            affinity: 1.0,
            trust: 1.0,
            comfort: 1.0,
            tension: 0.5,
        }));
        let version_before = state.working().global_version();
        let events_before = state.working().global_event_count();
        let peak = state.affect();

        let mut now = at(0);
        for _ in 0..48 {
            now += chrono::Duration::hours(6);
            let changes = state.apply(
                StateInput::Elapsed {
                    elapsed: Duration::from_secs(6 * 3_600),
                },
                now,
                AffectTuning::default(),
            )?;
            assert!(
                changes.iter().all(|change| !matches!(
                    change,
                    StateChange::Working { .. } | StateChange::Attention { .. }
                )),
                "时间流逝不该改工作状态或注意力"
            );
        }

        let settled = state.affect();
        assert!(
            settled.validate().is_ok(),
            "长时间漂移之后仍在界内：{settled:?}"
        );
        assert!(
            settled.valence < peak.valence && settled.arousal < peak.arousal,
            "峰值应当朝基线回落：{peak:?} -> {settled:?}"
        );
        assert!(
            state.relation().expect("relation").comfort < 1.0,
            "关系也会随时间朝基线走"
        );
        assert_eq!(
            state.working().global_version(),
            version_before,
            "时间流逝不改工作状态的版本"
        );
        assert_eq!(state.working().global_event_count(), events_before);
        assert_eq!(
            state.load().transitions(),
            48,
            "每一次迁移都记一笔，load 才回答得了'跑了多久'"
        );
        assert_eq!(state.load().last_cause(), Some(StateCause::Elapsed));
        assert_eq!(
            state.load().elapsed_millis(),
            48 * 6 * 3_600 * 1_000,
            "累计演进时长按毫秒记，且只统计时间流逝那一支"
        );
        Ok(())
    }

    /// `Event → Perception → StateTransition → CognitiveState` 这条主干要能整段跑通：
    /// 知觉用真的 [`AttentionSystem`]，迁移如实记下它给出的判定。
    #[test]
    fn the_spine_runs_from_perception_through_transition() -> TestResult {
        let mut state = fresh();
        let (event, _) = inbound(
            PersonId::new(),
            crate::identity::ConversationKind::Direct,
            "这条会被真的判一次",
        );
        let attention = AttentionSystem.evaluate(&event);

        let changes = state.apply(
            StateInput::Event {
                event: &event,
                attention,
            },
            at(1),
            AffectTuning::default(),
        )?;

        let recorded = changes
            .iter()
            .find_map(|change| match change {
                StateChange::Attention { disposition, .. } => Some(*disposition),
                _ => None,
            })
            .expect("事件迁移必然留下一条 Attention 记录");
        assert_eq!(
            recorded, attention.disposition,
            "迁移必须如实记下知觉给出的那一档，不能自己另算一个"
        );
        assert_eq!(state.last_attention(), Some(attention.disposition));
        Ok(())
    }

    /// 任务内的工作记忆在聚合里，而且**只有经聚合才能改**。
    #[test]
    fn a_task_update_lands_in_the_aggregate() -> TestResult {
        let mut state = fresh();
        let root = crate::identity::EventId::new();
        assert_eq!(state.task_count(), 0);

        let changes = state.update_task(
            root,
            TaskUpdate::Observation(WorkingObservation::new(
                "他会回话",
                crate::state::working_memory::WorkingObservationOutcome::Satisfied,
            )),
            at(1),
        );
        assert_eq!(state.task_count(), 1);
        assert_eq!(state.task(root).expect("task").len(), 1);
        assert_eq!(
            changes,
            vec![StateChange::Task {
                root,
                kind: TaskChangeKind::Observation,
                entries: 1,
            }]
        );

        // 只有目标那一支会判"第一次说的话算数"。
        let first = state.update_task(root, TaskUpdate::Goal("查清楚这件事"), at(2));
        assert_eq!(first.len(), 1);
        assert_eq!(state.task(root).expect("task").goal(), Some("查清楚这件事"));
        let second = state.update_task(root, TaskUpdate::Goal("改成另一件事"), at(3));
        assert!(second.is_empty(), "目的不能被后来的话悄悄换掉");
        assert_eq!(state.task(root).expect("task").goal(), Some("查清楚这件事"));

        // 情绪/关系的迁移不该动到任务记忆：同一个聚合，但各改各的。
        let (_, message) = inbound(
            PersonId::new(),
            crate::identity::ConversationKind::Direct,
            "顺带一句",
        );
        state.apply(
            StateInput::Message { message: &message },
            at(4),
            AffectTuning::default(),
        )?;
        assert_eq!(state.task_count(), 1, "消息理解不该丢掉任务记忆");
        assert_eq!(state.task(root).expect("task").len(), 1);
        Ok(())
    }

    /// 任务结束就把它的工作记忆丢掉；再结束一次不算一次变更。
    #[test]
    fn ending_a_task_drops_its_memory() -> TestResult {
        let mut state = fresh();
        let root = crate::identity::EventId::new();
        state.update_task(root, TaskUpdate::Attempts(&[]), at(1));
        assert_eq!(state.task_count(), 1);

        let changes = state.end_task(root, at(2));
        assert_eq!(changes, vec![StateChange::TaskEnded { root }]);
        assert_eq!(state.task_count(), 0);
        assert!(state.task(root).is_none());

        assert!(
            state.end_task(root, at(3)).is_empty(),
            "已经结束的任务再结束一次，什么都不该记"
        );
        assert_eq!(state.load().last_cause(), Some(StateCause::TaskEnded));
        Ok(())
    }

    /// 一次迁移可以被观察：摘要非空、有界、且说得出**从什么改成什么**。
    #[test]
    fn a_transition_can_be_observed() -> TestResult {
        let mut state = fresh();
        let sender = PersonId::new();
        let (event, _) = inbound(sender, crate::identity::ConversationKind::Direct, "可观察");
        let outcome = transition(
            {
                state.hydrate_affect(AffectState {
                    valence: -0.4,
                    ..AffectState::default()
                });
                state
            },
            StateInput::Event {
                event: &event,
                attention: attention(AttentionDisposition::MustHandle),
            },
            at(1),
            AffectTuning::default(),
        )?;

        let described = outcome.describe();
        assert!(described.contains("attention"), "{described}");
        assert!(described.contains("working"), "{described}");
        assert!(
            described.chars().count() <= MAX_TRANSITION_DESCRIBE_CHARS,
            "摘要必须有界：{}",
            described.chars().count()
        );
        assert!(!outcome.is_noop());
        // 自由函数与 `StateTransition::describe` 必须同一套措辞。
        assert_eq!(described, describe_changes(outcome.changes()));
        Ok(())
    }

    /// 把一条 `ProspectiveMemoryDue` 事件观察进状态，让目标会话挂上一条未完成引用。
    fn attach_open_loop(
        state: &mut CognitiveState,
        conversation_id: ConversationId,
        open_loop_id: OpenLoopId,
    ) -> TestResult {
        let event = WorldEvent::new(
            at(0),
            crate::perception::event::EventScope::Conversation { conversation_id },
            EventPriority::Normal,
            crate::perception::event::WorldEventKind::ProspectiveMemoryDue(
                crate::perception::event::ProspectiveMemoryEvent { open_loop_id },
            ),
        );
        state.apply(
            StateInput::Event {
                event: &event,
                attention: attention(AttentionDisposition::ObserveOnly),
            },
            at(0),
            AffectTuning::default(),
        )?;
        Ok(())
    }

    /// 一条预测误差：给定预期模式与把握，折成"到点了没来"那一支的误差。
    fn prediction_error(
        pattern: crate::executive::ExpectedEventPattern,
        confidence: f32,
    ) -> PredictionError {
        let mut expectation = crate::executive::Expectation::new(
            crate::ActionId::new(),
            pattern,
            confidence,
            Some(at(-60)),
        );
        expectation.status = crate::executive::ExpectationStatus::Expired;
        let resolved = crate::executive::ResolvedExpectation {
            expectation,
            status: crate::executive::ExpectationStatus::Expired,
            scope: crate::ExecutiveScope::Global,
        };
        PredictionError::from_resolved(&resolved, None, at(0), crate::ExpectationTuning::default())
            .expect("逾期是一条误差")
    }

    /// 社交域的误差落到状态上，工具域的误差**什么都不改**。
    ///
    /// 这是"预测误差不是全局扣分器"最直接的证据：同一份逻辑、同样的幅度，只因为
    /// 域不同，一边改了情绪与关系，另一边一个字段都没动。
    #[test]
    fn a_prediction_error_crosses_the_domain_gate() -> TestResult {
        let person_id = PersonId::new();
        let mut state = fresh();
        state.hydrate_relation(Some(RelationState {
            tension: 0.1,
            ..RelationState::new(person_id)
        }));

        // 社交：等的人没来。
        let social = prediction_error(
            crate::executive::ExpectedEventPattern::MessageContains("我回来了".to_owned()),
            0.9,
        );
        let changes = state.apply(
            StateInput::PredictionMiss {
                error: &social,
                person_id: Some(person_id),
                transition: AffectTransition::default(),
            },
            at(1),
            AffectTuning::default(),
        )?;

        let affect = changes
            .iter()
            .find_map(|change| match change {
                StateChange::Affect {
                    cause,
                    before,
                    after,
                } => Some((*cause, *before, *after)),
                _ => None,
            })
            .expect("社交落空必须改情绪");
        assert_eq!(affect.0, StateCause::Prediction);
        assert!(affect.2.valence < affect.1.valence, "落空该把情绪压低");
        let relation = changes
            .iter()
            .find_map(|change| match change {
                StateChange::Relation { before, after, .. } => Some((*before, *after)),
                _ => None,
            })
            .expect("社交落空必须留在关系上");
        assert!(
            relation.1.tension > relation.0.tension,
            "等的人没来该抬高张力：{:?} -> {:?}",
            relation.0.tension,
            relation.1.tension
        );
        // 只动张力：它不是"这个人有恶意"的证据。
        assert_eq!(relation.1.trust, relation.0.trust);
        assert_eq!(relation.1.affinity, relation.0.affinity);
        assert_eq!(state.load().last_cause(), Some(StateCause::Prediction));

        // 工具：同一个人的一次工具超时，什么都不许动。
        let mut untouched = fresh();
        untouched.hydrate_relation(Some(RelationState {
            tension: 0.1,
            ..RelationState::new(person_id)
        }));
        let before_affect = untouched.affect();
        let before_relation = untouched.relation();
        let tool = prediction_error(
            crate::executive::ExpectedEventPattern::ToolCompleted {
                operation: "web.search".to_owned(),
            },
            0.9,
        );
        assert_eq!(tool.domain, crate::PredictionDomain::Tool);
        let tool_changes = untouched.apply(
            StateInput::PredictionMiss {
                error: &tool,
                person_id: Some(person_id),
                transition: AffectTransition::default(),
            },
            at(1),
            AffectTuning::default(),
        )?;
        assert!(
            tool_changes.is_empty(),
            "工具域的误差不该产生任何状态变更：{tool_changes:?}"
        );
        assert_eq!(untouched.affect(), before_affect);
        assert_eq!(untouched.relation(), before_relation);
        Ok(())
    }

    /// **高置信度的落空必须比低置信度的落空更重。**
    ///
    /// 权重来自预期自己登记的把握（`magnitude` 里已经含了它），所以这一条同时
    /// 钉住了"低置信度的预测即使失败，也不该产生与高置信度预测相同的误差"。
    #[test]
    fn a_confident_miss_moves_her_further_than_a_tentative_one() -> TestResult {
        let person_id = PersonId::new();
        let pattern = || crate::executive::ExpectedEventPattern::MessageContains("在".to_owned());
        let mut deltas = Vec::new();
        for confidence in [0.9_f32, 0.2] {
            let mut state = fresh();
            let error = prediction_error(pattern(), confidence);
            let before = state.affect();
            let changes = state.apply(
                StateInput::PredictionMiss {
                    error: &error,
                    person_id: Some(person_id),
                    transition: AffectTransition::default(),
                },
                at(1),
                AffectTuning::default(),
            )?;
            assert!(!changes.is_empty(), "落空必须改点什么");
            deltas.push(before.valence - state.affect().valence);
        }
        assert!(
            deltas[0] > deltas[1],
            "0.9 把握的落空该比 0.2 把握的重：{deltas:?}"
        );
        assert!(deltas[1] > 0.0, "低把握的落空仍然是一次落空");
        Ok(())
    }

    /// 模型提议改话题也是**一次演化**：走迁移、留痕，而且动因是"提议"——
    /// 诊断面必须能把它与"世界发生了一件事"分开。
    #[test]
    fn a_topic_proposal_moves_state_through_a_transition() -> TestResult {
        let mut state = fresh();
        let conversation_id = ConversationId::new();

        let changes = state.apply(
            StateInput::SetTopic {
                conversation_id,
                topic: "周末的雨",
            },
            at(0),
            AffectTuning::default(),
        )?;

        let (cause, update) = changes
            .iter()
            .find_map(|change| match change {
                StateChange::Working { cause, update, .. } => Some((*cause, *update)),
                _ => None,
            })
            .expect("改话题必须报出它推进了哪一个会话");
        assert_eq!(cause, StateCause::Proposal);
        assert_eq!(update.conversation_id, Some(conversation_id));
        assert_eq!(state.load().last_cause(), Some(StateCause::Proposal));
        let snapshot = state
            .working()
            .conversation(conversation_id)
            .expect("会话快照仍在");
        assert_eq!(snapshot.current_topic.as_deref(), Some("周末的雨"));
        Ok(())
    }

    /// 一条未完成事项了结后，工作副本里的陈旧引用要清掉；已经清干净之后再了结一次，
    /// 就是一次空操作，如实记 `resolved=false`，而不是假装又清了一次。
    #[test]
    fn resolving_an_open_loop_reference_clears_it_exactly_once() -> TestResult {
        let mut state = fresh();
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        attach_open_loop(&mut state, conversation_id, open_loop_id)?;

        let first = state.apply(
            StateInput::ResolveOpenLoop { open_loop_id },
            at(1),
            AffectTuning::default(),
        )?;
        assert_eq!(
            first,
            vec![StateChange::OpenLoopReference {
                open_loop_id,
                resolved: true,
            }]
        );
        assert!(
            state
                .working()
                .conversation(conversation_id)
                .expect("会话快照仍在")
                .open_loops
                .is_empty(),
            "陈旧的未完成引用必须被清掉"
        );

        let second = state.apply(
            StateInput::ResolveOpenLoop { open_loop_id },
            at(2),
            AffectTuning::default(),
        )?;
        assert_eq!(
            second,
            vec![StateChange::OpenLoopReference {
                open_loop_id,
                resolved: false,
            }]
        );
        assert_eq!(state.load().last_cause(), Some(StateCause::Proposal));
        Ok(())
    }

    /// 数据擦除的清洗**不是演化**，所以它不走 `StateInput`，但改的确实是状态：会话快照
    /// 被移除、数量如实返回、变更记录标成 erasure，诊断面能与演化区分开。
    #[test]
    fn purging_conversations_removes_snapshots_and_is_recorded_as_erasure() -> TestResult {
        let mut state = fresh();
        let kept = ConversationId::new();
        let erased = ConversationId::new();
        for conversation_id in [kept, erased] {
            state.apply(
                StateInput::SetTopic {
                    conversation_id,
                    topic: "话题",
                },
                at(0),
                AffectTuning::default(),
            )?;
        }

        let outcome = state.purge_conversations(&[erased, ConversationId::new()], at(1))?;

        // 只有确实存在的那个被移除，"不存在"的那个不算数。
        assert_eq!(outcome.conversations_removed(), 1);
        assert_eq!(outcome.changes().len(), 1);
        assert_eq!(
            outcome.changes(),
            [StateChange::ConversationsPurged {
                conversations_removed: 1,
            }]
        );
        assert_eq!(outcome.changes()[0].cause(), StateCause::Erasure);
        assert!(state.working().conversation(erased).is_none());
        assert!(state.working().conversation(kept).is_some());
        assert_eq!(state.working().conversation_count(), 1);
        assert_eq!(state.load().last_cause(), Some(StateCause::Erasure));
        Ok(())
    }

    /// 擦除某个人：他的直接会话快照被移除，人数如实返回。
    #[test]
    fn purging_a_person_removes_his_conversation_scope() -> TestResult {
        let mut state = fresh();
        let person_id = PersonId::new();
        let (event, message) = inbound(
            person_id,
            crate::identity::ConversationKind::Direct,
            "留个痕",
        );
        let conversation_id = message.conversation_id;
        state.apply(
            StateInput::Event {
                event: &event,
                attention: attention(AttentionDisposition::MustHandle),
            },
            at(0),
            AffectTuning::default(),
        )?;
        assert_eq!(state.working().conversation_count(), 1);

        let outcome = state.purge_person(person_id, &[conversation_id], at(1))?;

        assert_eq!(outcome.conversations_removed(), 1);
        assert_eq!(
            outcome.changes(),
            [StateChange::PersonPurged {
                person_id,
                conversations_removed: 1,
            }]
        );
        assert_eq!(state.working().conversation_count(), 0);
        assert_eq!(state.load().last_cause(), Some(StateCause::Erasure));
        Ok(())
    }

    /// **跨会话不串状态**：在 A 会话里设的话题，B 会话里看不见；再在 B 里设一个，
    /// A 也不受影响。工作状态内部按 `ConversationId` 分桶，聚合只把变化落进它自己那一桶——
    /// 这正是 v2 把"按会话的工作状态"并进聚合时不能丢的那条边界（见 `crate::state` 的模块文档）。
    #[test]
    fn a_topic_set_in_one_conversation_never_leaks_into_another() -> TestResult {
        let mut state = CognitiveState::new(
            AffectState::default(),
            WorkingState::new(WorkingStateConfig::default())?,
        );
        let a = ConversationId::new();
        let b = ConversationId::new();

        state.apply(
            StateInput::SetTopic {
                conversation_id: a,
                topic: "体检结果",
            },
            at(0),
            AffectTuning::default(),
        )?;
        assert_eq!(
            state
                .working()
                .conversation(a)
                .expect("A 该有快照")
                .current_topic
                .as_deref(),
            Some("体检结果")
        );
        assert!(
            state.working().conversation(b).is_none(),
            "B 不该因为 A 设了话题就凭空多出状态"
        );

        state.apply(
            StateInput::SetTopic {
                conversation_id: b,
                topic: "海报",
            },
            at(1),
            AffectTuning::default(),
        )?;
        assert_eq!(
            state
                .working()
                .conversation(a)
                .expect("A 该有快照")
                .current_topic
                .as_deref(),
            Some("体检结果"),
            "B 设话题不该改到 A"
        );
        assert_eq!(
            state
                .working()
                .conversation(b)
                .expect("B 该有快照")
                .current_topic
                .as_deref(),
            Some("海报")
        );
        Ok(())
    }
}
