//! Runtime synchronization model.
//!
//! Hosts may clone [`RuntimeIngress`] and submit concurrently, but every command enters one
//! bounded FIFO. [`CognitiveRuntime`] owns the only receiver and all mutable cognitive state, so
//! state transitions are serialized by construction instead of coordinated through shared locks.

use crate::executive::arbiter::{
    ActOutcome, ActionArbiter, ActionPort, ActionResult, ExpressionOutcome,
};
mod invariants;
mod wake;

#[cfg(test)]
pub(crate) use invariants::apply_event_action_idempotency;
pub use invariants::planned_action_idempotency_key;
use invariants::{
    action_delivers_to_target, apply_planned_action_idempotency, due_open_loop_id, target_of_event,
    validate_intent_targets,
};

use crate::executive::plan::{
    DecisionPlan, MAX_PLANNER_GOALS, MAX_PLANNER_INTENTS, MAX_PLANNER_PARTICIPANTS, Planner,
    PlannerError, PlannerInput, PlannerOutputValidationError, PlannerStateSnapshot,
    StateUpdateProposal,
};
use crate::executive::{
    DecisionActionKind, DecisionRecord, ExecutiveController, ExecutiveReasonTag, ExecutiveScope,
};
use crate::expression::{
    CognitiveParameters, ExpressionAssessment, ExpressionDecision, ExpressionInput,
    ExpressionSilenceReason, ExpressionSystem, ExpressionWait, ImpulseDisposition,
};
use crate::identity::Owner;
use crate::identity::{ConversationId, ConversationKind, EventId, PersonId};
use crate::memory::{
    DEFAULT_RETRIEVAL_WINDOW_TURNS, FormedRetrievalQuery, MemoryQuery, MemoryScope,
    RetrievalQueryParts, form_retrieval_query, retain_memories_for_turn,
};
use crate::mind::{
    MindInfluenceMode, MindSnapshotLimits, MindSnapshotProvider, MindSnapshotRequest,
};
use crate::perception::attention::{AttentionResult, AttentionSystem};
use crate::perception::event::{
    EventPriority, EventScope, EventType, EventValidationError, MAX_TOOL_RESULT_BYTES,
    MAX_TOOL_RESULT_CHARS, WorldEvent, WorldEventKind,
};
use crate::platform::ports::CoreServices;
use crate::state::transition::{
    PendingPredictionMiss, event_person_id, planner_input_contains_open_loop,
};
use crate::state::working::{
    StateUpdate, WorkingState, WorkingStateConfig, WorkingStateConfigError, WorkingStateError,
};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use wake::WakeRequestQueue;
pub use wake::{WakeReason, WakeRequest};

const MAX_EVENT_QUEUE_CAPACITY: usize = 4_096;
const MAX_GOALS_PER_CONTEXT_OWNER: usize = 32;
const MAX_PENDING_TOOL_FOLLOW_UPS: usize = 128;
/// Maximum number of tool actions allowed across one causal trace.
///
/// This intentionally matches the per-plan intent bound. A model can still
/// use multiple tools, but a recursive chain cannot grow without limit.
pub const MAX_TOOL_ACTIONS_PER_TRACE: usize = MAX_PLANNER_INTENTS;
/// Hard ceiling on a configurable per-task tool budget. A task cannot usefully
/// call more tools than a plan can even name, times a few rounds.
pub const MAX_TASK_TOOL_ACTIONS: usize = MAX_PLANNER_INTENTS * 4;
/// Hard ceiling on a configurable per-task round count.
pub const MAX_TASK_ROUNDS: u8 = 32;
/// Number of root traces retained by the cumulative tool-budget ledger.
/// Entries contain only event IDs and counters, never user content.
const MAX_TOOL_TRACE_BUDGET_ENTRIES: usize = 1_024;
/// Recently completed roots are kept as tombstones so replaying the same
/// depth-zero event cannot create a fresh cumulative budget entry. The set is
/// bounded because event IDs are opaque and contain no user content.
const MAX_CLOSED_TOOL_TRACE_TOMBSTONES: usize = 4_096;
/// Cap on the ended-trace record used to refuse late expectation registration.
const MAX_ENDED_TRACE_TOMBSTONES: usize = 4_096;
/// How many conversation-owned expectation outcomes one subject keeps.
const MAX_EXPECTATION_NOTES_PER_SCOPE: usize = 8;
/// How many subjects may hold waiting expectation outcomes at once.
const MAX_EXPECTATION_NOTE_SCOPES: usize = 1_024;
/// 最多记多少条"这条预期是关于谁的"。
///
/// 它只服务一件事：预期落空时，那笔情绪增量要落在这个人头上。没有它，
/// "等的人没来"就只会改一处内部压力，而不会真的改变她面对这个人时的情绪。
/// 表达判定最多记下"她在等哪几条预期"。
///
/// 与 `pending_expectation_count_for` 那份计数同源；这里要的是身份而不是数量，
/// 所以有界地取最旧的几条——`Wait` 只需要说出它在等哪一条。
const MAX_PENDING_EXPECTATION_IDS: usize = 4;

/// 一次记忆召回最多取几条。
///
/// 会话作用域与个人作用域各一次（见 `planner_input_with_context`），未结之事的
/// 那次补召回也用同一个数。
const RECALL_LIMIT: usize = 32;
/// 最近几拍的账留多少条。
const MAX_TICK_LOG: usize = 16;
/// 复盘那一拍最多查几个归属的未结之事（她手上那几摊事，不是全库）。
const MAX_TICK_OWNERS_REVIEWED: usize = 4;
/// 最近见过的未结之事归属记多少个（有界）。
const MAX_TICK_OWNERS: usize = 16;
/// Offline thought pressure above this level asks the host to consider an
/// autonomous turn. The request is not an expression decision: the host still
/// checks routing and quotas, and the normal expression gate remains final.
const WAKE_PRESSURE_THRESHOLD: f32 = 0.70;

const MAX_EXPECTATION_SUBJECTS: usize = 512;
/// 一轮最多列出多少条痕迹来找同一条。
const MAX_MEMORY_TRACE_LIST: usize = crate::MAX_MEMORY_TRACE_LIST;
/// 找同一条痕迹时往前看多久。
///
/// 它比 `TraceTuning::trace_retention` 宽，是为了"读不到就当没有"这件事尽量少发生：
/// 落在窗口外的痕迹本来也快到期了。
const MEMORY_TRACE_LOOKBACK_DAYS: i64 = 120;
/// 一轮最多带几条分域可靠性读数进规划输入（见 `crate::calibration`）。
const MAX_CALIBRATION_RECORDS: usize = crate::MAX_CALIBRATION_RECORDS;
/// 一轮最多带几条尚未消退的预测误差进提示词。
const MAX_PREDICTION_ERRORS_IN_CONTEXT: usize = 4;
/// 一次"等一等"最多给她多长的重新考虑窗口。
///
/// 上界存在的理由和 `MAX_PLAN_EXPECTATION_WINDOW_SECS` 一样：一个没有上限的
/// 推迟会把一次冲动变成一件永远不再被想起的事。
const MAX_EXPRESSION_WAIT_SECS: i64 = 24 * 60 * 60;
/// 同一句话在这个会话里重复到几次，就算"完全谈不上新"。
/// 一个人的情绪上最多排几记还没消化的预测误差。
const MAX_PENDING_PREDICTION_MISSES: usize = 4;
/// 一次没落地的情绪增量最多为一多少人排队。
///
/// 它是一个漏桶：只有在"有 store、而她真的要去面对那个人"时才会排空。
const MAX_PENDING_AFFECT_PULLS: usize = 256;
/// How long a derived tool-outcome expectation waits for its result.
///
/// An action port answers in the same turn, so this only has to outlast a slow
/// tool call on the host's side. It is deliberately not "until the task ends":
/// a tool that never answers should be reported as an unmet prediction rather
/// than silently accepted.
const TOOL_OUTCOME_EXPECTATION_WINDOW: chrono::Duration = chrono::Duration::seconds(60);
const MAX_TOOL_BATCH_OPERATION_CHARS: usize = 128;
const MAX_TOOL_OPERATION_BYTES: usize = 1_024;
const MAX_TOOL_ERROR_CATEGORY_BYTES: usize = 256;
const INITIAL_TOOL_BATCH_FIELD_CHARS: usize = 1_024;
const DEFAULT_MIND_SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(75);
/// Host actions are an external I/O boundary. Keep one stuck adapter from
/// freezing the runtime worker and every later conversation turn. This budget
/// must still leave room for the adapter's bounded queue/response waits and
/// durable delivery bookkeeping to report their own terminal outcome.
///
/// Send-stage budgets inside the adapter, including one retry of a pre-send
/// stage, must finish before this deadline. A longer stage wait is reported as
/// `DeliveryIndeterminate` ("action execution timed out") and hides which
/// stage hung.
pub const ACTION_DISPATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const DEFAULT_ACTION_DISPATCH_TIMEOUT: std::time::Duration = ACTION_DISPATCH_TIMEOUT;
/// Bound the complete action phase of one planner turn. Two fully bounded
/// deliveries still fit, while a pathological many-intent plan cannot occupy
/// the single runtime worker for minutes.
const DEFAULT_PLAN_ACTION_DISPATCH_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(65);
/// Once the plan budget is exhausted, give each remaining action one poll-sized
/// deadline so the arbiter records a terminal indeterminate result without
/// materially extending the turn.
const MIN_ACTION_DISPATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1);
pub const MAX_DATA_ERASURE_CONVERSATIONS: usize = 256;
pub const MAX_BLOCKED_DATA_ERASURE_PEOPLE: usize = 256;
pub const MAX_BLOCKED_DATA_ERASURE_CONVERSATIONS: usize = 4_096;

fn action_dispatch_timeout_for_elapsed(elapsed: std::time::Duration) -> std::time::Duration {
    DEFAULT_PLAN_ACTION_DISPATCH_TIMEOUT
        .saturating_sub(elapsed)
        .min(DEFAULT_ACTION_DISPATCH_TIMEOUT)
        .max(MIN_ACTION_DISPATCH_TIMEOUT)
}

/// What finished tasks say about how well she finishes them.
///
/// Cross-task by nature: one task going badly is an incident, several is a
/// pattern worth knowing about herself. Counts saturate — this is a signal for
/// the self model, not an audit trail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelfEfficacyEvidence {
    /// Tasks that used their whole round budget without saying anything.
    #[serde(default)]
    pub unfinished_tasks: u32,
    /// Tasks that kept repeating one failing call.
    #[serde(default)]
    pub stuck_tasks: u32,
}

/// How many tasks may end unfinished before it counts as a limit rather than a
/// bad day.
pub const MIN_UNFINISHED_TASKS_FOR_LIMITATION: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RuntimeConfig {
    pub event_queue_capacity: usize,
    /// Structural bound on how deep a trace's derived events may nest.
    ///
    /// This is a safety property of the event algebra, not a plan for how long a
    /// task should run. How much work a task may do is [`Self::task_budget`];
    /// conflating the two is what made the host's round setting unreachable.
    pub max_trace_depth: u8,
    pub working_state: WorkingStateConfig,
    pub task_budget: TaskBudget,
    /// **认知判据表**（表达门槛、冲动权重、预期压力、记忆编码…）。
    ///
    /// 它是 Core 自己的配置：构造时就确定，Runtime 用它建表达系统与预期账本。
    /// 在此之前这几个表永远取 `default()`——`set_cognitive_parameters` 全仓没有
    /// 一个调用者，于是"调参"这件事在生产里根本不存在。
    pub cognitive: CognitiveParameters,
    /// **她自己那几拍隔多久。**
    ///
    /// 与 `cognitive` 同一条规矩：这几个数字真的决定行为（多久算安静、多久复盘、
    /// 多久落一次账），所以它们有名字、由构造方给出，而不是 Runtime 里再写一遍
    /// `TickTuning::default()`。宿主不传就是默认值。
    pub ticks: crate::TickTuning,
}

/// How much work one task may do before it has to settle.
///
/// A task is one trace: the event that started it and everything derived from
/// it, including every tool result and every follow-up round. Two bounds, in two
/// units a person can reason about — how many rounds it may take, and how many
/// tools it may call. Neither is expressed in event depth, because depth is an
/// artifact of how results are fed back rather than a property of the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskBudget {
    /// Most planning rounds one task may run, including the first.
    pub max_rounds: u8,
    /// Most tool actions one task may dispatch.
    pub max_tool_actions: usize,
}

impl Default for TaskBudget {
    fn default() -> Self {
        Self {
            // What the depth bound effectively allowed before this existed, so
            // an unconfigured runtime behaves as it always has.
            max_rounds: 8,
            max_tool_actions: MAX_TOOL_ACTIONS_PER_TRACE,
        }
    }
}

impl TaskBudget {
    pub fn validate(&self) -> Result<(), RuntimeConfigError> {
        if self.max_rounds == 0 {
            return Err(RuntimeConfigError::ZeroTaskRounds);
        }
        if self.max_tool_actions == 0 {
            return Err(RuntimeConfigError::ZeroTaskActActions);
        }
        if self.max_tool_actions > MAX_TASK_TOOL_ACTIONS {
            return Err(RuntimeConfigError::TaskActActionsAboveMaximum {
                value: self.max_tool_actions,
                maximum: MAX_TASK_TOOL_ACTIONS,
            });
        }
        if self.max_rounds > MAX_TASK_ROUNDS {
            return Err(RuntimeConfigError::TaskRoundsAboveMaximum {
                value: self.max_rounds,
                maximum: MAX_TASK_ROUNDS,
            });
        }
        Ok(())
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            event_queue_capacity: 256,
            max_trace_depth: 8,
            working_state: WorkingStateConfig::default(),
            task_budget: TaskBudget::default(),
            cognitive: CognitiveParameters::default(),
            ticks: crate::TickTuning::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RuntimeConfigError {
    #[error("event queue capacity must be greater than zero")]
    ZeroQueueCapacity,
    #[error("a task must be allowed at least one planning round")]
    ZeroTaskRounds,
    #[error("a task must be allowed at least one tool action")]
    ZeroTaskActActions,
    #[error(
        "task tool action budget {value} is above maximum {maximum}",
        maximum = MAX_TASK_TOOL_ACTIONS
    )]
    TaskActActionsAboveMaximum { value: usize, maximum: usize },
    #[error("task round budget {value} is above maximum {maximum}")]
    TaskRoundsAboveMaximum { value: u8, maximum: u8 },
    #[error(
        "event queue capacity {value} is above maximum {maximum}",
        maximum = MAX_EVENT_QUEUE_CAPACITY
    )]
    QueueCapacityTooLarge { value: usize },
    #[error(transparent)]
    WorkingState(#[from] WorkingStateConfigError),
    #[error(transparent)]
    Ticks(#[from] crate::TickError),
}

/// Cloneable multi-producer entrance to the single-writer cognitive runtime.
///
/// This type owns no cognitive state. Clones only enqueue commands; callers must drive the one
/// [`CognitiveRuntime`] returned by [`CognitiveRuntime::new`] to apply them.
#[derive(Debug, Clone)]
pub struct RuntimeIngress {
    sender: mpsc::Sender<RuntimeCommand>,
    max_trace_depth: u8,
    wake_requests: WakeRequestQueue,
}

impl RuntimeIngress {
    /// Drain Core-originated wake signals. Draining claims each dedupe key once;
    /// the host must acknowledge a request after it admits the corresponding
    /// autonomous tick.
    pub fn drain_wake_requests(&self) -> Vec<WakeRequest> {
        self.wake_requests.drain(Utc::now())
    }

    /// Acknowledge a wake signal after the host has accepted its autonomous
    /// conversation tick into the runtime queue.
    pub fn acknowledge_wake_request(&self, dedupe_key: &str) {
        self.wake_requests.acknowledge(dedupe_key);
    }

    pub async fn submit(&self, event: WorldEvent) -> Result<Admission, SubmitError> {
        if let Err(error) = event.validate(self.max_trace_depth) {
            return Err(SubmitError::InvalidEvent { event, error });
        }
        if event.priority().requires_backpressure() {
            self.sender
                .send(RuntimeCommand::Event(event))
                .await
                .map(|()| Admission::Accepted)
                .map_err(|error| match error.0 {
                    RuntimeCommand::Event(event) => SubmitError::RuntimeClosed(event),
                    RuntimeCommand::BeginDataErasure { .. }
                    | RuntimeCommand::EndDataErasure { .. }
                    | RuntimeCommand::BeginConversationDataErasure { .. }
                    | RuntimeCommand::EndConversationDataErasure { .. } => {
                        unreachable!("submit only sends event commands")
                    }
                })
        } else {
            match self.sender.try_send(RuntimeCommand::Event(event)) {
                Ok(()) => Ok(Admission::Accepted),
                Err(mpsc::error::TrySendError::Full(_)) => Ok(Admission::DroppedAtCapacity),
                Err(mpsc::error::TrySendError::Closed(RuntimeCommand::Event(event))) => {
                    Err(SubmitError::RuntimeClosed(event))
                }
                Err(mpsc::error::TrySendError::Closed(
                    RuntimeCommand::BeginDataErasure { .. }
                    | RuntimeCommand::EndDataErasure { .. }
                    | RuntimeCommand::BeginConversationDataErasure { .. }
                    | RuntimeCommand::EndConversationDataErasure { .. },
                )) => unreachable!("submit only sends event commands"),
            }
        }
    }

    /// Establishes a FIFO data-erasure barrier for one canonical person.
    ///
    /// When the acknowledgement arrives, every earlier queued event and active
    /// planner/action turn has completed, the supplied direct-conversation
    /// snapshots have been removed, and later matching queued events will be
    /// discarded until [`Self::end_data_erasure`] is acknowledged. Hosts must
    /// still block their external identity ingress so a deleted identity cannot
    /// be resolved into a new Core identifier during the erasure window.
    pub async fn begin_data_erasure<I>(
        &self,
        person_id: PersonId,
        direct_conversation_ids: I,
    ) -> Result<usize, DataErasureError>
    where
        I: IntoIterator<Item = ConversationId>,
    {
        let conversation_ids = bounded_conversation_ids(direct_conversation_ids)?;
        let (acknowledge, acknowledged) = oneshot::channel();
        self.sender
            .send(RuntimeCommand::BeginDataErasure {
                person_id,
                conversation_ids,
                acknowledge,
            })
            .await
            .map_err(|_| DataErasureError::RuntimeClosed)?;
        acknowledged
            .await
            .map_err(|_| DataErasureError::AcknowledgementDropped)?
    }

    /// Releases the scopes installed by [`Self::begin_data_erasure`]. The end
    /// command shares the event FIFO, so its acknowledgement also confirms that
    /// all events submitted during the blocked window have been discarded.
    pub async fn end_data_erasure(&self, person_id: PersonId) -> Result<bool, DataErasureError> {
        let (acknowledge, acknowledged) = oneshot::channel();
        self.sender
            .send(RuntimeCommand::EndDataErasure {
                person_id,
                acknowledge,
            })
            .await
            .map_err(|_| DataErasureError::RuntimeClosed)?;
        acknowledged
            .await
            .map_err(|_| DataErasureError::AcknowledgementDropped)
    }

    /// Establishes a FIFO erasure barrier for one canonical conversation.
    ///
    /// The acknowledgement means all earlier turns have drained and the
    /// retained conversation snapshot has been purged. Later events for the
    /// same conversation are discarded until
    /// [`Self::end_conversation_data_erasure`] is acknowledged.
    pub async fn begin_conversation_data_erasure(
        &self,
        conversation_id: ConversationId,
    ) -> Result<bool, DataErasureError> {
        self.begin_conversation_data_erasures([conversation_id])
            .await
            .map(|removed| removed != 0)
    }

    /// Atomically establishes FIFO erasure barriers for a bounded set of
    /// canonical conversations.
    pub async fn begin_conversation_data_erasures<I>(
        &self,
        conversation_ids: I,
    ) -> Result<usize, DataErasureError>
    where
        I: IntoIterator<Item = ConversationId>,
    {
        let conversation_ids = bounded_conversation_ids(conversation_ids)?;
        if conversation_ids.is_empty() {
            return Ok(0);
        }
        let (acknowledge, acknowledged) = oneshot::channel();
        self.sender
            .send(RuntimeCommand::BeginConversationDataErasure {
                conversation_ids,
                acknowledge,
            })
            .await
            .map_err(|_| DataErasureError::RuntimeClosed)?;
        acknowledged
            .await
            .map_err(|_| DataErasureError::AcknowledgementDropped)?
    }

    /// Releases a conversation barrier through the same FIFO. Its
    /// acknowledgement confirms that events submitted during the blocked
    /// window have already been discarded.
    pub async fn end_conversation_data_erasure(
        &self,
        conversation_id: ConversationId,
    ) -> Result<bool, DataErasureError> {
        self.end_conversation_data_erasures([conversation_id])
            .await
            .map(|resumed| resumed == 1)
    }

    /// Releases a bounded set of conversation barriers through one FIFO
    /// command. The returned count lets a host fail closed if any expected
    /// barrier was missing.
    pub async fn end_conversation_data_erasures<I>(
        &self,
        conversation_ids: I,
    ) -> Result<usize, DataErasureError>
    where
        I: IntoIterator<Item = ConversationId>,
    {
        let conversation_ids = bounded_conversation_ids(conversation_ids)?;
        if conversation_ids.is_empty() {
            return Ok(0);
        }
        let (acknowledge, acknowledged) = oneshot::channel();
        self.sender
            .send(RuntimeCommand::EndConversationDataErasure {
                conversation_ids,
                acknowledge,
            })
            .await
            .map_err(|_| DataErasureError::RuntimeClosed)?;
        acknowledged
            .await
            .map_err(|_| DataErasureError::AcknowledgementDropped)
    }
}

fn bounded_conversation_ids<I>(conversation_ids: I) -> Result<Vec<ConversationId>, DataErasureError>
where
    I: IntoIterator<Item = ConversationId>,
{
    let mut bounded = Vec::new();
    for conversation_id in conversation_ids {
        if bounded.contains(&conversation_id) {
            continue;
        }
        if bounded.len() >= MAX_DATA_ERASURE_CONVERSATIONS {
            return Err(DataErasureError::TooManyConversations {
                maximum: MAX_DATA_ERASURE_CONVERSATIONS,
            });
        }
        bounded.push(conversation_id);
    }
    Ok(bounded)
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum RuntimeCommand {
    Event(WorldEvent),
    BeginDataErasure {
        person_id: PersonId,
        conversation_ids: Vec<ConversationId>,
        acknowledge: oneshot::Sender<Result<usize, DataErasureError>>,
    },
    EndDataErasure {
        person_id: PersonId,
        acknowledge: oneshot::Sender<bool>,
    },
    BeginConversationDataErasure {
        conversation_ids: Vec<ConversationId>,
        acknowledge: oneshot::Sender<Result<usize, DataErasureError>>,
    },
    EndConversationDataErasure {
        conversation_ids: Vec<ConversationId>,
        acknowledge: oneshot::Sender<usize>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DataErasureError {
    #[error("data-erasure request exceeds the maximum of {maximum} direct conversations")]
    TooManyConversations { maximum: usize },
    #[error("data erasure is already active for person {person_id}")]
    AlreadyActive { person_id: PersonId },
    #[error("conversation {conversation_id} is already blocked by another erasure")]
    ConversationAlreadyBlocked { conversation_id: ConversationId },
    #[error("data-erasure blocked-person capacity is full (maximum {maximum})")]
    BlockedPeopleCapacity { maximum: usize },
    #[error("data-erasure blocked-conversation capacity is full (maximum {maximum})")]
    BlockedConversationsCapacity { maximum: usize },
    #[error("cognitive runtime is closed")]
    RuntimeClosed,
    #[error("cognitive runtime dropped the data-erasure acknowledgement")]
    AcknowledgementDropped,
    #[error(transparent)]
    WorkingState(#[from] WorkingStateError),
}

/// A bounded record of the Core stages reached by one event.
///
/// The trace is deliberately a bitset rather than a growing event log: it is
/// attached to every [`RuntimeObservation`], stays cheap on the hot path, and
/// still answers the operational question "which boundary did this turn
/// cross?". The causal identity remains [`TraceContext`](crate::TraceContext)
/// on the event itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeStageTrace(u16);

/// Stages in the canonical Core turn pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeStage {
    Ingress,
    Perception,
    Attention,
    StateTransition,
    ExpressionGate,
    Planning,
    Arbitration,
    ActionDispatch,
    Feedback,
}

impl RuntimeStage {
    const fn bit(self) -> u16 {
        match self {
            Self::Ingress => 1 << 0,
            Self::Perception => 1 << 1,
            Self::Attention => 1 << 2,
            Self::StateTransition => 1 << 3,
            Self::ExpressionGate => 1 << 4,
            Self::Planning => 1 << 5,
            Self::Arbitration => 1 << 6,
            Self::ActionDispatch => 1 << 7,
            Self::Feedback => 1 << 8,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ingress => "ingress",
            Self::Perception => "perception",
            Self::Attention => "attention",
            Self::StateTransition => "state_transition",
            Self::ExpressionGate => "expression_gate",
            Self::Planning => "planning",
            Self::Arbitration => "arbitration",
            Self::ActionDispatch => "action_dispatch",
            Self::Feedback => "feedback",
        }
    }
}

impl RuntimeStageTrace {
    #[must_use]
    pub const fn with(self, stage: RuntimeStage) -> Self {
        Self(self.0 | stage.bit())
    }

    #[must_use]
    pub const fn contains(self, stage: RuntimeStage) -> bool {
        self.0 & stage.bit() != 0
    }
}

impl fmt::Display for RuntimeStageTrace {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for stage in [
            RuntimeStage::Ingress,
            RuntimeStage::Perception,
            RuntimeStage::Attention,
            RuntimeStage::StateTransition,
            RuntimeStage::ExpressionGate,
            RuntimeStage::Planning,
            RuntimeStage::Arbitration,
            RuntimeStage::ActionDispatch,
            RuntimeStage::Feedback,
        ] {
            if !self.contains(stage) {
                continue;
            }
            if !first {
                formatter.write_str("->")?;
            }
            formatter.write_str(stage.as_str())?;
            first = false;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Accepted,
    DroppedAtCapacity,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SubmitError {
    #[error("cognitive runtime rejected an invalid event: {error}")]
    InvalidEvent {
        event: WorldEvent,
        error: EventValidationError,
    },
    #[error("cognitive runtime is closed")]
    RuntimeClosed(WorldEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeObservation {
    pub event_id: EventId,
    pub trace_id: EventId,
    pub root_event_id: EventId,
    pub event_type: EventType,
    pub scope: EventScope,
    pub priority: EventPriority,
    pub attention: AttentionResult,
    pub state: StateUpdate,
    pub stages: RuntimeStageTrace,
    /// **这一轮的冲动处置**：无冲动 / 有冲动被压住 / 有冲动但推后 / 说出口了。
    ///
    /// `None` = **这一轮没走到表达闸门**（注意力门先挡下、事件类型不是表达机会、
    /// 或判定之前就被拦下）。它与 `Some(ImpulseDisposition::NoImpulse)` 是两件事：
    /// 后者是"问过她、她压根没想接"，前者是"没问过"。混成一个值之后，
    /// "她今天为什么这么安静"就又会变成一个猜——所以这一格必须保持三态
    /// （没有读数 / 没有冲动 / 有冲动的三种收场）。
    ///
    /// **判据不在这里算**：它是 [`ExpressionAssessment::disposition`] 的投影，
    /// 由表达闸门当场从同一份判定里取出（`finish_expression_pass`），
    /// 再随这一轮的观察结果走到回合报告。存的是**读数**，不是第二套判据。
    pub expression_disposition: Option<ImpulseDisposition>,
    /// Set when the neuro speak gate ran for this turn (rules or neuro).
    pub(crate) neuro_decision: Option<crate::neuro_advisor::NeuroDecisionRecord>,
}

impl RuntimeObservation {
    #[must_use]
    pub const fn with_stage(mut self, stage: RuntimeStage) -> Self {
        self.stages = self.stages.with(stage);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessingOutcome {
    Observed(RuntimeObservation),
    RejectedEvent {
        event: WorldEvent,
        error: EventValidationError,
    },
    RejectedState {
        event: WorldEvent,
        error: WorkingStateError,
    },
}

/// Result of a runtime turn that may invoke the optional Core Planner.
/// Ignore and observe-only events carry a synthetic silent plan so hosts can
/// keep one outcome shape without spending a model call. Actual planning
/// remains declarative: intents still need ActionArbiter admission before a
/// host side effect occurs.
#[derive(Debug)]
pub enum PlannedProcessingOutcome {
    Planned {
        observation: RuntimeObservation,
        plan: DecisionPlan,
        actions: Vec<ActionResult>,
        feedback: Vec<RuntimeObservation>,
    },
    RejectedEvent {
        event: WorldEvent,
        error: EventValidationError,
    },
    RejectedState {
        event: WorldEvent,
        error: WorkingStateError,
    },
}

/// 等待的结果：一件事件、一拍认知节拍、或者队列关闭。
///
/// 三者**不可互换**：事件要走完整的知觉→规划→裁决；节拍只是她维护自己，不产生
/// 动作、也不该被当成一个回合记账；队列关闭才是收工。
#[derive(Debug)]
// 事件在热路径上按值传，不为一个变体的大小差多走一次分配——与
// `RuntimeCommand` 同一条取舍。
#[allow(clippy::large_enum_variant)]
pub enum Waited {
    Event(WorldEvent),
    Ticked(Vec<crate::TickReport>),
    Closed,
}

/// 内部等待结果（含"到点了"这一支）。
#[allow(clippy::large_enum_variant)]
enum EventWait {
    Event(WorldEvent),
    Deadline,
    Closed,
}

/// 迁移日志留几次。16 条足够回答"刚才那几条事件改了什么"，又不至于变成第二本账。
/// **仅供测试**：有多少条事件因为标了"已经观察过"而跳过了减量（§9.87）。
#[cfg(test)]
static REPLAY_REDUCTIONS_SKIPPED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

const MAX_TRANSITION_LOG: usize = 16;

#[derive(Debug)]
pub struct CognitiveRuntime {
    receiver: mpsc::Receiver<RuntimeCommand>,
    /// Commands taken off the channel by [`CognitiveRuntime::has_pending_event`]
    /// and parked until the next turn consumes them.
    probed_commands: VecDeque<RuntimeCommand>,
    pending_tool_follow_ups: VecDeque<WorldEvent>,
    /// Which traces have already ended, so a late registration can be refused.
    ///
    /// Tracked separately from the tool-budget ledger: a turn that requested no
    /// tool never allocates a budget entry, so "no entry" cannot stand in for
    /// "finished".
    lifecycle: TraceLifecycle,
    /// How much work one task may do, as configured.
    task_budget: TaskBudget,
    /// Running tally of what finished tasks say about her own effectiveness.
    self_efficacy: SelfEfficacyEvidence,
    /// Rounds each in-flight task has already run, keyed by trace root.
    rounds_by_trace: HashMap<EventId, u8>,
    /// Outcomes of conversation-owned expectations, waiting to be read by the
    /// next turn in that conversation.
    ///
    /// Task-owned results go to the task's working memory and die with it. An
    /// expectation that outlives its task — "I sent it, I am waiting for a
    /// reply" — has nowhere in that task to land, so its answer waits here
    /// until the conversation is next active. Bounded per scope and in the
    /// number of scopes kept.
    expectation_notes:
        HashMap<crate::executive::ExecutiveScope, VecDeque<crate::WorkingObservation>>,
    expectation_note_order: VecDeque<crate::executive::ExecutiveScope>,
    /// Tasks that delivered at least one visible message.
    delivered_roots: HashSet<EventId>,
    /// Tasks that have taken in a tool result which may contain text written
    /// by someone else, keyed by trace root.
    ///
    /// After that, speaking in her name on the strength of that text is not
    /// something the task should do — so its effect ceiling narrows. Held in the
    /// same lifecycle as the rest of a task's record.
    foreign_text_roots: HashSet<EventId>,
    /// What each in-flight task has tried so far, keyed by trace root.
    ///
    /// Bounded by the same lifecycle as the tool budget ledger: an entry
    /// exists only while its task can still produce a follow-up round.
    tool_action_budget_by_trace: HashMap<EventId, usize>,
    tool_action_budget_order: VecDeque<EventId>,
    closed_tool_budget_roots: HashSet<EventId>,
    closed_tool_budget_order: VecDeque<EventId>,
    cognitive: crate::CognitiveState,
    /// 最近几次状态迁移的一行摘要，供诊断面观察一次迁移改了什么。
    transition_log: VecDeque<String>,
    /// **本轮产出的**状态迁移（一轮一清），给回合报告用。
    ///
    /// 与 `transition_log` 分开：那本是跨回合的环形诊断账（还混着开机失败之类的行），
    /// 这一本只装"这一轮改了什么"，由 `take_turn_transitions()` 在报告构建处取走。
    turn_transitions: Vec<String>,
    data_erasure: DataErasureState,
    attention: AttentionSystem,
    /// Core 的表达判定：先给出说/等/沉默候选，模型做一次有界复核，最终硬约束
    /// 仍由 Core 执行。
    expression: ExpressionSystem,
    /// 分域置信度账本：**预测 → 结果 → 误差 → 校准 → 未来的预测**那条闭环。
    ///
    /// 工具/领域那一半由 runtime 自己记账（它直接看得见每一次工具预期的结算）；
    /// 世界知识那一半归宿主的世界模型所有，只通过 [`crate::CalibrationSource`]
    /// 读进来，不复制。
    calibration: crate::CalibrationLedger,
    /// 账本有没有从持久层装回来过（见 [`Self::restore_calibration`]）。
    ///
    /// 它是"只装一次"的闸门：账本自己不知道它是刚开机的还是已经跑了一整天，
    /// 而每次落库界面上重装一遍会把这一段时间新记的读数冲掉。
    calibration_restored: bool,
    /// 宿主那一侧（世界模型）的置信度读数的来源。
    world_confidence: Option<InstalledCalibrationSource>,
    thought_tuning: crate::ThoughtTuning,
    /// Signals produced by offline cognition and claimed by the host through
    /// [`RuntimeIngress::drain_wake_requests`].
    wake_requests: WakeRequestQueue,
    /// 分时间尺度的认知节拍（见 [`crate::cognitive_tick`]）。**Runtime 只调度**：
    /// 决定该不该跑、跑得起跑不起，跑什么由各领域自己负责。
    ticks: crate::TickScheduler,
    /// 最近几拍的账（有界）。诊断面读它回答"她安静的时候到底做了什么"。
    tick_log: std::collections::VecDeque<crate::TickReport>,
    /// **她自己按节拍想出来的念头**：离线时生成，下一轮跟着进上下文。
    ///
    /// 按归属分开存，所以擦除清得掉、装配拦得住（见 [`OfflineThoughts`]）。
    offline_thoughts: OfflineThoughts,
    /// 最近见过的未结之事归属（有界）：复盘那一拍按它去查她手上有什么没做完的。
    tick_owners: std::collections::VecDeque<crate::Owner>,
    /// 宿主声明的"哪些工具属于同一片"，用来把校准记在更大的一片上。
    tool_domains: HashMap<String, String>,
    /// 痕迹这一层的判据表。
    trace_tuning: crate::TraceTuning,
    /// 这一轮已经吸收过痕迹的事件。
    ///
    /// 两条 planner 路径（planning-only 与带动作的那条）都会装配一次输入，
    /// 没有这个标记时同一件事会被吸收两次——"连着刷三句算一次"的防抖是对
    /// **同类事件之间**的，拦不住"同一个事件走了两条路"。
    traced_events: HashSet<EventId>,
    /// 情绪演化的**唯一入口**（见 [`crate::AffectTransition`]）。
    affect_transition: crate::AffectTransition,
    /// 尚未消退的预测误差。预期一结算就从控制器里移除（那是配额管理），
    /// 而"她还在为那件事分神"要比预期本身活得久，所以它另存一份有界账本。
    predictions: crate::ExpectationLedger,
    /// 排好队、等着作用到某个人情绪上的预测误差。
    ///
    /// 排的是**动因**（发生了什么、关于谁），不是"valence 减多少"——
    /// 后者会让这里变成第二个独立的 Affect 写入器，而影响的大小必须由
    /// [`crate::AffectTransition`] 结合她此刻的状态算出来。
    ///
    /// 不在观测那一刻直接写库：`process_event` 是同步的，而情绪是一次状态演化，
    /// 它只该在她真正要面对这个人之前发生。
    pending_prediction_affect: HashMap<PersonId, Vec<PendingPredictionMiss>>,
    /// 每条预期是关于谁的。用来在它落空时找对情绪的落点。
    ///
    /// 不放进 `Expectation` 本身：那会改持久化契约，而"这条预期属于谁"是
    /// 进程内的路由信息，和 `trace_root` 同一性质。
    expectation_subjects: HashMap<crate::ExpectationId, PersonId>,
    expectation_subject_order: VecDeque<crate::ExpectationId>,
    max_trace_depth: u8,
    planner: Option<Planner>,
    services: Option<Arc<CoreServices>>,
    mind: Option<InstalledMindProvider>,
    executive: ExecutiveController,
    /// Rolling inbound/outbound times per conversation. Features are read
    /// before the speak/silent decision; speak updates land only afterwards.
    scope_activity: crate::ScopeActivityTracker,
    /// State-delta line count frozen before action dispatch. While this is
    /// false, every new transition refreshes the snapshot (observe-only and
    /// silent turns never dispatch, so the running count *is* the pre-decision
    /// count).
    pre_decision_deltas_frozen: bool,
    pre_decision_delta_lines: u16,
}

/// 装了 `Debug` 的来源句柄：`CognitiveRuntime` 是 `Debug` 的，而 trait object 不是。
#[derive(Clone)]
struct InstalledCalibrationSource(Arc<dyn crate::CalibrationSource>);

impl std::fmt::Debug for InstalledCalibrationSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("InstalledCalibrationSource(..)")
    }
}

#[derive(Clone)]
struct InstalledMindProvider {
    provider: Arc<dyn MindSnapshotProvider>,
    limits: MindSnapshotLimits,
    influence_mode: MindInfluenceMode,
    timeout: std::time::Duration,
}

impl std::fmt::Debug for InstalledMindProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InstalledMindProvider")
            .field("limits", &self.limits)
            .field("influence_mode", &self.influence_mode)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct DataErasureState {
    conversations_by_person: HashMap<PersonId, Vec<ConversationId>>,
    standalone_conversations: HashSet<ConversationId>,
    blocked_conversations: HashSet<ConversationId>,
}

/// 一次擦除请求要点掉哪些**归属**。
///
/// **集中在一处**，因为"擦除范围"是一个判据而不是一串复制粘贴：漏掉一个归属
/// 不会报错，只会让那个范围的痕迹继续留在她的状态里影响下一轮。人那一支带上他的
/// 直接会话（会话级预期登记在会话作用域下，见 `register_conversation_expectation`）；
/// 会话那一支只点会话。共享群聊不在请求里，与工作状态的清洗口径一致：
/// 共享会话里的历史是共同经历，不是某一个人的痕迹。
fn erasure_owners(
    person_id: Option<PersonId>,
    conversation_ids: impl Iterator<Item = ConversationId>,
) -> Vec<crate::Owner> {
    let mut owners = Vec::new();
    if let Some(person_id) = person_id {
        owners.push(crate::Owner::Person(person_id));
    }
    owners.extend(conversation_ids.map(crate::Owner::Conversation));
    owners
}

/// 同一份归属清单折成预测误差作用域（[`erasure_owners`] 的另一种写法）。
///
/// 两个域共用一张清单而不是各写一份：口径一旦分叉，就会出现"擦干净了这个域、
/// 另一个域还留着"的静默半擦。
fn erasure_scopes(owners: &[crate::Owner]) -> Vec<crate::ExecutiveScope> {
    owners
        .iter()
        .filter_map(|owner| match owner {
            crate::Owner::Person(person_id) => Some(crate::ExecutiveScope::Person {
                person_id: *person_id,
            }),
            crate::Owner::Conversation(conversation_id) => {
                Some(crate::ExecutiveScope::Conversation {
                    conversation_id: *conversation_id,
                })
            }
            crate::Owner::Global => None,
        })
        .collect()
}

/// **离线想出来的念头，按归属分开存。**
///
/// 它存在的唯一理由是"她安静的时候没有闲着，想的事下一轮该跟着进去"。但念头正文是
/// **从被召回的记忆里抄来的原文**（`thought.rs` 里 `MemoryRecall` 那一支），所以它
/// 必须回答"这是谁的事"：
///
/// - **擦除要按它清。** 此前只有一个全局 `ThoughtSet`，擦除只清认知状态与预测账本，
///   于是被删会话的原文折成的念头在擦除之后仍然进**任意**会话的提示词——跨会话的
///   隐私泄漏，而且念头寿命默认 3 小时，不是一眨眼就过去。
/// - **装配要按它过滤。** 同一个人的两段关系之间也不该串：会话 A 的念头不该出现在
///   会话 B 的回合里（见 `visible_offline_owners`）。
///
/// 归属用与目标/未结之事同一个 [`crate::Owner`]，取值来自想它的那一拍的归属
/// （`tick_owner`）——那正是"这是谁的事"在这套代码里唯一的定义。
#[derive(Debug, Default)]
struct OfflineThoughts {
    by_owner: HashMap<crate::Owner, crate::ThoughtSet>,
}

impl OfflineThoughts {
    fn insert(
        &mut self,
        owner: crate::Owner,
        thought: crate::Thought,
        now: DateTime<Utc>,
        tuning: crate::ThoughtTuning,
    ) {
        self.by_owner
            .entry(owner)
            .or_default()
            .insert(thought, now, tuning);
    }

    /// 把过期的那几条请出去；一个归属一条不剩就把那一格也删掉。
    ///
    /// 删空格子不只是省内存：`visible` 按归属取值，留着空集合会让"这个归属有没有
    /// 念头"这件事因为一次过期而变得不可读。
    fn retain_alive(&mut self, now: DateTime<Utc>) {
        self.by_owner.retain(|_, set| {
            set.retain_alive(now);
            !set.is_empty()
        });
    }

    /// 擦除：这几档归属的念头一条不留。
    fn purge(&mut self, owners: &[crate::Owner]) {
        self.by_owner.retain(|owner, _| !owners.contains(owner));
    }

    /// 这一轮看得见的那几批（按归属取，不在清单里的连读都不读）。
    fn visible<'a>(
        &'a self,
        owners: &'a [crate::Owner],
    ) -> impl Iterator<Item = &'a crate::Thought> {
        owners
            .iter()
            .filter_map(|owner| self.by_owner.get(owner))
            .flat_map(|set| set.iter())
    }

    /// 全部归属合计几条。维护那一拍读它打日志（"这一拍过期了几条"）。
    fn len(&self) -> usize {
        self.by_owner.values().map(crate::ThoughtSet::len).sum()
    }

    /// 全部归属的所有念头。
    ///
    /// **只有测试读它**（装配走 [`Self::visible`]，维护走 [`Self::len`]），所以它
    /// 跟着测试一起编译——留在生产构建里就是一段死代码，而 `dead_code` 只在
    /// release 那种不带 `cfg(test)` 的构建里才看得见。
    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = &crate::Thought> {
        self.by_owner.values().flat_map(|set| set.iter())
    }
}

/// 这一轮**看得见**哪些归属的离线念头。
///
/// 判据与同一个函数里未结之事、目标的读法一致（`owner == open_loop_owner_for_event`，
/// 额外的那一档只在私人回合里展开）：念头不是"她自己的状态"，它正文就是被召回记忆的
/// 原文，所以跨作用域端出去等于把一段私聊放进另一个会话的提示词里。`Global` 的念头
/// 不存在——`tick_owner` 会跳过它，那一拍根本不落念头。
fn visible_offline_owners(event: &WorldEvent, person_id: Option<PersonId>) -> Vec<crate::Owner> {
    let mut owners = Vec::new();
    let owner = open_loop_owner_for_event(event);
    if !owner.is_global() {
        owners.push(owner);
    }
    if let Some(person_id) = person_id
        && owner != crate::Owner::Person(person_id)
        && event_is_private_to(event, person_id)
    {
        owners.push(crate::Owner::Person(person_id));
    }
    owners
}

impl DataErasureState {
    /// # 擦除的三个读者
    ///
    /// `cognitive` / `predictions` / `offline_thoughts` 是同一份"这个人的痕迹"
    /// 的三个落点，**必须同批清**。第三个此前不在参数里，于是被删会话的原文以
    /// 一条念头的形式活在提示词里——见 [`OfflineThoughts`]。
    fn begin(
        &mut self,
        cognitive: &mut crate::CognitiveState,
        predictions: &mut crate::ExpectationLedger,
        offline_thoughts: &mut OfflineThoughts,
        now: DateTime<Utc>,
        person_id: PersonId,
        conversation_ids: Vec<ConversationId>,
    ) -> Result<usize, DataErasureError> {
        if self.conversations_by_person.contains_key(&person_id) {
            return Err(DataErasureError::AlreadyActive { person_id });
        }
        if self.conversations_by_person.len() >= MAX_BLOCKED_DATA_ERASURE_PEOPLE {
            return Err(DataErasureError::BlockedPeopleCapacity {
                maximum: MAX_BLOCKED_DATA_ERASURE_PEOPLE,
            });
        }
        if let Some(conversation_id) = conversation_ids
            .iter()
            .find(|conversation_id| self.blocked_conversations.contains(conversation_id))
        {
            return Err(DataErasureError::ConversationAlreadyBlocked {
                conversation_id: *conversation_id,
            });
        }
        if self.blocked_conversations.len() + conversation_ids.len()
            > MAX_BLOCKED_DATA_ERASURE_CONVERSATIONS
        {
            return Err(DataErasureError::BlockedConversationsCapacity {
                maximum: MAX_BLOCKED_DATA_ERASURE_CONVERSATIONS,
            });
        }

        let owners = erasure_owners(Some(person_id), conversation_ids.iter().copied());
        let removed = cognitive
            .purge_person(person_id, &conversation_ids, now)?
            .conversations_removed();
        // 误差账本里的作用域也必须一起清。它的条目带着**给人看的结局标签**
        // （`outcome_label` 可能是"消息里出现 <正文>"），而且继续参与这个作用域的
        // 压力读数——留着它等于擦除之后那个人的痕迹还在影响她的下一轮判断。
        // 清哪些由这里集中决定，见 `erasure_owners`。
        predictions.forget_scopes(&erasure_scopes(&owners));
        // 念头是同一份痕迹的第三个落点：正文是记忆的原文，寿命还有三个小时。
        offline_thoughts.purge(&owners);
        self.blocked_conversations
            .extend(conversation_ids.iter().copied());
        self.conversations_by_person
            .insert(person_id, conversation_ids);
        Ok(removed)
    }

    fn end(&mut self, person_id: PersonId) -> bool {
        let Some(conversation_ids) = self.conversations_by_person.remove(&person_id) else {
            return false;
        };
        for conversation_id in conversation_ids {
            self.blocked_conversations.remove(&conversation_id);
        }
        true
    }

    fn begin_conversations(
        &mut self,
        cognitive: &mut crate::CognitiveState,
        predictions: &mut crate::ExpectationLedger,
        offline_thoughts: &mut OfflineThoughts,
        now: DateTime<Utc>,
        conversation_ids: Vec<ConversationId>,
    ) -> Result<usize, DataErasureError> {
        if let Some(conversation_id) = conversation_ids
            .iter()
            .find(|conversation_id| self.blocked_conversations.contains(conversation_id))
        {
            return Err(DataErasureError::ConversationAlreadyBlocked {
                conversation_id: *conversation_id,
            });
        }
        if self.blocked_conversations.len() + conversation_ids.len()
            > MAX_BLOCKED_DATA_ERASURE_CONVERSATIONS
        {
            return Err(DataErasureError::BlockedConversationsCapacity {
                maximum: MAX_BLOCKED_DATA_ERASURE_CONVERSATIONS,
            });
        }

        let owners = erasure_owners(None, conversation_ids.iter().copied());
        let removed = cognitive
            .purge_conversations(&conversation_ids, now)?
            .conversations_removed();
        predictions.forget_scopes(&erasure_scopes(&owners));
        offline_thoughts.purge(&owners);
        self.blocked_conversations
            .extend(conversation_ids.iter().copied());
        self.standalone_conversations.extend(conversation_ids);
        Ok(removed)
    }

    fn end_conversations(&mut self, conversation_ids: Vec<ConversationId>) -> usize {
        let mut resumed = 0;
        for conversation_id in conversation_ids {
            if self.standalone_conversations.remove(&conversation_id) {
                self.blocked_conversations.remove(&conversation_id);
                resumed += 1;
            }
        }
        resumed
    }

    fn blocks(&self, event: &WorldEvent) -> bool {
        // A derived event may carry trusted actor provenance (e.g. a tool
        // completion or action result for a specific person) even when its
        // scope is Global or a non-blocked target. Treat an erased actor as a
        // blocking key so that person's causal chain cannot re-enter working
        // state during the erasure window.
        if let Some(actor) = event.actor()
            && self.conversations_by_person.contains_key(&actor)
        {
            return true;
        }
        match event.scope() {
            EventScope::Person { person_id }
                if self.conversations_by_person.contains_key(&person_id) =>
            {
                true
            }
            EventScope::Conversation { conversation_id }
                if self.blocked_conversations.contains(&conversation_id) =>
            {
                true
            }
            _ => event_person_id(event)
                .is_some_and(|person_id| self.conversations_by_person.contains_key(&person_id)),
        }
    }
}

impl CognitiveRuntime {
    /// Creates one bounded multi-producer ingress and its sole state-writing runtime.
    pub fn new(config: RuntimeConfig) -> Result<(RuntimeIngress, Self), RuntimeConfigError> {
        if config.event_queue_capacity == 0 {
            return Err(RuntimeConfigError::ZeroQueueCapacity);
        }
        if config.event_queue_capacity > MAX_EVENT_QUEUE_CAPACITY {
            return Err(RuntimeConfigError::QueueCapacityTooLarge {
                value: config.event_queue_capacity,
            });
        }
        config.task_budget.validate()?;
        config.ticks.validate().map_err(RuntimeConfigError::Ticks)?;
        let cognitive = crate::CognitiveState::new(
            crate::AffectState::default(),
            WorkingState::new(config.working_state)?,
        );
        let (sender, receiver) = mpsc::channel(config.event_queue_capacity);
        let wake_requests = WakeRequestQueue::default();
        Ok((
            RuntimeIngress {
                sender,
                max_trace_depth: config.max_trace_depth,
                wake_requests: wake_requests.clone(),
            },
            Self {
                receiver,
                probed_commands: VecDeque::new(),
                pending_tool_follow_ups: VecDeque::new(),
                lifecycle: TraceLifecycle::default(),
                task_budget: config.task_budget,
                self_efficacy: SelfEfficacyEvidence::default(),
                rounds_by_trace: HashMap::new(),
                foreign_text_roots: HashSet::new(),
                delivered_roots: HashSet::new(),
                expectation_notes: HashMap::new(),
                expectation_note_order: VecDeque::new(),
                tool_action_budget_by_trace: HashMap::new(),
                tool_action_budget_order: VecDeque::new(),
                closed_tool_budget_roots: HashSet::new(),
                closed_tool_budget_order: VecDeque::new(),
                cognitive,
                transition_log: VecDeque::new(),
                turn_transitions: Vec::new(),
                data_erasure: DataErasureState::default(),
                attention: AttentionSystem,
                expression: ExpressionSystem::new(config.cognitive)
                    .expect("RuntimeConfig carries validated cognitive parameters"),
                calibration: crate::CalibrationLedger::default(),
                calibration_restored: false,
                world_confidence: None,
                thought_tuning: crate::ThoughtTuning::default(),
                wake_requests,
                ticks: crate::TickScheduler::new(config.ticks, Utc::now()),
                tick_log: std::collections::VecDeque::new(),
                offline_thoughts: OfflineThoughts::default(),
                tick_owners: std::collections::VecDeque::new(),
                tool_domains: HashMap::new(),
                trace_tuning: crate::TraceTuning::default(),
                traced_events: HashSet::new(),
                predictions: crate::ExpectationLedger::default(),
                pending_prediction_affect: HashMap::new(),
                affect_transition: crate::AffectTransition::default(),
                expectation_subjects: HashMap::new(),
                expectation_subject_order: VecDeque::new(),
                max_trace_depth: config.max_trace_depth,
                planner: None,
                services: None,
                mind: None,
                executive: ExecutiveController::default(),
                scope_activity: crate::ScopeActivityTracker::default(),
                pre_decision_deltas_frozen: false,
                pre_decision_delta_lines: 0,
            },
        ))
    }

    /// Creates a runtime with the model and optional Core service ports.  The
    /// original [`Self::new`] constructor remains observe-only for hosts that
    /// have not installed a model backend yet.
    pub fn new_with_services(
        config: RuntimeConfig,
        services: CoreServices,
    ) -> Result<(RuntimeIngress, Self), RuntimeConfigError> {
        let (ingress, mut runtime) = Self::new(config)?;
        runtime.install_services(services);
        Ok((ingress, runtime))
    }

    /// Installs a planner without changing the bounded event queue or state.
    #[must_use]
    pub fn with_planner(mut self, planner: Planner) -> Self {
        self.planner = Some(planner);
        self
    }

    /// Installs the bounded Executive state holder used to enrich planner
    /// inputs. The controller owns policy and metadata only; it never runs a
    /// model or holds a lock across an await.
    #[must_use]
    pub fn with_executive(mut self, executive: ExecutiveController) -> Self {
        self.executive = executive;
        self
    }

    pub fn set_executive(&mut self, executive: ExecutiveController) {
        self.executive = executive;
    }

    #[must_use]
    pub fn executive(&self) -> &ExecutiveController {
        &self.executive
    }

    /// Core 的表达判定（只读，供诊断与测试断言）。
    #[must_use]
    pub const fn expression(&self) -> &ExpressionSystem {
        &self.expression
    }

    /// 安装"世界那一边的置信度"的来源。
    ///
    /// 和 `install_mind_snapshot_provider` 同一条分工：Core 自己记工具/领域的
    /// 账（它看得见每一次结算），世界知识那本账归宿主，这里只读一眼、不复制。
    pub fn install_calibration_source(&mut self, source: Arc<dyn crate::CalibrationSource>) {
        self.world_confidence = Some(InstalledCalibrationSource(source));
    }

    /// 同一个安装点的链式写法。
    #[must_use]
    pub fn with_calibration_source(mut self, source: Arc<dyn crate::CalibrationSource>) -> Self {
        self.install_calibration_source(source);
        self
    }

    /// 分域置信度账本（只读，供诊断、宿主回读与测试断言）。
    ///
    /// 宿主读它是为了那半条反向通道：她在某个工具上反复不准，相关的世界知识
    /// 置信度也该跟着动——而那本账在宿主手里。
    #[must_use]
    pub const fn calibration(&self) -> &crate::CalibrationLedger {
        &self.calibration
    }

    /// 她此刻对自己判断力的把握（算出来的，见 [`crate::calibration`]）。
    #[must_use]
    pub fn self_assessment(&self) -> crate::SelfAssessment {
        self.calibration.self_assessment(Utc::now())
    }

    /// **启动时把校准账本从持久层装回来。**
    ///
    /// 在此之前账本只在内存里：进程一重启，每个工具/领域都回到"没有证据"
    /// （`initial_confidence`），于是"试过三次都失败的工具"每重启一次就重新
    /// 变得可信——她忘了自己刚刚学会的东西。装回来的是**已经落库的状态**，
    /// 不是新变化，所以装完立刻标成干净。
    ///
    /// 只装一次（宿主可能在自己的启动序列里也调一遍）；没装校准存储时是
    /// 空操作，返回 0。
    pub async fn restore_calibration(&mut self) -> Result<usize, crate::CalibrationStoreError> {
        if self.calibration_restored {
            return Ok(0);
        }
        self.calibration_restored = true;
        let Some(services) = self.services.clone() else {
            return Ok(0);
        };
        let records = services.calibration.load().await?;
        let loaded = self.calibration.restore(records);
        self.calibration.mark_flushed();
        Ok(loaded)
    }

    /// **定期把校准账本落库。**
    ///
    /// 由复盘那一拍调用（见 [`Self::tick_reflection`]）：账本变过才写，写完整份
    /// 写回。owner 是校准子系统自己——Runtime 只负责"到点了没有"，Executive 与
    /// 表达判定只读它算出来的读数。
    async fn flush_calibration(&mut self) -> Result<usize, crate::CalibrationStoreError> {
        if !self.calibration.is_dirty() {
            return Ok(0);
        }
        let Some(services) = self.services.clone() else {
            return Ok(0);
        };
        let records = self.calibration.records().cloned().collect::<Vec<_>>();
        services.calibration.save(&records).await?;
        self.calibration.mark_flushed();
        Ok(records.len())
    }

    /// 尚未消退的预测误差（只读，供诊断与测试断言）。
    #[must_use]
    pub const fn predictions(&self) -> &crate::ExpectationLedger {
        &self.predictions
    }

    /// Installs Core services and uses their model backend for planning.
    pub fn install_services(&mut self, services: CoreServices) {
        let mind_snapshot_provider = services.mind_snapshot_provider.clone();
        let planner =
            Planner::new(services.model.clone()).with_max_trace_depth(self.max_trace_depth);
        self.planner = Some(planner);
        self.services = Some(Arc::new(services));
        if let Some(provider) = mind_snapshot_provider {
            self.install_mind_snapshot_provider(provider);
        }
    }

    /// Installs the optional Mind v2 retrieval boundary. Retrieval is
    /// fail-soft and starts in shadow mode so V1-visible behavior is unchanged.
    #[must_use]
    pub fn with_mind_snapshot_provider(mut self, provider: Arc<dyn MindSnapshotProvider>) -> Self {
        self.install_mind_snapshot_provider(provider);
        self
    }

    pub fn install_mind_snapshot_provider(&mut self, provider: Arc<dyn MindSnapshotProvider>) {
        self.mind = Some(InstalledMindProvider {
            provider,
            limits: MindSnapshotLimits::default(),
            influence_mode: MindInfluenceMode::Shadow,
            timeout: DEFAULT_MIND_SNAPSHOT_TIMEOUT,
        });
    }

    /// Configures whether retrieved Mind state is disabled, shadow-only, or
    /// active. This has no effect until a provider is installed.
    #[must_use]
    pub fn with_mind_influence_mode(mut self, mode: MindInfluenceMode) -> Self {
        if let Some(mind) = self.mind.as_mut() {
            mind.influence_mode = mode;
        }
        self
    }

    pub fn set_mind_influence_mode(&mut self, mode: MindInfluenceMode) {
        if let Some(mind) = self.mind.as_mut() {
            mind.influence_mode = mode;
        }
    }

    pub fn set_mind_snapshot_limits(
        &mut self,
        limits: MindSnapshotLimits,
    ) -> Result<(), crate::MindValidationError> {
        limits.validate()?;
        if let Some(mind) = self.mind.as_mut() {
            mind.limits = limits;
        }
        Ok(())
    }

    pub fn set_mind_snapshot_timeout(&mut self, timeout: std::time::Duration) {
        if let Some(mind) = self.mind.as_mut() {
            mind.timeout = timeout.max(std::time::Duration::from_millis(1));
        }
    }

    #[must_use]
    pub fn planner(&self) -> Option<&Planner> {
        self.planner.as_ref()
    }

    #[must_use]
    pub fn services(&self) -> Option<&CoreServices> {
        self.services.as_deref()
    }

    /// Records how expectations turned out into the task that formed them.
    ///
    /// An expectation is a statement about what a turn expected to happen
    /// next, so recording its result is the only way the next round can tell
    /// "the tool reported an error" from "the thing I was waiting for never
    /// arrived" — the second is invisible in raw events.
    fn record_expectation_results(
        &mut self,
        resolved: Vec<crate::ResolvedExpectation>,
        observed: Option<&WorldEvent>,
    ) {
        let now = Utc::now();
        let tuning = self.predictions.tuning();
        for resolved in resolved {
            // **预测误差先取，再折成观察。** `observation_outcome` 把结算折成
            // "如期发生 / 没有发生"两种事实，而"她原以为会怎样、现实差了多少"
            // 是另一样东西——它只能从还攥在手里的这条预期上读出来，控制器在
            // 同一趟里就把终态删掉了。
            self.note_prediction_error(&resolved, observed, now, tuning);
            self.note_prediction_calibration(&resolved, observed, now);
            self.expectation_subjects.remove(&resolved.expectation.id);

            let Some(outcome) = crate::state::working_memory::observation_outcome(resolved.status)
            else {
                continue;
            };
            let observation = crate::state::working_memory::WorkingObservation::new(
                crate::state::working_memory::describe_expectation(
                    &resolved.expectation.expected_event,
                ),
                outcome,
            );
            match resolved.expectation.trace_root() {
                // The task that formed it is still around to hear the answer.
                Some(root) => {
                    let changes = self.cognitive.update_task(
                        root,
                        crate::TaskUpdate::Observation(observation),
                        Utc::now(),
                    );
                    self.note_state_transition(&changes);
                }
                // The task is over; the news waits for whoever speaks next in
                // this conversation.
                None => self.push_expectation_note(resolved.scope, observation),
            }
        }
    }

    /// 宿主那一侧（世界模型）此刻的置信度读数。
    ///
    /// 读一眼、不复制：世界知识那本账归世界模型所有，Core 只是把它端到规划
    /// 面前，让"她对世界的判断有多准"和"她叫的工具有多准"同时可被看见。
    fn world_confidence_readings(&self) -> Vec<crate::WorldConfidence> {
        let Some(source) = self.world_confidence.as_ref() else {
            return Vec::new();
        };
        let mut readings = source.0.world_confidence();
        readings.truncate(MAX_CALIBRATION_RECORDS);
        readings
    }

    /// 记下一次预测误差，并把它的情绪增量排进队。
    ///
    /// 情绪落点来自 `expectation_subjects`：预期登记时记下"这件事是关于谁的"，
    /// 结算时才知道该把这一记落在谁头上。找不到落点时误差**照样进账本**
    /// （它仍然抬高内部压力、仍然让下次判定更想开口），只是不改某个人的情绪——
    /// 那比猜一个人来改更诚实。
    ///
    /// **只有社交域的误差排队。** 工具与动作那几支一个都不排：工具超时是工具的事，
    /// 不是"她今天不顺"。排队与否由 [`crate::PredictionDomain::moves_affect`] 判，
    /// 与聚合里那道闸门是同一个判据——这里不另写一份"哪些算社交"的名单。
    fn note_prediction_error(
        &mut self,
        resolved: &crate::ResolvedExpectation,
        observed: Option<&WorldEvent>,
        now: DateTime<Utc>,
        tuning: crate::ExpectationTuning,
    ) {
        let Some(error) = crate::PredictionError::from_resolved(resolved, observed, now, tuning)
        else {
            return;
        };
        let subject = self
            .expectation_subjects
            .get(&resolved.expectation.id)
            .copied();
        if error.domain.moves_affect()
            && let Some(person_id) = subject
            && (self.pending_prediction_affect.contains_key(&person_id)
                || self.pending_prediction_affect.len() < MAX_PENDING_AFFECT_PULLS)
        {
            // 排的是**动因**：大小由统一的演化入口结合她此刻的状态算，
            // 这里不做任何"valence 减多少"的判断。
            let queued = self.pending_prediction_affect.entry(person_id).or_default();
            if queued.len() < MAX_PENDING_PREDICTION_MISSES {
                queued.push(PendingPredictionMiss::new(error.clone()));
            } else {
                self.note_diagnostic("prediction retry queue full for person");
            }
        } else if error.domain.moves_affect() && subject.is_some() {
            self.note_diagnostic("prediction retry queue person capacity reached");
        }
        self.predictions.record(error);
    }

    /// 预期误差的判据表。它与校准的判据表是两张表——前者管"差了多少"，
    /// 后者管"失误该记多久"，数值上互不派生。
    const fn expectation_tuning(&self) -> crate::ExpectationTuning {
        self.predictions.tuning()
    }

    /// 记一次**分域**的校准结果。
    ///
    /// 这是 `Prediction → Reality → PredictionError → Calibration` 里的第三步：
    /// 一条误差**记在它自己那个域头上**，而不是记在"她自己"头上——后者只有持续、
    /// 跨领域的失败才够得着（见 [`crate::CalibrationLedger::self_assessment`]）。
    ///
    /// **命中也要记。** 一个一直好用的工具本身是信息；只记失败会让置信度单向
    /// 衰减，用久了的工具必然被判成不可靠。
    ///
    /// 路由规则只有一条：工具域记两层（工具本身 + 宿主给它贴的领域标签，标签只有
    /// 宿主声明过才有），其余可校准的域各记自己那一档领域（`social` / `host` /
    /// `action`）。不在 [`crate::PredictionDomain::calibrates`] 里的域什么都不记——
    /// 这里不另写一份名单，与聚合里那道域闸门是同一个判据。
    fn note_prediction_calibration(
        &mut self,
        resolved: &crate::ResolvedExpectation,
        observed: Option<&WorldEvent>,
        now: DateTime<Utc>,
    ) {
        // **没有误差就没有读数。** `from_resolved` 返回 `None` 说的是"这次现实
        // 与预期没有差距"（被证实且她本来就有把握），把它压成 0.0 会白送一次命中
        // 或白记一次落空——计数与读数从此对不上账。它与
        // `CalibrationOutcome::from_status` 的"没试过不给读数"是同一条口径。
        let Some(magnitude) = crate::PredictionError::from_resolved(
            resolved,
            observed,
            now,
            self.expectation_tuning(),
        )
        .map(|error| error.magnitude) else {
            return;
        };
        // 折不出读数就**什么都不记**：撤回（她自己撤的、或这一轮被顶掉）不是
        // "这次不准"，没试过的东西不给读数。见 `CalibrationOutcome::from_status`。
        let Some(outcome) = crate::CalibrationOutcome::from_status(resolved.status, magnitude)
        else {
            return;
        };
        let subject = resolved.expectation.expected_event.subject();
        let domain = crate::PredictionDomain::from(&subject);
        if !domain.calibrates() {
            return;
        }
        if domain == crate::PredictionDomain::Tool {
            let crate::ExpectationSubject::Tool { operation } = subject else {
                return;
            };
            let _ = self.calibration.observe(
                crate::CalibrationScope::tool(operation.clone()),
                outcome,
                now,
            );
            if let Some(label) = self
                .tool_domains
                .get(&operation)
                .filter(|label| !label.trim().is_empty())
            {
                let _ = self.calibration.observe(
                    crate::CalibrationScope::domain(label.clone()),
                    outcome,
                    now,
                );
            }
            return;
        }
        let _ = self.calibration.observe(
            crate::CalibrationScope::domain(domain.as_str()),
            outcome,
            now,
        );
    }

    /// 记下宿主声明的"哪些工具属于同一片"。
    ///
    /// 每次取能力表时刷新：那是这份声明的唯一来源，也是它可能变化的地方。
    fn remember_tool_domains(&mut self, descriptors: &[crate::ActionDescriptor]) {
        for descriptor in descriptors {
            let (Some(tool), Some(domain)) = (descriptor.tool.as_deref(), descriptor.domain())
            else {
                continue;
            };
            self.tool_domains.insert(tool.to_owned(), domain.to_owned());
        }
    }

    /// 记一次工具结果（供测试与宿主诊断；生产路径上由
    /// [`Self::note_prediction_calibration`] 在每次预期结算时调用）。
    ///
    /// 它同时记工具与领域两层，所以在没有 store、没有事件的场景里也能复现
    /// 完整的校准行为。
    pub fn observe_tool_outcome(
        &mut self,
        operation: &str,
        status: crate::ExpectationStatus,
        now: DateTime<Utc>,
    ) -> Option<crate::ConfidenceRecord> {
        let outcome = crate::CalibrationOutcome::from_status(status, 1.0)?;
        let record = self
            .calibration
            .observe(crate::CalibrationScope::tool(operation), outcome, now)
            .ok()?;
        if let Some(domain) = self
            .tool_domains
            .get(operation)
            .filter(|domain| !domain.trim().is_empty())
        {
            let _ = self.calibration.observe(
                crate::CalibrationScope::domain(domain.clone()),
                outcome,
                now,
            );
        }
        Some(record)
    }

    /// 她在某个工具上还值不值得试。
    ///
    /// 收窄的是**端给模型看的那张表**：反复不准的工具这一轮不再出现，于是
    /// "预测错了然后照样再错一次"这条最浪费的路被提前掐掉。置信度会随时间
    /// 恢复，所以她不是被永久除名。
    fn tool_is_unusable(&self, tool: &str, now: DateTime<Utc>) -> bool {
        self.calibration
            .is_unusable(&crate::CalibrationScope::tool(tool), now)
    }

    /// 记下"这条预期是关于谁的"，供它落空时找情绪的落点。
    fn remember_expectation_subject(&mut self, id: crate::ExpectationId, event: &WorldEvent) {
        let Some(person_id) = event_person_id(event).or_else(|| match event.scope() {
            EventScope::Person { person_id } => Some(person_id),
            _ => None,
        }) else {
            return;
        };
        if !self.expectation_subjects.contains_key(&id) {
            // 淘汰按**表里的活条目**数，而不是队列长度：已经结算掉的 id 会留在
            // 队列里当墓碑，按队列长度淘汰会把还活着的条目挤掉，而表其实没满。
            while self.expectation_subjects.len() >= MAX_EXPECTATION_SUBJECTS {
                let Some(expired) = self.expectation_subject_order.pop_front() else {
                    break;
                };
                self.expectation_subjects.remove(&expired);
            }
            self.expectation_subject_order.push_back(id);
        }
        self.expectation_subjects.insert(id, person_id);
    }

    /// 记下最近见过的未结之事归属（有界、去重、最近的在后面）。
    fn remember_tick_owner(&mut self, event: &WorldEvent) {
        let owner = open_loop_owner_for_event(event);
        if let Some(index) = self.tick_owners.iter().position(|known| *known == owner) {
            self.tick_owners.remove(index);
        }
        self.tick_owners.push_back(owner);
        while self.tick_owners.len() > MAX_TICK_OWNERS {
            self.tick_owners.pop_front();
        }
    }

    /// **把这一轮她想的事写进工作记忆。**
    ///
    /// 念头此前只进了 `PlannerInput`（模型看得到），但 `TaskUpdate::Thoughts`
    /// 全仓没有一个调用点——工作记忆里的 `thoughts` 永远是空的，"她此刻在想什么"
    /// 因此没有留在认知状态里。写入点必须在 `&mut self` 的那一层：装配上下文是
    /// 只读的，改状态要走 `update_task` 这个唯一的门。
    fn record_task_thoughts(&mut self, root: crate::EventId, thoughts: &[crate::Thought]) {
        if thoughts.is_empty() {
            return;
        }
        let now = Utc::now();
        let mut set = crate::ThoughtSet::new();
        for thought in thoughts {
            set.insert(thought.clone(), now, self.thought_tuning);
        }
        let changes = self
            .cognitive
            .update_task(root, crate::TaskUpdate::Thoughts(&set), now);
        self.note_state_transition(&changes);
    }

    /// 她此刻在不在场（安静多久了）。
    #[must_use]
    pub fn activity_state(&self, now: DateTime<Utc>) -> crate::ActivityState {
        self.ticks.activity_at(now)
    }

    /// 下一拍什么时候到——宿主据此决定要不要叫醒她，而不是自己定周期。
    #[must_use]
    pub fn next_tick_at(&self, now: DateTime<Utc>) -> Option<(crate::TickKind, DateTime<Utc>)> {
        self.ticks.next_due_at(now)
    }

    /// 最近几拍的账（新的在后）。
    pub fn tick_log(&self) -> impl Iterator<Item = &crate::TickReport> {
        self.tick_log.iter()
    }

    /// 她离线时想出来的念头（全部归属的合计）。
    ///
    /// **只有测试读它**，所以它跟着测试一起编译（见 [`OfflineThoughts::iter`]）；
    /// 生产侧的装配走 [`Self::hydrate_planner_context`] 里那条**按归属过滤**的路，
    /// 不是这一条，宿主也没有任何一处读它。
    #[cfg(test)]
    fn offline_thoughts(&self) -> impl Iterator<Item = &crate::Thought> {
        self.offline_thoughts.iter()
    }

    /// **没有外部消息时，她自己按节拍维护。**
    ///
    /// 一次调用把到点的每一拍各跑一遍（从快到慢），每一拍**自带预算**：
    /// 时间、模型/工具调用、读多少条记忆、想多少条念头。预算用尽就停下，
    /// 剩下的留到下一拍——这是"低频维护"与"无限思考"的分界。
    ///
    /// 调度在这里，**思考内容不在这里**：衰减交回 `CognitiveState` 的 Elapsed 迁移、
    /// 预期结算交回 `ExecutiveController`、校准读数是账本自己算的、念头由
    /// [`crate::think`] 生成。这个方法只负责"到点了没有、跑得起跑不起、跑完记一笔"。
    pub async fn run_due_ticks(&mut self, now: DateTime<Utc>) -> Vec<crate::TickReport> {
        let due = self.ticks.due_at(now);
        let mut reports = Vec::with_capacity(due.len());
        for kind in due {
            let activity = self.ticks.activity_at(now);
            let budget = crate::TickBudget::for_kind(kind).quietened(activity);
            let mut spend = crate::TickSpend::default();
            let mut report = crate::TickReport::new(kind, activity, now);
            match kind {
                crate::TickKind::Fast => {
                    self.tick_fast(&mut report).await;
                }
                crate::TickKind::Normal => {
                    self.tick_normal(&mut report).await;
                }
                crate::TickKind::Reflection => {
                    self.tick_reflection(&mut report, now, budget, &mut spend)
                        .await;
                }
                crate::TickKind::Maintenance => {
                    self.tick_maintenance(&mut report, now).await;
                }
            }
            // 时间那一项预算：超了就如实记下来，但这一拍该做的已经做完了——
            // 记下来是为了让下一拍的手更紧，而不是把工作丢掉一半。
            if budget.expired(report.spend().elapsed) {
                report.stop_for_budget("time");
            }
            self.ticks.mark_ran(kind, now);
            report.charge(spend);
            report.finish(now);
            if self.tick_log.len() >= MAX_TICK_LOG {
                self.tick_log.pop_front();
            }
            self.tick_log.push_back(report.clone());
            reports.push(report);
        }
        reports
    }

    /// 快节拍：把即时路径上攒下的东西落干净。
    async fn tick_fast(&mut self, report: &mut crate::TickReport) {
        if self.services.is_some() {
            let pending = self.flush_prediction_affect().await;
            if pending == 0 {
                report.note("flushed pending prediction errors");
            } else {
                report.note(format!("prediction errors awaiting persistence: {pending}"));
            }
        }
        self.settle_due_expectations();
        report.note("settled due expectations");
    }

    /// 常规节拍：结算 + 收拾工作痕迹。
    async fn tick_normal(&mut self, report: &mut crate::TickReport) {
        self.settle_due_expectations();
        report.note("settled due expectations");
        let pending = self.executive.snapshot().pending_expectations.len();
        report.note(format!("pending expectations: {pending}"));
    }

    /// 复盘节拍：预期复盘、校准复查、未结之事复盘、**她自己想点事**。
    async fn tick_reflection(
        &mut self,
        report: &mut crate::TickReport,
        now: DateTime<Utc>,
        budget: crate::TickBudget,
        spend: &mut crate::TickSpend,
    ) {
        // ① 预期复盘：到点的先结算，再看还剩几件没兑现的。
        self.settle_due_expectations();
        let pending = self.executive.snapshot().pending_expectations.len();
        report.note(format!("expectation review: {pending} still pending"));

        // ② 预测校准复查：她最近准不准。账本自己是按时间读的，这里只读一次读数。
        let assessment = self.calibration.self_assessment(now);
        report.note(format!(
            "calibration review: observed={} struggling={} confidence={:?}",
            assessment.observed_scopes(),
            assessment.struggling_scopes(),
            assessment.confidence()
        ));
        // ②′ **账本落库。** 落库这件事归校准子系统，节奏归这一拍：复盘是它唯一
        //     的写入点，所以"重启之后就忘了自己记过什么"只可能漏掉最后六小时。
        //     写失败如实记在账上（诊断面看得见），但这一拍照常跑完——它不该因为
        //     一次存储抖动而中断。
        match self.flush_calibration().await {
            Ok(0) => {}
            Ok(written) => report.note(format!("calibration flush: {written} scopes")),
            Err(_) => report.note("calibration flush failed"),
        }

        // ③ 未结之事复盘：她手上那几摊事里还有多少件没做完。
        if let Some(services) = self.services.clone() {
            let owners = self
                .tick_owners
                .iter()
                .rev()
                .take(MAX_TICK_OWNERS_REVIEWED)
                .cloned()
                .collect::<Vec<_>>();
            let mut unfinished = 0;
            let mut reviewed = 0;
            for owner in owners {
                let Ok(loops) = services.open_loops.list(&owner, RECALL_LIMIT).await else {
                    continue;
                };
                reviewed += loops.len();
                unfinished += loops
                    .iter()
                    .filter(|open_loop| open_loop.lifecycle_at(now).is_unfinished())
                    .count();
            }
            report.note(format!(
                "open-loop review: {unfinished} unfinished of {reviewed} reviewed"
            ));
        }

        // ④ **她自己想点事**（只要这一拍还有念头额度）。这是离线认知的落点：
        //    先按低成本的读法取一批记忆，再从它们与未结之事里折出念头，然后
        //    在深度上限/显著度门槛/条数额度三道闸门下**最多再往外想一层**。
        if budget.thoughts > 0
            && let Some((thoughts, wake_request)) = self.think_offline(now, budget, spend).await
        {
            report.note(format!(
                "thought: {} offline, deepest depth {}",
                thoughts.len(),
                thoughts
                    .iter()
                    .map(crate::Thought::depth)
                    .max()
                    .unwrap_or(0)
            ));
            if let Some(wake_request) = wake_request {
                report.note_wake_request(wake_request);
            }
        }
    }

    /// 维护节拍：衰减、过期、清理、陈旧状态。
    async fn tick_maintenance(&mut self, report: &mut crate::TickReport, now: DateTime<Utc>) {
        // Store-backed state already owns its drift clock. The maintenance
        // interval may include time before this person's last write.
        let elapsed = now
            .signed_duration_since(self.ticks.last_run_at(crate::TickKind::Maintenance))
            .to_std()
            .unwrap_or_default();
        if self.cognitive.person_owner().is_some() {
            let mut reducer = crate::StateReducer::new(
                self.services.clone(),
                &mut self.cognitive,
                &self.affect_transition,
            );
            match reducer.refresh_person_state().await {
                Ok(()) => report.note("decay: person state refreshed from stores"),
                Err(failure) => report.note(format!(
                    "decay: person state refresh pending ({})",
                    failure.kind
                )),
            }
        } else if !elapsed.is_zero() {
            match self.cognitive.apply(
                crate::state::cognitive::StateInput::Elapsed { elapsed },
                now,
                crate::AffectTuning::default(),
            ) {
                Ok(changes) => {
                    self.note_state_transition(&changes);
                    report.note(format!("decay: elapsed {}s applied", elapsed.as_secs()));
                }
                Err(_) => report.note("decay: elapsed application rejected"),
            }
        }

        // ② **记忆痕迹的衰减落盘。** 激活度按时间读得出来，但读出来的衰减不会
        //    自己回到库里——不落盘的话，半年前那件事今天读到的还是当初那个数，
        //    "她早该淡了"就没有发生过。这一拍把它写回，读多少条由预算管着。
        let settled = self.settle_memory_traces(now).await;
        if settled > 0 {
            report.note(format!("memory decay: {settled} traces settled"));
        }

        // ③ 过期：离线想出来的念头到点就该沉下去。
        let before = self.offline_thoughts.len();
        self.offline_thoughts.retain_alive(now);
        report.note(format!(
            "expiration: thoughts {} -> {}",
            before,
            self.offline_thoughts.len()
        ));

        // ④ 清理：有界缓存按容量修剪（这里只碰自己这一份账）。
        while self.tick_log.len() > MAX_TICK_LOG {
            self.tick_log.pop_front();
        }
        report.note("cleanup: bounded caches trimmed");
    }

    /// 把按时间沉下去的激活度写回痕迹（每拍最多 `budget.memories` 条）。
    ///
    /// 冲突（另一个 runtime 同时改了同一条）直接跳过：那次以对方为准，
    /// 下一次维护还会再算一遍。
    async fn settle_memory_traces(&mut self, now: DateTime<Utc>) -> usize {
        let Some(services) = self.services.as_ref() else {
            return 0;
        };
        let Some(scope) = self.tick_scope() else {
            return 0;
        };
        let Ok(traces) = services
            .memory_traces
            .list(&[scope], now - chrono::Duration::days(3650), RECALL_LIMIT)
            .await
        else {
            return 0;
        };
        let mut settled = 0;
        for trace in traces {
            let decayed = trace.settled_at(now, self.trace_tuning);
            if decayed.version() == trace.version() {
                continue;
            }
            if services.memory_traces.upsert(&decayed).await.is_ok() {
                settled += 1;
            }
        }
        settled
    }

    /// 这一拍按哪个**归属**干活（最近见过的那一摊）。
    ///
    /// `Global` 会被跳过：它不是一个"她跟谁/在哪个会话里"的位置，按它读记忆读不到
    /// 任何一片，折出来的念头也就说不出自己是谁的事。这与未结之事的归属取法是同一条
    /// （`open_loop_owner_for_event` 之外没有第三套）。
    fn tick_owner(&self) -> Option<crate::Owner> {
        self.tick_owners
            .iter()
            .rev()
            .copied()
            .find(|owner| !owner.is_global())
    }

    /// 这一拍按哪个记忆作用域读库（[`Self::tick_owner`] 的另一种写法）。
    fn tick_scope(&self) -> Option<crate::MemoryScope> {
        self.tick_owner().map(memory_scope_for_owner)
    }

    /// 离线想一会儿：读一批记忆 → 折出念头 → 在有闸门的前提下再往外想一层。
    ///
    /// 返回 `None` 表示这一拍没想（没有可读的东西、或预算不允许）。
    async fn think_offline(
        &mut self,
        now: DateTime<Utc>,
        budget: crate::TickBudget,
        spend: &mut crate::TickSpend,
    ) -> Option<(crate::ThoughtSet, Option<WakeRequest>)> {
        let services = self.services.as_ref()?;
        let owner = self.tick_owner()?;
        let scope = memory_scope_for_owner(owner);
        let limit = budget.memories.min(RECALL_LIMIT as u32) as usize;
        if limit == 0 {
            return None;
        }
        // 查询词是空的：离线时没有"这一轮说了什么"，按重要度取她最放不下的那几条。
        let query = crate::MemoryQuery::new_truncating(scope, String::new(), limit);
        let memories = services.memory.recall(&query).await.ok()?;
        spend.charge_memories(budget, memories.len() as u32).ok()?;

        let unfinished = self.unfinished_open_loops(now).await;
        let fresh = crate::think(
            &crate::ThinkInput {
                memories: &memories,
                open_loops: &unfinished,
                prediction_errors: &[],
                goals: &[],
                affect: self.cognitive.affect(),
                now,
            },
            self.thought_tuning,
        );
        let mut set = fresh.clone();
        // 再往外想一层：`think_deeper` 自己按深度/显著度/额度闸门停，这里循环
        // 到它想不出来为止——**每一轮都从预算里扣**，所以循环次数天然有界。
        for _ in 0..budget.max_thought_depth {
            let derived =
                crate::thought::think_deeper(&set, now, self.thought_tuning, budget, spend);
            if derived.is_empty() {
                break;
            }
            for thought in derived {
                set.insert(thought, now, self.thought_tuning);
            }
        }
        // 这一拍想出来的就是她此刻脑子里的事：旧的按寿命留着，新的并进去。
        // **归属是这一拍读库的那一个**——念头正文就是从那一份记忆里抄来的，
        // 所以它属于谁不靠猜。
        for thought in set.iter() {
            self.offline_thoughts
                .insert(owner, thought.clone(), now, self.thought_tuning);
        }
        self.offline_thoughts.retain_alive(now);
        let pressure = set.pressure(now, self.thought_tuning);
        let wake_request = (pressure >= WAKE_PRESSURE_THRESHOLD)
            .then(|| {
                set.strongest(now, self.thought_tuning)
                    .and_then(|thought| WakeRequest::from_thought(owner, thought, pressure, now))
            })
            .flatten()
            .filter(|request| self.wake_requests.enqueue(request.clone(), now));
        Some((set, wake_request))
    }

    /// 她名下还没做完的事（按最近见过的归属查，有界）。
    async fn unfinished_open_loops(&self, now: DateTime<Utc>) -> Vec<crate::OpenLoopActivation> {
        let Some(services) = self.services.as_ref() else {
            return Vec::new();
        };
        let owners = self
            .tick_owners
            .iter()
            .rev()
            .take(MAX_TICK_OWNERS_REVIEWED)
            .cloned()
            .collect::<Vec<_>>();
        let mut loops = Vec::new();
        for owner in owners {
            let Ok(listed) = services.open_loops.list(&owner, RECALL_LIMIT).await else {
                continue;
            };
            loops.extend(
                listed
                    .into_iter()
                    .filter(|open_loop| open_loop.lifecycle_at(now).is_unfinished()),
            );
        }
        crate::activate_open_loops(&loops, "", now, self.expression.parameters().open_loop)
    }

    /// Retry bounded, in-process prediction effects through the reducer.
    /// Stores own drift; only their confirmed receipts become state changes.
    async fn flush_prediction_affect(&mut self) -> usize {
        let people = self
            .pending_prediction_affect
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for person_id in people {
            // Keep pending work in place across awaits, including cancellation.
            // One person's unavailable port must not block the others.
            while let Some(pending) = self
                .pending_prediction_affect
                .get_mut(&person_id)
                .and_then(|queued| queued.iter_mut().find(|miss| !miss.is_complete()))
            {
                let mut reducer = crate::StateReducer::new(
                    self.services.clone(),
                    &mut self.cognitive,
                    &self.affect_transition,
                );
                let result = reducer.apply_prediction_miss(person_id, pending).await;
                let changes = reducer.into_changes();
                self.note_state_transition(&changes);
                if let Err(failure) = result {
                    self.note_diagnostic(format!(
                        "prediction retry pending: person={person_id} port={} committed={}",
                        failure.kind, failure.applied_before_failure,
                    ));
                    break;
                }
            }
        }
        self.pending_prediction_affect.retain(|_, queued| {
            queued.retain(|miss| !miss.is_complete());
            !queued.is_empty()
        });
        self.pending_prediction_affect.values().map(Vec::len).sum()
    }

    /// **Core 的表达闸门。**
    ///
    /// 它读的是她自己的状态——情绪、关系、尚未闭合的事、还没消化的预测误差——
    /// 而不是模型。普通的 `Speak` / `Silence` / `Wait` 都形成提案，交给模型做一次
    /// 有界复核；结构性禁令与自主 tick 的宿主硬门仍在模型前结束。
    ///
    /// 两条路进这道闸门：入站消息，以及**带了宿主读数的 tick**（自主续聊与主动
    /// 接触）。其余事件（工具结果、提醒、心跳、没带读数的旧式 tick）不是"表达
    /// 机会"：它们要不要花一轮，仍然由既有的注意力闸门决定。
    ///
    /// 顺带把这一轮的记忆编码判据一起算出来：两件事读的是同一批状态，
    /// 分两处算只会让它们慢慢漂开。
    fn appraise_expression(
        &self,
        event: &WorldEvent,
        attention: AttentionResult,
        input: &PlannerInput,
    ) -> Option<ExpressionGate> {
        // **一个回合认一次钟**，两条路共用：判定、裁决、决策记录读的必须是同一刻，
        // 否则"她当时的情绪"与"账本记下的时刻"会差出一次判定的时长。
        let now = Utc::now();
        if matches!(event.kind(), WorldEventKind::AutonomousConversationTick(_)) {
            return self.initiative_expression_gate(event, attention, input, now);
        }
        if !matches!(event.kind(), WorldEventKind::MessageReceived(_)) {
            return None;
        }
        let scope = crate::executive::ExecutiveScope::for_event(event);
        // **裁决先于判定**：这一轮许不许开口是 Executive 的事（配额 / 冷却 /
        // 负载 / 有没有落点），"她有多想说"才是判定的事。两者都会算，但只有
        // 都点头才轮到模型。
        //
        // 入站消息总是"冲她来的"，所以冷却与负载那两道只压主动开口的闸门
        // 在这里不参与；真正会挡下它的只有配额与落点。
        let verdict = self.executive.evaluate_expression(
            &scope,
            &crate::ExpressionRequest::inbound(target_of_event(event).is_some()),
            now,
        );
        let assessment = self.expression.assess(
            &ExpressionInput {
                source: crate::ExpressionSource::Inbound { event, attention },
                affect: input.affect,
                // **她是谁，和"她现在怎么样"一样是判定的输入。** 自模型缺席
                // （V1 宿主、空快照、`MindInfluenceMode::Disabled`）时是 `None`，
                // 判定就只按当下状态走——与接线之前逐位相同。
                personality: input
                    .mind
                    .self_model()
                    .map(crate::PersonalityFactors::from_snapshot),
                self_assurance: self.calibration.self_assessment(now),
                relation: input.relation,
                activations: &input.activated_open_loops,
                goals: &input.goals,
                pending_expectations: self.executive.pending_expectation_count_for(&scope),
                pending_expectation_ids: &self
                    .executive
                    .pending_expectation_ids_for(&scope, MAX_PENDING_EXPECTATION_IDS),
                conversation: input.state.conversation.as_ref(),
                prediction_pressure: self.predictions.pressure_for(&scope, now),
                thought_pressure: crate::expression_pressure_of(
                    &input.thoughts,
                    now,
                    self.thought_tuning,
                ),
                now,
            },
            verdict,
        );
        Some(ExpressionGate::Assessed(self.finish_expression_pass(
            event, attention, input, assessment, now,
        )))
    }

    /// **主动开口那一轮的判定**：用事件上的宿主读数，在回合里判**一次**。
    ///
    /// 宿主读数（`context` / `candidate` / `tuning`）全部来自 tick 事件——没有入站
    /// 消息的回合，这是 Core 唯一能拿到的"为什么这一轮存在"。三条都缺时返回 `None`：
    /// 那一轮没有可判的依据，表达闸门不参与（旧宿主与群聊续聊正是这样），要不要花
    /// 一轮仍旧只由注意闸门回答——与读数上事件之前逐位相同。
    ///
    /// 判定分两段，边界是"这是不是她有多想说"：
    ///
    /// 1. **判定之前**（[`prejudged_initiative_silence`]）：没有落点、没有一条有据可依
    ///    的理由、电量不够。这三条不产生冲动读数，所以不编一份评估出来。
    /// 2. **判定**：宿主那三道全局闸门与 Executive 的裁决并成同一个 `verdict`，
    ///    再跑同一套表达判定。宿主那把显著度尺子随信号进判定
    ///    （[`crate::InitiativeSignals::minimum_salience`]），不再由宿主在外面比第二次。
    fn initiative_expression_gate(
        &self,
        event: &WorldEvent,
        attention: AttentionResult,
        input: &PlannerInput,
        now: DateTime<Utc>,
    ) -> Option<ExpressionGate> {
        let WorldEventKind::AutonomousConversationTick(tick) = event.kind() else {
            return None;
        };
        let (Some(context), Some(candidate), Some(tuning)) =
            (tick.context, tick.candidate, tick.tuning)
        else {
            return None;
        };
        // 落点：会话里的续聊落在会话上，主动找某个人落在人上。它同时是表达约束里的
        // 目标与"这一轮说给谁听"。
        let target = match event.scope() {
            EventScope::Conversation { conversation_id } => {
                crate::SpeakTarget::Conversation(conversation_id)
            }
            EventScope::Person { person_id } => crate::SpeakTarget::Person(person_id),
            EventScope::Goal { .. } | EventScope::Global => return None,
        };
        if let Some(reason) = prejudged_initiative_silence(context, candidate) {
            return Some(ExpressionGate::Prejudged {
                reason,
                judged_at: now,
            });
        }
        // 判据表不合法只可能来自编程错误：它进门时已经在事件校验里过了一遍
        // （`AutonomousConversationTickEvent::validate`）。真出现时按"没有理由"处理
        // ——主动开口可以被放弃，不该因为它把回合带崩；留痕在决策账本的理由里。
        let open_loop_summary = input
            .activated_open_loops
            .iter()
            .max_by(|left, right| left.activation().total_cmp(&right.activation()))
            .map(|activation| activation.summary());
        let signals = crate::proactive::project_initiative(
            candidate,
            tuning,
            target,
            context.minimum_salience(),
            tick.activity.as_deref(),
            open_loop_summary,
        )
        .unwrap_or_default();
        let Some(signals) = signals else {
            return Some(ExpressionGate::Prejudged {
                reason: crate::ExpressionSilenceReason::NoGroundedSignal,
                judged_at: now,
            });
        };
        // **作用域跟着落点走**：对人说的那条记在**那个人**名下（宿主那本按人的冷却
        // 账、投递之后按人记的那本账都在这个作用域上，与并进回合之前的判定一致）；
        // 对会话说的一条记在**那段会话**名下——群聊那条的落点本来就是会话，把它记到
        // 某个成员头上会让"这个群刚开过口"变成"这个人刚开过口"。
        // **作用域跟着落点走**，而落点就是事件作用域：对人说的那条记在**那个人**
        // 名下（宿主那本按人的冷却账、投递之后按人记的那本账都在这个作用域上），
        // 对会话说的一条记在**那段会话**名下——群聊那条的落点本来就是会话，把它记到
        // 某个成员头上会让"这个群刚开过口"变成"这个人刚开过口"。
        let scope = crate::executive::ExecutiveScope::for_event(event);
        let verdict = self.executive.evaluate_expression(
            &scope,
            &crate::ExpressionRequest {
                addressed: false,
                urgency: 0.0,
                deliverable: candidate.delivery_available(),
                system_load: Some(context.system_load()),
            },
            now,
        );
        // 宿主那本全局账与 Executive 的裁决**同一层**：两者都是"此刻许不许"，
        // 不是"她有多想说"。日上限优先于冷却（与并进回合之前那两道的顺序一致）。
        let verdict = if context.global_daily_limit_reached() {
            crate::ExpressionVerdict::Veto(crate::ExpressionVetoReason::DailyLimitReached)
        } else if context.global_cooldown_active() {
            crate::ExpressionVerdict::Veto(crate::ExpressionVetoReason::CooldownActive)
        } else {
            verdict
        };
        let assessment = self.expression.assess(
            &ExpressionInput {
                source: crate::ExpressionSource::Initiative(&signals),
                affect: input.affect,
                personality: input
                    .mind
                    .self_model()
                    .map(crate::PersonalityFactors::from_snapshot),
                self_assurance: self.calibration.self_assessment(now),
                relation: input.relation,
                activations: &input.activated_open_loops,
                goals: &input.goals,
                pending_expectations: self.executive.pending_expectation_count_for(&scope),
                pending_expectation_ids: &self
                    .executive
                    .pending_expectation_ids_for(&scope, MAX_PENDING_EXPECTATION_IDS),
                // 主动开口这条路上"当前会话"只在续聊时有：会话作用域的 tick 带着它，
                // 于是"她刚在这个会话里说过话"的重复压力照旧参与；主动找某个人时
                // 没有会话（落点是人），与判定并进回合之前一致。
                conversation: input.state.conversation.as_ref(),
                prediction_pressure: self.predictions.pressure_for(&scope, now),
                thought_pressure: crate::expression_pressure_of(
                    &input.thoughts,
                    now,
                    self.thought_tuning,
                ),
                now,
            },
            verdict,
        );
        Some(ExpressionGate::Assessed(self.finish_expression_pass(
            event, attention, input, assessment, now,
        )))
    }

    /// 判定之后那两件事：这一轮的记忆编码，以及"模型会看到的"那一份。
    ///
    /// **顺带把冲动处置取出来**（[`ExpressionAssessment::disposition`]）：它需要的
    /// 两样东西（判定结果与参数表）在这里同时现成，**换任何别的地方取都得重算判据**，
    /// 而重算出来的第二份判据迟早会与这一份分叉。参数表走
    /// `self.expression.parameters()`——与判定自己读的是同一份（`&self`，无副作用）。
    fn finish_expression_pass(
        &self,
        event: &WorldEvent,
        attention: AttentionResult,
        input: &PlannerInput,
        assessment: ExpressionAssessment,
        now: DateTime<Utc>,
    ) -> ExpressionPass {
        // 编码判定住在记忆层（v2：`memory_trace → encoding → …`）；这里只把
        // 它需要的那份预测误差压力递过去。
        let scope = crate::executive::ExecutiveScope::for_event(event);
        let prediction_error = self.predictions.pressure_for(&scope, now);
        let evidence = crate::memory::encoding::encoding_evidence(
            event,
            attention,
            input,
            &assessment,
            prediction_error,
        );
        let disposition = assessment.disposition(self.expression.parameters());
        let encoding = crate::EncodingStrength::compute(
            evidence,
            self.expression.parameters().memory_encoding,
        );
        ExpressionPass {
            assessment,
            disposition,
            encoding,
            encoding_evidence: evidence,
        }
    }

    /// 把一次"想说但现在不说"落成一件未结之事。
    ///
    /// **这是 Wait 与 Silence 的分界线。** 沉默结束于这一轮，而等待必须跨过
    /// 时间活下来——所以它写进 `OpenLoopStore`，由同一套到点机制在之后某个
    /// 时刻把她重新叫回来。不落库的"等一等"只是一次措辞更委婉的放弃。
    async fn note_expression_wait(&mut self, event: &WorldEvent, wait: &ExpressionWait) {
        let Some(services) = self.services.clone() else {
            return;
        };
        let now = Utc::now();
        let due_at = wait
            .until()
            .map(|until| until.min(now + chrono::Duration::seconds(MAX_EXPRESSION_WAIT_SECS)));

        // **她已经在等的那件事，就不再造第二件。** `Wait` 分三支，前两支各自带着它在
        // 等的对象（见 `ExpressionWait` 的字段），这里按那个对象去接：
        //
        // - `DeferredToDeadline`：等的是**一件已有的未结之事**。正确动作是把它往后排
        //   （`defer`），而不是照着同一句话再记一条——以前这里只按 summary 字符串去重，
        //   措辞一变就会多出一件"未结之事"，她的上下文最后被自己的回声填满，而
        //   **那件事本身从来没被往后排过**。
        // - `AwaitingOtherPerson`：等的是**某一条预期**。它自己的结算由预期账本管，
        //   这里只留一件指向那条预期的未结之事（去重键按预期 id，跨事件稳定），好让她
        //   在那条预期了结之后被叫回来重新判一次。
        // - `LowEnergyMoment`：没有等待对象，就是"缓一缓"，按这一轮的事件记。
        if let Some(open_loop_id) = wait.open_loop_id()
            && services
                .open_loops
                .defer(open_loop_id, due_at, now)
                .await
                .is_ok()
        {
            return;
        }
        // 那条已经不在了（被了结或过期）：往下走，按新的一条记。
        let summary = wait.summary().trim();
        if summary.is_empty() {
            return;
        }
        let owner = open_loop_owner_for_event(event);
        let dedupe_key = wait.expectation_id().map_or_else(
            || format!("expression-wait:{}", event.id()),
            |expectation_id| format!("expression-wait:expectation:{expectation_id}"),
        );
        // 同一件事已经在等，就不再记一条：否则每一条旁听消息都会多出一件
        // "未结之事"，下一轮的上下文会被她自己的回声填满。
        if let Ok(existing) = services.open_loops.list(&owner, 32).await
            && existing.iter().any(|open_loop| {
                open_loop.is_active()
                    && (open_loop.summary() == summary
                        || open_loop.dedupe_key() == Some(dedupe_key.as_str()))
            })
        {
            return;
        }
        let salience = (40.0 + wait.urgency() * 50.0).round().clamp(0.0, 100.0) as u8;
        let draft = crate::OpenLoopDraft::new(owner, crate::OpenLoopKind::FollowUp, summary)
            .and_then(|draft| draft.with_salience(salience))
            .and_then(|draft| draft.with_dedupe_key(Some(dedupe_key)));
        if let Ok(draft) = draft {
            let draft = draft
                .with_due_at(due_at)
                .with_source_message_id(event.source_message_id());
            let _ = services.open_loops.create(&draft).await;
        }
    }

    /// 把这一轮的经历**喂进痕迹账本**。
    ///
    /// 这是 `attention → memory trace → long-term consolidation` 的中间那一跳：
    /// 它**不写记忆**，只累积"这件事最近老在发生"。成熟与否由
    /// [`crate::MemoryTrace::is_ripe`] 回答，而升格是一次记忆写入，发生在宿主的
    /// 反思节拍上（[`crate::settle`]）——写记忆有代价，不该由每条消息的热路径触发。
    ///
    /// 已经升格过的那一片走**强化**：抬那条已有的记忆，不再写第二条。
    async fn absorb_memory_trace(&mut self, event: &WorldEvent, pass: &ExpressionPass) {
        if !self.traced_events.insert(event.id()) {
            return;
        }
        // 痕迹挂在她名下：会话作用域的事件挂会话，其余按人。
        let scope = match event.scope() {
            EventScope::Conversation { conversation_id } => {
                crate::MemoryScope::Conversation(conversation_id)
            }
            EventScope::Person { person_id } => crate::MemoryScope::Person(person_id),
            EventScope::Goal { .. } | EventScope::Global => return,
        };
        let Some(services) = self.services.clone() else {
            return;
        };
        let summary = trace_summary(event);
        if summary.trim().is_empty() {
            return;
        }
        let key = crate::trace_key(&summary);
        if key.is_empty() {
            return;
        }
        let now = Utc::now();
        let existing = match crate::MemoryTraceStore::list(
            services.memory_traces.as_ref(),
            &[scope],
            now - chrono::Duration::days(MEMORY_TRACE_LOOKBACK_DAYS),
            MAX_MEMORY_TRACE_LIST,
        )
        .await
        {
            Ok(listed) => listed.into_iter().find(|trace| trace.key() == key),
            // 读不到就这一轮不吸收：拿"没有痕迹"当起点会把它从零重算，
            // 而库里那条真实的累计量会被覆盖成一小截。
            Err(_) => return,
        };
        let observation = crate::TraceObservation {
            scope,
            key,
            summary,
            kind: crate::MemoryKind::Event,
            evidence: pass.encoding_evidence,
            occurred_at: now,
        };
        let Ok(absorption) = crate::absorb(
            existing.as_ref(),
            &observation,
            now,
            self.trace_tuning,
            self.expression.parameters().memory_encoding,
        ) else {
            return;
        };
        match absorption {
            crate::TraceAbsorption::Accumulating(trace)
            | crate::TraceAbsorption::Debounced(trace) => {
                let _ =
                    crate::MemoryTraceStore::upsert(services.memory_traces.as_ref(), &trace).await;
            }
            crate::TraceAbsorption::Reinforced {
                trace,
                memory_id,
                gain,
            } => {
                // 强化先于记账：抬不动那条记忆时痕迹仍要如实记下"又发生了一次"，
                // 否则下一次还会照着同一个数再试。
                let _ = crate::platform::ports::MemoryStore::reinforce(
                    services.memory.as_ref(),
                    scope,
                    memory_id,
                    gain,
                )
                .await;
                let _ =
                    crate::MemoryTraceStore::upsert(services.memory_traces.as_ref(), &trace).await;
            }
        }
    }

    /// **未结之事抬知觉。** 在注意力闸门之前问一句"有没有一件没做完的事跟这条有关"。
    ///
    /// 为什么必须在闸门**之前**：本身就是 `Ignore` / `ObserveOnly` 的事件，原先在
    /// 闸门处直接返回，永远走不到后面那段"装载未结之事、算激活度"。于是一条提到
    /// 旧事的普通群聊消息，恰恰在她最该被提醒的时候被丢掉——这正是"未完成的事"
    /// 该有的作用没落到 attention 上的原因。
    ///
    /// 代价是有界的：只在**本来就要被丢掉**的那一分支上多读一次未结之事（上限
    /// 32 条），够扎眼的事件一次都不多花。抬起来的上限是 `Attend`，永远不会变成
    /// `MustHandle`（见 [`crate::motivation::open_loop::escalate_attention`]）。
    async fn attention_with_unfinished_business(
        &self,
        event: &WorldEvent,
        attention: AttentionResult,
        affect: crate::AffectState,
    ) -> AttentionResult {
        if attention.should_invoke_planner() {
            return attention;
        }
        let Some(services) = self.services.as_ref() else {
            return attention;
        };
        // 没有正文的事件（心跳、工具结果）没有"相关"可言：拿什么跟未结之事比？
        let Some(text) = event
            .kind()
            .message_text()
            .filter(|text| !text.trim().is_empty())
        else {
            return attention;
        };
        let owner = open_loop_owner_for_event(event);
        let Ok(loops) = services.open_loops.list(&owner, 32).await else {
            // 读失败就当没有未结之事：它是加分项，不该让这一轮出岔子。
            return attention;
        };
        let now = Utc::now();
        // **只让"现在就在跑"的那些参与**：等待中的时点还没到（它不该在这一轮
        // 抬任何东西），终态的更不该。这一句就是"什么算还没做完"的唯一判据——
        // 抬知觉这边不另写一套 `status` 判断。
        let unfinished = loops
            .iter()
            .filter(|open_loop| open_loop.lifecycle_at(now).is_unfinished())
            .cloned()
            .collect::<Vec<_>>();
        let activations = crate::activate_open_loops(
            &unfinished,
            text,
            now,
            self.expression.parameters().open_loop,
        );
        let lifted = crate::motivation::open_loop::escalate_attention(attention, &activations);
        // **念头也抬一档。** 这里只算得起"便宜的那部分"状态（被激活的未结之事 +
        // 还没消化的预测误差 + 她此刻的情绪）：记忆与目标要读库，那是装上下文时的
        // 事。够用——把一条本来会被丢掉的旁听消息抬起来的，正是这两样东西。
        //
        // 上限与未结之事那条完全一致：最多 `Attend`，**永远不产出 `MustHandle`**。
        let errors = self.predictions.salient_for(
            &crate::executive::ExecutiveScope::for_event(event),
            now,
            MAX_PREDICTION_ERRORS_IN_CONTEXT,
        );
        let thoughts = crate::think(
            &crate::ThinkInput {
                memories: &[],
                open_loops: &activations,
                prediction_errors: &errors,
                goals: &[],
                affect,
                now,
            },
            self.thought_tuning,
        );
        crate::escalate_attention_from_thoughts(lifted, &thoughts, now, self.thought_tuning)
    }

    /// 表达提案的约束级别：这一轮能不能进入一次模型复核。
    ///
    /// 三层，顺序就是优先级（见 [`crate::ExpressionAuthority`]）：
    ///
    /// 1. `Prohibited`——政策或结构禁止（停止请求、无投递目标、冷却、配额、
    ///    系统负载）。不进入模型，也不允许反馈绕过。
    /// 2. `Protected`——知觉已经判过"这条必须处理"；即使候选是沉默/等待，也
    ///    必须进入模型复核并留下审计记录，不能被局部判定直接吞掉。
    /// 3. `Ordinary`——说、等、沉默都会作为候选进入一次模型复核。
    ///
    /// `None` 表示硬拒绝；其余值会随 [`crate::ExpressionProposal`] 交给模型。
    fn expression_review_authority(
        &self,
        event: &WorldEvent,
        attention: AttentionResult,
        pass: &ExpressionPass,
    ) -> Option<crate::ExpressionAuthority> {
        use crate::ExpressionAuthority::{Ordinary, Prohibited, Protected};
        // 自主 tick 的 minimum_salience 是宿主决定"值不值得启动这一轮"的硬门，
        // 不是模型可以反向改判的表达偏好。入站消息的普通 NoImpulse 不走这里：
        // 它仍会形成提案，让完整上下文获得一次复核机会。
        if matches!(event.kind(), WorldEventKind::AutonomousConversationTick(_))
            && matches!(
                pass.assessment.decision(),
                ExpressionDecision::Silence(silence)
                    if silence.reason() == ExpressionSilenceReason::NoImpulse
            )
        {
            self.record_expression_decision(event, pass);
            return None;
        }
        let authority = crate::expression_authority(
            attention,
            pass.assessment
                .decision()
                .silence()
                .map(crate::ExpressionSilence::reason),
        );
        match authority {
            Prohibited => {
                self.record_expression_decision(event, pass);
                None
            }
            Protected => Some(Protected),
            Ordinary => Some(Ordinary),
        }
    }

    /// 接受模型对表达提案的一次反馈。
    async fn settle_expression_proposal(
        &mut self,
        event: &WorldEvent,
        input: &PlannerInput,
        plan: &DecisionPlan,
    ) {
        let Some(proposal) = input.expression_proposal.as_ref() else {
            return;
        };
        if plan.requests_expression_reconsideration() {
            return;
        }
        if let ExpressionDecision::Wait(wait) = proposal.decision() {
            self.note_expression_wait(event, wait).await;
        }
    }

    /// 把**判定之前**的拦下记进决策账本。
    ///
    /// 与 [`Self::record_expression_decision`] 同一本账、同一套理由词，差的是没有
    /// 冲动读数可记（这一轮根本没跑到那一步），所以置信度留 0——"没有依据"比编一个
    /// 数字诚实。
    fn record_prejudged_silence(
        &self,
        event: &WorldEvent,
        reason: ExpressionSilenceReason,
        judged_at: DateTime<Utc>,
    ) {
        let mut record =
            crate::DecisionRecord::new(event.id(), crate::DecisionDisposition::Silent, judged_at);
        record.reason_tags = vec![reason_tag_of(reason)];
        let _ = self
            .executive
            .record_decision_for_scope(crate::executive::ExecutiveScope::for_event(event), record);
    }

    /// 把"她决定不开口 / 再等等"记进决策账本。
    ///
    /// 决策记录此前只覆盖"模型想了什么"：硬拒绝在模型前结束时什么都没留下，
    /// 于是"她为什么没说话"在运维侧不可见。这条通道补上它，也让测试能直接
    /// 断言"哪条不可绕过的约束终止了这一轮"。
    fn record_expression_decision(&self, event: &WorldEvent, pass: &ExpressionPass) {
        let mut record =
            crate::DecisionRecord::new(event.id(), crate::DecisionDisposition::Silent, Utc::now());
        record.reason_tags = expression_reason_tags(pass.assessment.decision());
        record.confidence = pass.assessment.impulse().strength();
        let _ = self
            .executive
            .record_decision_for_scope(crate::executive::ExecutiveScope::for_event(event), record);
    }

    /// Files one conversation-owned outcome, bounded per scope and in scopes.
    fn push_expectation_note(
        &mut self,
        scope: crate::executive::ExecutiveScope,
        observation: crate::WorkingObservation,
    ) {
        let notes = self.expectation_notes.entry(scope.clone()).or_default();
        if notes.len() >= MAX_EXPECTATION_NOTES_PER_SCOPE {
            notes.pop_front();
        }
        notes.push_back(observation);
        if self
            .expectation_note_order
            .iter()
            .any(|known| known == &scope)
        {
            return;
        }
        self.expectation_note_order.push_back(scope);
        while self.expectation_note_order.len() > MAX_EXPECTATION_NOTE_SCOPES {
            let Some(expired) = self.expectation_note_order.pop_front() else {
                break;
            };
            self.expectation_notes.remove(&expired);
        }
    }

    /// The conversation-owned outcomes waiting for this event's subject.
    fn expectation_notes_for(&self, event: &WorldEvent) -> Vec<crate::WorkingObservation> {
        let scope = crate::executive::ExecutiveScope::for_event(event);
        self.expectation_notes
            .get(&scope)
            .map(|notes| notes.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Registers what the current turn expects to happen next.
    ///
    /// The expectation is bound to the event's trace root, so when it resolves
    /// the result reaches the task that formed it.
    ///
    /// A trace that already ended is refused: nothing will ever be observed
    /// against an expectation registered after its task is over, so accepting
    /// it would only hold quota until an unrelated event happened to notice the
    /// deadline. An equivalent expectation that is already pending is refused
    /// too, so a repeated turn cannot spend the bounded quota twice on one
    /// answer.
    pub fn register_expectation(
        &mut self,
        event: &WorldEvent,
        expectation: crate::Expectation,
    ) -> Result<bool, &'static str> {
        let root = event.trace().root_event_id();
        if self.lifecycle.has_ended(root) {
            return Ok(false);
        }
        if self
            .executive
            .has_pending_expectation(expectation.source_action_id, &expectation.expected_event)
        {
            return Ok(false);
        }
        let id = expectation.id;
        let registered = self
            .executive
            .register_expectation(expectation.for_trace(root))?;
        if registered {
            // 记下"这条预期是关于谁的"：它落空时才知道该把那一记落在谁头上。
            self.remember_expectation_subject(id, event);
        }
        Ok(registered)
    }

    /// Registers what a turn expects to happen *after it is over*.
    ///
    /// Owned by the conversation rather than by the task: the task ends when the
    /// turn does, but the thing being waited for — a reply, a reaction — has not
    /// happened yet. Binding it to the task would expire it the moment the task
    /// finished, which is precisely when it starts to matter.
    ///
    /// An equivalent pending expectation is not registered twice, so a
    /// conversation that keeps restating one wish cannot spend the tracker's
    /// bounded quota on it.
    pub fn register_conversation_expectation(
        &mut self,
        event: &WorldEvent,
        expectation: crate::Expectation,
    ) -> Result<bool, &'static str> {
        if self
            .executive
            .has_pending_expectation(expectation.source_action_id, &expectation.expected_event)
        {
            return Ok(false);
        }
        let scope = crate::executive::ExecutiveScope::for_event(event);
        let id = expectation.id;
        let registered = self
            .executive
            .register_expectation_for_scope(scope, expectation)?;
        if registered {
            self.remember_expectation_subject(id, event);
        }
        Ok(registered)
    }

    /// Records what this finished task says about her ability to finish tasks.
    ///
    /// Only outcomes attributable to *her* count. A tool that reported an error
    /// is usually the network or the host failing, and blaming herself for it
    /// would poison the self model with other people's faults. What is hers is:
    /// she ran out of steps without getting the thing done, or she kept trying
    /// the same failing approach.
    fn note_task_self_efficacy(&mut self, root: EventId) {
        let rounds_used = self.rounds_by_trace.get(&root).copied().unwrap_or(0);
        let stuck = self
            .cognitive
            .task(root)
            .is_some_and(|memory| memory.stuck_on().is_some());
        let unfinished =
            rounds_used >= self.task_budget.max_rounds && !self.delivered_anything(root);
        if unfinished {
            self.self_efficacy.unfinished_tasks =
                self.self_efficacy.unfinished_tasks.saturating_add(1);
        }
        if stuck {
            self.self_efficacy.stuck_tasks = self.self_efficacy.stuck_tasks.saturating_add(1);
        }
    }

    /// Whether this task put any visible message in front of anyone.
    ///
    /// Recorded directly from the `MessageSent` event the runtime itself
    /// derives for a delivered message. A task that used its whole budget but
    /// did say something still finished its job.
    fn delivered_anything(&self, root: EventId) -> bool {
        self.delivered_roots.contains(&root)
    }

    /// What her finished tasks say about how well she finishes them.
    #[must_use]
    pub const fn self_efficacy_evidence(&self) -> SelfEfficacyEvidence {
        self.self_efficacy
    }

    /// Notes whether an observed event puts untrusted text into its task.
    ///
    /// Only a tool result can: a message from a person is her actual subject
    /// matter, while a tool's output is material the task went and fetched, and
    /// anything in it may have been written by someone who is not in this
    /// conversation at all.
    fn note_result_provenance(&mut self, event: &WorldEvent, arbiter: &ActionArbiter) {
        let operation = match event.kind() {
            WorldEventKind::ToolCompleted(tool) => &tool.operation,
            WorldEventKind::ToolFailed(tool) => &tool.operation,
            _ => return,
        };
        // `None` means the host never declared this operation, which is already
        // refused at dispatch; treat it as untrusted rather than assuming it is
        // harmless.
        let carries_foreign_text = arbiter
            .config()
            .capabilities
            .may_carry_foreign_text(operation)
            .unwrap_or(true);
        if carries_foreign_text {
            self.foreign_text_roots
                .insert(event.trace().root_event_id());
        }
    }

    /// The effect ceiling a task has earned.
    ///
    /// A task that has read material from outside this conversation may still
    /// read more and may still change its own person's state, but it must not
    /// speak in her name or change shared state on the strength of that
    /// material. Every other task is unrestricted.
    fn effect_ceiling_for(&self, root: EventId) -> crate::EffectScope {
        // Reading somebody else's words is the strongest reason to be careful:
        // from then on this task may still read and may still change its own
        // person's state, but it must not act outward on the strength of text
        // it did not write.
        if self.foreign_text_roots.contains(&root) {
            return crate::EffectScope::own_state();
        }
        // A step that just failed is a weaker but real reason: one failure is
        // not a pattern, but the next step should not be an outward one. A
        // duplicate of an already-succeeded call is not a failure, and the
        // working memory records outcomes, not attempts.
        if self
            .cognitive
            .task(root)
            .is_some_and(|memory| memory.latest_attempt_failed())
        {
            return crate::EffectScope::own_state();
        }
        crate::EffectScope::outward()
    }

    /// Registers what a plan says should happen after this turn.
    ///
    /// Two kinds are registered, and the difference matters:
    ///
    /// - **Derived tool outcomes.** A plan that calls a tool has, by its own
    ///   structure, predicted that the tool runs. Core does not need anyone to
    ///   declare that, and the result is what a follow-up round reads when the
    ///   call does not go as the turn assumed.
    /// - **Declared expectations.** What should follow *after* the turn, which
    ///   no intent implies: a reply to the message just sent, a reminder being
    ///   honoured. Only the plan can know these, and nothing else in Core could
    ///   report them, because an event that never happens produces nothing to
    ///   observe.
    ///
    /// 返回登记成功的每一条预期 id——一轮被顶掉时要靠它们把这一轮许下的愿收回
    /// （见 [`Self::withdraw_plan_expectations`]）。
    fn register_plan_expectations(
        &mut self,
        event: &WorldEvent,
        plan: &DecisionPlan,
    ) -> Vec<crate::ExpectationId> {
        let root = event.trace().root_event_id();
        let mut registered = Vec::new();
        for intent in &plan.intents {
            let crate::CognitiveIntent::Act { tool_name, .. } = intent else {
                continue;
            };
            let pattern = crate::executive::ExpectedEventPattern::ToolCompleted {
                operation: tool_name.clone(),
            };
            // **每个意图一个自己的 `source_action_id`，不能整份计划共用一个。**
            //
            // 控制器的契约是"一个动作最多预测一件事"：`register_expectation_for_scope`
            // 按 `(source_action_id, scope)` 去重，同源的第二条直接返回 `Ok(false)`。
            // 共用 id 时，一个计划里**只有第一条工具调用会被预测**——后面几条调用
            // 既不产生预期，失败得再离谱也没有预测误差、不进校准、不进情绪。
            // 多动作计划里最该被盯住的恰恰是后面那几条。
            //
            // 工具调用本来就是各自独立的动作（每条有各自的 action id、各自的结果
            // 事件），所以"一意图一 id"也是语义上对的那个。
            let source_action_id = crate::ActionId::new();
            // **预期带多少把握，来自校准账本。** 这一条把
            // `Calibration → FuturePrediction` 真正闭上：她在某个工具上的实测
            // 可靠性，就是"我叫了它、它应该会回话"这件事的置信度。
            //
            // 在此之前这里写死 1.0，于是"误差大小要考虑把握"那一条从来没起过
            // 作用——不管她多不信这个工具，落空都按满格算。没用过的工具取账本
            // 的中性起点（0.5），而不是"一定成"。
            let confidence = self
                .calibration
                .confidence(&crate::CalibrationScope::tool(tool_name), Utc::now())
                .unwrap_or_else(|| self.calibration.tuning().initial_confidence);
            let expectation = crate::Expectation::new(
                source_action_id,
                pattern,
                confidence,
                Some(Utc::now() + TOOL_OUTCOME_EXPECTATION_WINDOW),
            )
            .for_trace(root);
            let id = expectation.id;
            let registered_ok = self
                .executive
                .register_expectation(expectation)
                .unwrap_or(false);
            if registered_ok {
                self.remember_expectation_subject(id, event);
                registered.push(id);
            }
        }
        if let Some(goal) = plan.goal.as_ref() {
            // The task's purpose is set once, by the round that formed it: a
            // task whose purpose can be silently replaced cannot be measured
            // against anything.
            let changes = self.cognitive.update_task(
                root,
                crate::TaskUpdate::Goal(goal.summary()),
                Utc::now(),
            );
            self.note_state_transition(&changes);
        }
        for declared in &plan.expectations {
            // Declared expectations are what should happen *after this turn* —
            // a reply, a reaction — so they are owned by the conversation and
            // outlive the task. Binding them to the task would expire them the
            // moment it finished, which is exactly when they start to matter.
            //
            // 声明式的那几条同样**各给自己一个 id**：它们背后没有某一次具体动作，
            // 但"一个动作最多预测一件事"这条去重判据认的是 id，共用一个 id 会让
            // 计划里第二条声明被静默拒收（见上面工具预期那一段）。
            let window = chrono::Duration::seconds(i64::from(declared.window_secs()));
            // **这一条带多少把握，同样来自校准账本**（与工具预期同一条口径）：
            // 她在这一类事情上实测的兑现率，就是"我觉得这会发生"的置信度。
            //
            // 写死 `1.0` 会让"误差大小要考虑把握"对声明式预期整个失效——不管她
            // 多没把握，落空都按满格算，等于把这一类误差永远记成最重的那一档。
            // 没用过的一档取账本的中性起点，而不是"一定成"。
            let pattern = declared.pattern();
            let domain = crate::PredictionDomain::from(&pattern.subject());
            let confidence = self
                .calibration
                .confidence(
                    &crate::CalibrationScope::domain(domain.as_str()),
                    Utc::now(),
                )
                .unwrap_or_else(|| self.calibration.tuning().initial_confidence);
            let expectation = crate::Expectation::new(
                crate::ActionId::new(),
                pattern,
                confidence,
                Some(Utc::now() + window),
            );
            let id = expectation.id;
            if self
                .register_conversation_expectation(event, expectation)
                .unwrap_or(false)
            {
                registered.push(id);
            }
        }
        registered
    }

    /// 撤回被顶掉的那一轮许下的全部预期。
    ///
    /// **这一轮整体作废，所以是"全撤"而不是"按已派发的前缀切"。** 被顶掉时
    /// `tool_follow_up_events` 是一个还没处理的局部量，随早退一起丢掉——已派发
    /// 那几步的结果同样永远不会到达。留一半在账上只会得到一堆谁也满足不了的
    /// 悬空预期。
    ///
    /// 为什么值得显式撤回，而不是交给回合结束时那次结算：那一次（
    /// [`Self::release_tool_budget_root_if_terminal`] → `settle_trace_expectations`）
    /// 把剩下的判成 `Violated` 之后**刻意把结果丢掉**——因为"任务已经结束，
    /// 没有下一轮能读到它"。但**取消的那一刻这一轮还没结束**：工作记忆还在，
    /// 这一轮还有话要说。此刻结清才是准确的说法，顺带把
    /// `expectation_subjects` 里那一格真正清掉（那张表只在
    /// `record_expectation_results` 里删条目，靠回合末那次静默结算清不掉，
    /// 只能等它被容量淘汰）。
    ///
    /// `Withdrawn` 不产生任何校准读数（见 [`crate::CalibrationOutcome::from_status`]）：
    /// 没被尝试过的东西，既不算准也不算不准。
    fn withdraw_plan_expectations(&mut self, registered: &[crate::ExpectationId]) {
        let withdrawn = self.executive.withdraw_expectations(registered);
        // 撤回没有见证者：她（或这一轮被顶掉这件事）自己撤的，不是现实给的。
        self.record_expectation_results(withdrawn, None);
    }

    /// Whether any task still holds working memory.
    ///
    /// Exposed for tests and diagnostics: a terminal task must release it, and
    /// that is only observable from outside the runtime.
    #[must_use]
    pub fn has_working_memory(&self) -> bool {
        self.cognitive.task_count() > 0
    }

    #[cfg(test)]
    fn tool_actions_used(&self, event: &WorldEvent) -> usize {
        self.effective_tool_actions_used(event)
    }

    /// Most tool actions one task may dispatch, as configured.
    const fn tool_action_budget(&self) -> usize {
        self.task_budget.max_tool_actions
    }

    /// Claims one planning round for the task this event belongs to.
    ///
    /// Returns `false` when the task has already used its rounds, in which case
    /// the caller must let it settle instead of planning again. Rounds are
    /// counted here, not inferred from event depth: depth counts derived events,
    /// which is an implementation detail of how results are fed back, while a
    /// round is a step the task actually took.
    fn claim_task_round(&mut self, event: &WorldEvent) -> bool {
        let root = event.trace().root_event_id();
        let rounds = self.rounds_by_trace.entry(root).or_insert(0);
        if *rounds >= self.task_budget.max_rounds {
            return false;
        }
        *rounds = rounds.saturating_add(1);
        true
    }

    fn effective_tool_actions_used(&self, event: &WorldEvent) -> usize {
        let root = event.trace().root_event_id();
        if let Some(used) = self.tool_action_budget_by_trace.get(&root).copied() {
            return used;
        }
        if self.closed_tool_budget_roots.contains(&root) {
            return self.tool_action_budget();
        }
        // A derived event with no ledger entry may be a delayed child of a
        // completed trace. Treating it as a fresh budget would reset the
        // cumulative limit, so unknown descendants fail closed.
        if event.trace().depth() > 0
            || self.tool_action_budget_by_trace.len() >= MAX_TOOL_TRACE_BUDGET_ENTRIES
        {
            self.tool_action_budget()
        } else {
            0
        }
    }

    fn tool_actions_remaining(&self, event: &WorldEvent) -> usize {
        self.tool_action_budget()
            .saturating_sub(self.effective_tool_actions_used(event))
    }

    fn root_has_pending_tool_follow_up(&self, root: EventId) -> bool {
        self.pending_tool_follow_ups
            .iter()
            .any(|event| event.trace().root_event_id() == root)
    }

    fn enqueue_tool_follow_up(
        &mut self,
        event: WorldEvent,
        feedback: &mut Vec<RuntimeObservation>,
    ) {
        if self.pending_tool_follow_ups.len() < MAX_PENDING_TOOL_FOLLOW_UPS {
            self.pending_tool_follow_ups.push_back(event);
        } else {
            // Bounded backpressure: the pending queue is full. Previously this
            // silently observed the newest tool result without ever running its
            // planner turn, so a user-requested reply was lost. Drop the oldest
            // (longest-stale) pending follow-up — observing it so its context is
            // still fed to working state — and keep the newest so its required
            // model turn still runs.
            if let Some(stale) = self.pending_tool_follow_ups.pop_front() {
                let stale_root = stale.trace().root_event_id();
                if let ProcessingOutcome::Observed(observation) = self.process_event(stale) {
                    feedback.push(observation.with_stage(RuntimeStage::Feedback));
                }
                // 被挤掉的这一条同样是这个根的最后一次出场机会。别的消费路径都会
                // 归还工具预算（`release_tool_budget_root_if_terminal` 是唯一会
                // `remove` 的地方），只有这条溢出分支漏了：孤儿项只增不减，攒满
                // 上限之后 `effective_tool_actions_used` 对每个新根都返回上限，
                // 工具能力被永久关掉，直到重启（2026-09-15 评审）。
                self.release_tool_budget_root_if_terminal(stale_root);
            }
            self.pending_tool_follow_ups.push_back(event);
        }
    }

    /// Releases a completed root after its final action turn. Pending
    /// follow-ups pin the entry so a delayed child can never observe a reset
    /// budget. The ledger remains bounded while allowing sequential roots to
    /// reuse capacity.
    fn release_tool_budget_root_if_terminal(&mut self, root: EventId) {
        if self.root_has_pending_tool_follow_up(root) {
            return;
        }
        self.lifecycle.record_ended(root);
        self.note_task_self_efficacy(root);
        // A task that has stopped producing events can no longer satisfy what
        // it expected, so release them instead of letting them hold quota until
        // an unrelated event happens to notice their deadline. This is the only
        // place a deadline is checked with no event to trigger it: a task that
        // goes quiet emits nothing to hang the check on.
        //
        // **结算结果必须走同一套链条。** 此前这里写着"结果反正没人读"就丢掉了，
        // 代价是 `Violated`（`Contradicted`：她原本确信的事被现实否掉）那一整支
        // 在生产里成了死代码——没有预测误差、没有校准读数、没有工作记忆观察，
        // 而那些预期挂着的 subject 也再没人清。任务结束不代表这件事没发生过。
        let resolved = self.executive.settle_trace_expectations(root);
        self.record_expectation_results(resolved, None);
        // A terminal task can no longer produce a round that would read this.
        let changes = self.cognitive.end_task(root, Utc::now());
        self.note_state_transition(&changes);
        self.foreign_text_roots.remove(&root);
        self.rounds_by_trace.remove(&root);
        self.delivered_roots.remove(&root);
        if self.tool_action_budget_by_trace.remove(&root).is_some() {
            self.tool_action_budget_order
                .retain(|candidate| *candidate != root);
            self.closed_tool_budget_roots.insert(root);
            self.closed_tool_budget_order
                .retain(|candidate| *candidate != root);
            self.closed_tool_budget_order.push_back(root);
            while self.closed_tool_budget_order.len() > MAX_CLOSED_TOOL_TRACE_TOMBSTONES {
                let Some(expired) = self.closed_tool_budget_order.pop_front() else {
                    break;
                };
                self.closed_tool_budget_roots.remove(&expired);
            }
        }
    }

    fn touch_tool_budget_root(&mut self, root: EventId) -> bool {
        if self.closed_tool_budget_roots.contains(&root) {
            return false;
        }
        if self.tool_action_budget_by_trace.contains_key(&root) {
            if let Some(position) = self
                .tool_action_budget_order
                .iter()
                .position(|existing| *existing == root)
            {
                self.tool_action_budget_order.remove(position);
            }
        } else {
            if self.tool_action_budget_by_trace.len() >= MAX_TOOL_TRACE_BUDGET_ENTRIES {
                // Existing roots are never evicted: doing so could reset the
                // cumulative budget of a delayed child trace. A new root is
                // rejected once the bounded ledger is full.
                return false;
            }
            self.tool_action_budget_by_trace.insert(root, 0);
        }
        self.tool_action_budget_order.push_back(root);
        true
    }

    fn validate_tool_action_budget(
        &self,
        event: &WorldEvent,
        plan: &DecisionPlan,
    ) -> Result<(), PlannerError> {
        let requested = tool_intent_count(plan);
        let used = self.effective_tool_actions_used(event);
        if requested > self.tool_action_budget().saturating_sub(used) {
            return Err(PlannerError::InvalidOutput(
                PlannerOutputValidationError::ToolActionBudgetExceeded {
                    used,
                    requested,
                    maximum: self.tool_action_budget(),
                },
            ));
        }
        Ok(())
    }

    /// Reserves one or more tool-action budget units immediately before
    /// dispatch. The caller must run the whole-plan preflight first so a
    /// malformed or over-budget plan cannot partially execute.
    fn reserve_tool_actions(
        &mut self,
        event: &WorldEvent,
        requested: usize,
    ) -> Result<(), PlannerError> {
        if requested == 0 {
            return Ok(());
        }
        let root = event.trace().root_event_id();
        let used = self.effective_tool_actions_used(event);
        if requested > MAX_TOOL_ACTIONS_PER_TRACE.saturating_sub(used) {
            return Err(PlannerError::InvalidOutput(
                PlannerOutputValidationError::ToolActionBudgetExceeded {
                    used,
                    requested,
                    maximum: MAX_TOOL_ACTIONS_PER_TRACE,
                },
            ));
        }
        if !self.touch_tool_budget_root(root) {
            return Err(PlannerError::InvalidOutput(
                PlannerOutputValidationError::ToolActionBudgetExceeded {
                    used: MAX_TOOL_ACTIONS_PER_TRACE,
                    requested,
                    maximum: MAX_TOOL_ACTIONS_PER_TRACE,
                },
            ));
        }
        let entry = self
            .tool_action_budget_by_trace
            .get_mut(&root)
            .expect("touched tool budget root must exist");
        *entry += requested;
        Ok(())
    }

    pub async fn process_next(&mut self) -> Option<ProcessingOutcome> {
        let event = self.next_event().await?;
        // 宿主送来的节拍事件只是"叫她去维护自己"：跑哪几拍由 [`Self::run_due_ticks`]
        // 按各自的时间尺度决定，宿主不需要知道她有几档节奏。
        if matches!(
            event.kind(),
            crate::WorldEventKind::IdleTick | crate::WorldEventKind::MaintenanceTick
        ) {
            let _ = self.run_due_ticks(Utc::now()).await;
        }
        let root = event.trace().root_event_id();
        let outcome = self.process_event(event);
        // This observe-only queue API consumes the event without handing it to
        // a planner, so an otherwise terminal tool root can be released here.
        self.release_tool_budget_root_if_terminal(root);
        Some(outcome)
    }

    /// Observe-only queue variant that also returns the consumed event. This
    /// lets a host release an external lease for compatibility runtimes that
    /// do not install a planner/action adapter.
    pub async fn process_next_with_event(&mut self) -> Option<(WorldEvent, ProcessingOutcome)> {
        let event = self.next_event().await?;
        let root = event.trace().root_event_id();
        let outcome = self.process_event(event.clone());
        self.release_tool_budget_root_if_terminal(root);
        Some((event, outcome))
    }

    /// Returns whether an event is ready to process without consuming it.
    ///
    /// A long-lived driver blocks on [`Self::process_next_with_event`] so it can
    /// stay resident while the queue is idle. Tests and bounded scaffolding
    /// that must return once the runtime is quiescent need the opposite
    /// question answered, which is what this method is for: it answers "is
    /// there work right now" and never waits.
    pub fn has_pending_event(&mut self) -> bool {
        if self
            .pending_tool_follow_ups
            .iter()
            .any(|event| !self.data_erasure.blocks(event))
        {
            return true;
        }
        if self.has_pending_command_event() {
            return true;
        }
        // Keep probing past control commands. They are not work, so reporting
        // "there is work" for one would send a bounded driver into a turn that
        // then waits on the channel — and an event queued behind a control
        // command would be missed entirely.
        loop {
            match self.receiver.try_recv() {
                Ok(command) => {
                    self.probed_commands.push_back(command);
                    if self.has_pending_command_event() {
                        return true;
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => return false,
                Err(mpsc::error::TryRecvError::Disconnected) => return false,
            }
        }
    }

    /// Whether a queued command can produce a turn right now.
    ///
    /// Only an event can. An event stopped by an active data-erasure barrier is
    /// left in place and becomes ready on a later probe.
    fn has_pending_command_event(&self) -> bool {
        self.probed_commands.iter().any(|command| match command {
            RuntimeCommand::Event(event) => !self.data_erasure.blocks(event),
            // Control commands carry no cognition, so they are never work.
            RuntimeCommand::BeginDataErasure { .. }
            | RuntimeCommand::EndDataErasure { .. }
            | RuntimeCommand::BeginConversationDataErasure { .. }
            | RuntimeCommand::EndConversationDataErasure { .. } => false,
        })
    }

    async fn next_event(&mut self) -> Option<WorldEvent> {
        loop {
            match self.wait_for_event(None).await {
                EventWait::Event(event) => return Some(event),
                // 没有截止时刻就不可能到点，这里只是把类型收干净。
                EventWait::Deadline => continue,
                EventWait::Closed => return None,
            }
        }
    }

    /// **等到下一件要做的事**：一件事件、一拍到点的认知节拍、或者队列关闭。
    ///
    /// 这是常驻驱动的等待原语，也是"她没有收到任何消息时仍然在维护自己"的落点：
    /// Runtime 只管调度（到点了没有），跑什么由 [`Self::run_due_ticks`] 交给各领域。
    /// 宿主不需要自己起定时器——它只要跑驱动循环。
    pub async fn wait_for_work(&mut self) -> Waited {
        loop {
            let now = Utc::now();
            if let Some((_, due_at)) = self.next_tick_at(now)
                && due_at <= now
            {
                return Waited::Ticked(self.run_due_ticks(now).await);
            }
            let deadline = self.next_tick_at(now).map(|(_, due_at)| due_at);
            match self.wait_for_event(deadline).await {
                EventWait::Event(event) => return Waited::Event(event),
                // 到点了：下一圈会把它跑掉。
                EventWait::Deadline => continue,
                EventWait::Closed => return Waited::Closed,
            }
        }
    }

    /// **等到一件事件，或者等到 `deadline`。**
    ///
    /// 这是"她自己按节拍维护"能插进那条常驻循环的接缝：没有它，驱动只能永远
    /// 阻塞在 `recv()` 上，于是"没人跟她说话"就等于"她停止存在"。
    ///
    /// 取消是安全的：`recv()` 在超时被丢掉时不会吃掉消息（tokio mpsc 的契约），
    /// 而已经取出来的命令在 `probed_commands` 里，不会被这一次超时丢掉。
    async fn wait_for_event(&mut self, deadline: Option<DateTime<Utc>>) -> EventWait {
        loop {
            if let Some(event) = self.pending_tool_follow_ups.pop_front() {
                if !self.data_erasure.blocks(&event) {
                    return EventWait::Event(event);
                }
                self.release_tool_budget_root_if_terminal(event.trace().root_event_id());
                continue;
            }
            // Commands parked by a quiescence probe are drained before waiting
            // on the channel so a probe never reorders or loses work.
            let command = match self.probed_commands.pop_front() {
                Some(command) => command,
                None => match deadline {
                    Some(deadline) => {
                        let now = Utc::now();
                        if deadline <= now {
                            return EventWait::Deadline;
                        }
                        let wait = (deadline - now)
                            .to_std()
                            .unwrap_or(std::time::Duration::ZERO);
                        match timeout(wait, self.receiver.recv()).await {
                            Ok(Some(command)) => command,
                            Ok(None) => return EventWait::Closed,
                            Err(_) => return EventWait::Deadline,
                        }
                    }
                    None => match self.receiver.recv().await {
                        Some(command) => command,
                        None => return EventWait::Closed,
                    },
                },
            };
            match command {
                RuntimeCommand::Event(event) => {
                    if !self.data_erasure.blocks(&event) {
                        return EventWait::Event(event);
                    }
                    self.release_tool_budget_root_if_terminal(event.trace().root_event_id());
                }
                RuntimeCommand::BeginDataErasure {
                    person_id,
                    conversation_ids,
                    acknowledge,
                } => {
                    let owners = erasure_owners(Some(person_id), conversation_ids.iter().copied());
                    let result = self.data_erasure.begin(
                        &mut self.cognitive,
                        &mut self.predictions,
                        &mut self.offline_thoughts,
                        Utc::now(),
                        person_id,
                        conversation_ids,
                    );
                    if result.is_ok() {
                        self.forget_pending_predictions(Some(person_id), &erasure_scopes(&owners));
                        self.wake_requests.cancel_owners(&owners, Utc::now());
                    }
                    let _ = acknowledge.send(result);
                }
                RuntimeCommand::EndDataErasure {
                    person_id,
                    acknowledge,
                } => {
                    let _ = acknowledge.send(self.data_erasure.end(person_id));
                }
                RuntimeCommand::BeginConversationDataErasure {
                    conversation_ids,
                    acknowledge,
                } => {
                    let owners = erasure_owners(None, conversation_ids.iter().copied());
                    let result = self.data_erasure.begin_conversations(
                        &mut self.cognitive,
                        &mut self.predictions,
                        &mut self.offline_thoughts,
                        Utc::now(),
                        conversation_ids,
                    );
                    if result.is_ok() {
                        self.forget_pending_predictions(None, &erasure_scopes(&owners));
                        self.wake_requests.cancel_owners(&owners, Utc::now());
                    }
                    let _ = acknowledge.send(result);
                }
                RuntimeCommand::EndConversationDataErasure {
                    conversation_ids,
                    acknowledge,
                } => {
                    let _ = acknowledge.send(self.data_erasure.end_conversations(conversation_ids));
                }
            }
        }
    }

    fn forget_pending_predictions(
        &mut self,
        person_id: Option<PersonId>,
        scopes: &[crate::ExecutiveScope],
    ) {
        self.pending_prediction_affect.retain(|person, queued| {
            if Some(*person) == person_id {
                return false;
            }
            queued.retain(|pending| !scopes.contains(&pending.error.scope));
            !queued.is_empty()
        });
    }

    pub fn process_event(&mut self, event: WorldEvent) -> ProcessingOutcome {
        if let Err(error) = event.validate(self.max_trace_depth) {
            return ProcessingOutcome::RejectedEvent { event, error };
        }
        let trace = event.trace();
        let stages = RuntimeStageTrace::default()
            .with(RuntimeStage::Ingress)
            .with(RuntimeStage::Perception)
            .with(RuntimeStage::Attention)
            .with(RuntimeStage::StateTransition);
        if let WorldEventKind::MessageReceived(message) = event.kind() {
            let owners = [
                crate::Owner::Conversation(message.conversation_id),
                crate::Owner::Person(message.sender),
            ];
            self.wake_requests.cancel_owners(&owners, Utc::now());
        }
        // **只有外部动静算"她还在场"**：节拍事件是宿主叫她去维护自己的信号，
        // 把它也算成动静的话，她永远不会安静下来，Idle 那一档就永远进不去。
        if !matches!(
            event.kind(),
            crate::WorldEventKind::IdleTick
                | crate::WorldEventKind::MaintenanceTick
                | crate::WorldEventKind::AutonomousConversationTick(_)
        ) {
            self.ticks.record_activity(Utc::now());
        }
        self.remember_tick_owner(&event);

        let attention = self.attention.evaluate(&event);
        // **Event → Perception → StateTransition → CognitiveState**：这一条是主干，
        // 工作状态与注意力都只从这一次迁移里被改。
        let (state, changes) = match self.cognitive.observe_event(
            &event,
            attention,
            Utc::now(),
            crate::AffectTuning::default(),
        ) {
            Ok(observed) => observed,
            Err(error) => {
                return ProcessingOutcome::RejectedState { event, error };
            }
        };
        self.note_state_transition(&changes);
        if matches!(event.kind(), WorldEventKind::MessageSent(_)) {
            // The runtime derives this itself for a delivered message, so it is
            // the direct answer to "did this task say anything".
            self.delivered_roots.insert(event.trace().root_event_id());
        }
        // **真的开了口才记账，而且按"投递成真"记。**
        //
        // `ActionSucceeded` 只有一个生产者：`ExpressionOutcome::Delivered`——话确实
        // 跨过了投递边界。冷却与 24 小时配额从这一份标记里读，所以它必须记在这里，
        // 而不是"判定批准"或"计划里有一条 Speak"那一刻：被模型丢掉、被裁决拒绝、
        // 投递失败的开口都没有发生。
        //
        // 作用域取自动作（会话或某个人），因此**主动开口也进同一本账**——宿主经
        // `dispatch_action` 投出去的那条 `Speak` 同样会回灌成这个事件。
        if matches!(event.kind(), WorldEventKind::ActionSucceeded(_)) {
            self.executive.record_expression(
                &crate::executive::ExecutiveScope::for_event(&event),
                Utc::now(),
            );
        }
        // 只有这一条结算路径手里有**现实事件**：那条兑现了预期的东西就是它。
        self.record_expectation_results(
            self.executive.observe_expectations_resolved(&event),
            Some(&event),
        );
        ProcessingOutcome::Observed(RuntimeObservation {
            event_id: event.id(),
            trace_id: trace.trace_id(),
            root_event_id: trace.root_event_id(),
            event_type: event.kind().event_type(),
            scope: event.scope(),
            priority: event.priority(),
            attention,
            state,
            stages,
            // 表达闸门在**这一处之后**才跑（`process_event_with_planner*` 在拿到这份
            // 观察结果之后再判定），所以这里先记"还没有读数"。值由那两处拿到判定后
            // 就地填上（`ExpressionPass::disposition`）——放在这里算的话，判定还没发生。
            expression_disposition: None,
            neuro_decision: None,
        })
    }

    /// Processes one event and invokes the installed planner only when the
    /// attention result is `Attend` or `MustHandle`.
    pub async fn process_event_with_planner(
        &mut self,
        event: WorldEvent,
    ) -> Result<PlannedProcessingOutcome, PlannerError> {
        let root = event.trace().root_event_id();
        let result = self.process_event_with_planner_inner(event).await;
        // This API does not dispatch actions itself. A plan that still
        // contains tools remains live for its caller; every other outcome,
        // including planner errors, is terminal once no child is pending.
        let keeps_root_live = matches!(
            &result,
            Ok(PlannedProcessingOutcome::Planned { plan, .. })
                if tool_intent_count(plan) > 0
        );
        if !keeps_root_live {
            self.release_tool_budget_root_if_terminal(root);
        }
        result
    }

    async fn process_event_with_planner_inner(
        &mut self,
        event: WorldEvent,
    ) -> Result<PlannedProcessingOutcome, PlannerError> {
        let planner_event = event.clone();
        let observed = self.process_event(event);
        let ProcessingOutcome::Observed(mut observation) = observed else {
            return Ok(match observed {
                ProcessingOutcome::RejectedEvent { event, error } => {
                    PlannedProcessingOutcome::RejectedEvent { event, error }
                }
                ProcessingOutcome::RejectedState { event, error } => {
                    PlannedProcessingOutcome::RejectedState { event, error }
                }
                ProcessingOutcome::Observed(_) => unreachable!("observed outcome matched above"),
            });
        };
        let already_observed = planner_event.already_observed();
        let input = self
            .prepare_turn_input(planner_event.clone(), !already_observed)
            .await?;
        if matches!(
            planner_event.kind(),
            WorldEventKind::InteractionCuesObserved(_) | WorldEventKind::MessageInterpreted(_)
        ) {
            return Ok(observed_without_planning(observation));
        }
        // **未结之事抬知觉**：在闸门之前，让"跟她手上某件没做完的事有关"的消息
        // 有机会进来。抬起来的上限是 `Attend`，所以它不会变成"必须回复"。
        observation.attention = self
            .attention_with_unfinished_business(&planner_event, observation.attention, input.affect)
            .await;
        if !observation.attention.should_invoke_planner() {
            // **第一道门挡下了。** 这里只把事实交给规划器那一侧（有模型的后端会据此
            // 问一句"她本来会不会开口"并**只记录**，见 `ModelBackend::note_gate_blocked_turn`）；
            // Core 自己不调模型、不落库、不改判定。
            //
            // 放在这个位置而不是各条门限里：门有十几处，事实只该报一次。
            // 两条入口（只规划 / 规划并执行）是同一道门，两处都要报——宿主走的是
            // 后者，只补前者的话真机上一行读数都不会有。
            if let Some(planner) = self.planner.as_ref() {
                planner.note_gate_blocked_turn(&input);
            }
            return Ok(observed_without_planning(observation));
        }
        // **表达提案。** Core 先回答"她现在倾向于说、等还是沉默"，模型再基于
        // 同一份完整上下文接受候选或请求一次改判。
        //
        // 顺序是有意的：先把还没消化的预测误差落进情绪里，再读状态——否则她这一轮
        // 会带着上一次结算之前的情绪去面对同一个人。
        //
        // 判定读的是**已经装配好的输入**，而不是另起一条只读少数几项的快路。
        // 这样"判定看到的"与"模型看到的"始终是同一份状态，不会因为两条装配
        // 路径各自演化而分叉。政策与结构性禁令仍在模型之前直接终止；普通的
        // Silence / Wait 不再不可逆地吞掉完整上下文。
        let mut input = self.hydrate_planner_context(input).await;
        self.record_task_thoughts(planner_event.trace().root_event_id(), &input.thoughts);
        observation = observation.with_stage(RuntimeStage::ExpressionGate);
        let gate = self.appraise_expression(&planner_event, observation.attention, &input);
        if let Some(ExpressionGate::Prejudged { reason, judged_at }) = gate.as_ref() {
            self.record_prejudged_silence(&planner_event, *reason, *judged_at);
            return Ok(observed_without_planning(observation));
        }
        if let Some(ExpressionGate::Assessed(pass)) = gate.as_ref() {
            // **读数就在判定那一份里**，取出来挂到这一轮的观察结果上：它从这里
            // 一路走到回合报告与回放账本（`RuntimeObservation::expression_disposition`）。
            // 放在 `expression_review_authority` 之前——权威那一关挡下的是"这一轮
            // 要不要花模型"，不是"她本来想不想说"；后者已经判完了，照样是读数。
            observation.expression_disposition = Some(pass.disposition);
            let Some(authority) =
                self.expression_review_authority(&planner_event, observation.attention, pass)
            else {
                return Ok(observed_without_planning(observation));
            };
            input = input
                .with_encoding(pass.encoding)
                .with_expression_proposal(pass.assessment.proposal(authority));
            self.absorb_memory_trace(&planner_event, pass).await;
        }
        if !self.claim_task_round(&planner_event) {
            return Ok(observed_without_planning(observation));
        }
        let planner = self
            .planner
            .as_ref()
            .ok_or(PlannerError::Model(crate::ModelBackendError::Unavailable))?;
        let input = input.with_capabilities(Vec::new());
        validate_due_open_loop_context(&input)?;
        observation = observation.with_stage(RuntimeStage::Planning);
        let crate::ModelResponse { plan, execution } = planner.plan_attributed(&input).await?;
        self.validate_tool_action_budget(&planner_event, &plan)?;
        validate_intent_targets(&planner_event, &plan)?;
        let plan = self.apply_neuro_speak_gate(&mut observation, plan, &planner_event);
        let plan = self.apply_quiet_speak_gate(&mut observation, plan, &planner_event);
        self.settle_expression_proposal(&planner_event, &input, &plan)
            .await;
        let deferred_due_resolution = deferred_due_open_loop_resolution(&planner_event, &plan);
        self.apply_state_updates(&input, &plan, deferred_due_resolution)
            .await?;
        record_planner_decision(&self.executive, &input, &plan, None, &execution);
        Ok(PlannedProcessingOutcome::Planned {
            observation,
            plan,
            actions: Vec::new(),
            feedback: Vec::new(),
        })
    }

    /// Runs one complete Core decision turn. Every intent is converted to a
    /// proposed action, admitted by the arbiter, executed by the host port,
    /// and represented as a derived WorldEvent that is observed by this
    /// runtime. Tool results may enqueue bounded follow-up planner turns;
    /// queue and trace limits remain the loop-safety boundary.
    pub async fn process_event_with_planner_and_actions(
        &mut self,
        event: WorldEvent,
        arbiter: &ActionArbiter,
        port: &dyn ActionPort,
    ) -> Result<PlannedProcessingOutcome, PlannerError> {
        self.process_event_with_planner_and_actions_impl(event, arbiter, port, None)
            .await
    }

    /// Variant that lets a host cancel a turn while an external lease is
    /// still valid. The guard is checked after planning and immediately before
    /// each action crosses the arbiter/port boundary.
    pub async fn process_event_with_planner_and_actions_guarded(
        &mut self,
        event: WorldEvent,
        arbiter: &ActionArbiter,
        port: &dyn ActionPort,
        guard: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<PlannedProcessingOutcome, PlannerError> {
        self.process_event_with_planner_and_actions_impl(event, arbiter, port, Some(guard))
            .await
    }

    async fn process_event_with_planner_and_actions_impl(
        &mut self,
        event: WorldEvent,
        arbiter: &ActionArbiter,
        port: &dyn ActionPort,
        guard: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<PlannedProcessingOutcome, PlannerError> {
        let root = event.trace().root_event_id();
        // **回合入口先认一次钟。** 到期的预期在这里结算，而不是只靠"有事件路过时
        // 顺手看一眼"：事件被拒（`RejectedEvent`）或状态不接受（`RejectedState`）
        // 时，`process_event` 会在到达那处顺手检查**之前**就返回，于是一串被拒的
        // 事件可以让钟白走。
        //
        // 位置也讲究：它必须在 `process_event` **之前**，这样"这个回合之前就到期的"
        // 与"这个回合刚刚发生的"是两件事，迟到时长按前者的钟算，不会被这个回合
        // 的到达时间稀释。
        self.settle_due_expectations();
        let result = self
            .process_event_with_planner_and_actions_inner(event, arbiter, port, guard)
            .await;
        // Any completed or failed turn is terminal once no child is pending;
        // retaining errored roots indefinitely would let malformed/backend
        // failure traffic exhaust the bounded ledger and deny new requests.
        self.release_tool_budget_root_if_terminal(root);
        result
    }

    /// 把到期未兑现的预期结成预测误差。
    ///
    /// 这是 `Prediction → Outcome → Error → Expectation Update/Expiry` 里
    /// **到期**那一支的生产者：`Expired` 折成 `Overdue`，迟到越久误差越大。
    /// 只认钟、不需要事件，所以它补上的正是"她一直在等、而那件事始终没来"这种
    /// 什么都没发生的情况——没有事件可以观察，但钟走了。
    fn settle_due_expectations(&mut self) {
        let expired = self.executive.expire_expectations();
        // 按钟结算：到点了，没有事件可指。
        self.record_expectation_results(expired, None);
    }

    async fn process_event_with_planner_and_actions_inner(
        &mut self,
        event: WorldEvent,
        arbiter: &ActionArbiter,
        port: &dyn ActionPort,
        guard: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<PlannedProcessingOutcome, PlannerError> {
        let planner_event = event.clone();
        let observed = self.process_event(event);
        let mut observation = match observed {
            ProcessingOutcome::Observed(observation) => observation,
            ProcessingOutcome::RejectedEvent { event, error } => {
                return Ok(PlannedProcessingOutcome::RejectedEvent { event, error });
            }
            ProcessingOutcome::RejectedState { event, error } => {
                return Ok(PlannedProcessingOutcome::RejectedState { event, error });
            }
        };
        // Record trust before planning: this turn's own ceiling depends on what
        // the event just delivered, and a tool call in this turn must already
        // be subject to it.
        self.note_result_provenance(&planner_event, arbiter);
        if guard.is_some_and(|guard| !guard()) {
            return Ok(PlannedProcessingOutcome::Planned {
                observation,
                plan: DecisionPlan::silent(),
                actions: Vec::new(),
                feedback: Vec::new(),
            });
        }
        let already_observed = planner_event.already_observed();
        let input = self
            .prepare_turn_input(planner_event.clone(), !already_observed)
            .await?;
        if matches!(
            planner_event.kind(),
            WorldEventKind::InteractionCuesObserved(_) | WorldEventKind::MessageInterpreted(_)
        ) {
            return Ok(observed_without_planning(observation));
        }
        // **未结之事抬知觉**：在闸门之前，让"跟她手上某件没做完的事有关"的消息
        // 有机会进来。抬起来的上限是 `Attend`，所以它不会变成"必须回复"。
        observation.attention = self
            .attention_with_unfinished_business(&planner_event, observation.attention, input.affect)
            .await;
        if !observation.attention.should_invoke_planner() {
            // **第一道门挡下了。** 这里只把事实交给规划器那一侧（有模型的后端会据此
            // 问一句"她本来会不会开口"并**只记录**，见 `ModelBackend::note_gate_blocked_turn`）；
            // Core 自己不调模型、不落库、不改判定。
            //
            // 放在这个位置而不是各条门限里：门有十几处，事实只该报一次。
            // 两条入口（只规划 / 规划并执行）是同一道门，两处都要报——宿主走的是
            // 后者，只补前者的话真机上一行读数都不会有。
            if let Some(planner) = self.planner.as_ref() {
                planner.note_gate_blocked_turn(&input);
            }
            return Ok(observed_without_planning(observation));
        }
        // **表达提案。** 与 planning-only 那条路同一处判定、同一套有界反馈协议
        // （装配顺序的取舍见那一条的注释）。
        let mut input = self.hydrate_planner_context(input).await;
        self.record_task_thoughts(planner_event.trace().root_event_id(), &input.thoughts);
        observation = observation.with_stage(RuntimeStage::ExpressionGate);
        let gate = self.appraise_expression(&planner_event, observation.attention, &input);
        if let Some(ExpressionGate::Prejudged { reason, judged_at }) = gate.as_ref() {
            self.record_prejudged_silence(&planner_event, *reason, *judged_at);
            return Ok(observed_without_planning(observation));
        }
        if let Some(ExpressionGate::Assessed(pass)) = gate.as_ref() {
            // **读数就在判定那一份里**，取出来挂到这一轮的观察结果上：它从这里
            // 一路走到回合报告与回放账本（`RuntimeObservation::expression_disposition`）。
            // 放在 `expression_review_authority` 之前——权威那一关挡下的是"这一轮
            // 要不要花模型"，不是"她本来想不想说"；后者已经判完了，照样是读数。
            observation.expression_disposition = Some(pass.disposition);
            let Some(authority) =
                self.expression_review_authority(&planner_event, observation.attention, pass)
            else {
                return Ok(observed_without_planning(observation));
            };
            input = input
                .with_encoding(pass.encoding)
                .with_expression_proposal(pass.assessment.proposal(authority));
            self.absorb_memory_trace(&planner_event, pass).await;
        }
        if !self.claim_task_round(&planner_event) {
            // The task has taken all the steps it is allowed. Let it settle
            // rather than planning another one; budget is a safety valve, not
            // something the model is asked to work around.
            return Ok(observed_without_planning(observation));
        }
        let tool_actions_remaining = self.tool_actions_remaining(&planner_event);
        let declared = arbiter.config().capabilities.actions().to_vec();
        // 宿主声明的"哪些工具属于同一片"是能力表的属性，跟着它一起刷新。
        self.remember_tool_domains(&declared);
        let calibration_now = Utc::now();
        let capabilities = {
            declared
                .into_iter()
                .filter(|descriptor| {
                    descriptor.capability != crate::ActionCapability::Act
                        || tool_actions_remaining > 0
                })
                // **校准影响工具选择。** 反复不准的工具这一轮不再端到模型面前
                // ——"预测错了、然后照样再错一次"是最浪费的一条路，提前掐掉它
                // 比让模型再试一次便宜得多。置信度会随时间恢复，所以这不是
                // 永久除名。
                .filter(|descriptor| {
                    descriptor
                        .tool
                        .as_deref()
                        .is_none_or(|tool| !self.tool_is_unusable(tool, calibration_now))
                })
                .collect::<Vec<_>>()
        };
        let planner = self
            .planner
            .as_ref()
            .ok_or(PlannerError::Model(crate::ModelBackendError::Unavailable))?;
        let input = input.with_capabilities(capabilities);
        validate_due_open_loop_context(&input)?;
        observation = observation.with_stage(RuntimeStage::Planning);
        let crate::ModelResponse { plan, execution } = planner.plan_attributed(&input).await?;
        self.validate_tool_action_budget(&planner_event, &plan)?;
        validate_intent_targets(&planner_event, &plan)?;
        let plan = self.apply_neuro_speak_gate(&mut observation, plan, &planner_event);
        let plan = self.apply_quiet_speak_gate(&mut observation, plan, &planner_event);
        // Registered before anything dispatches: a result that arrives before
        // its expectation would be missed, and a prediction registered after
        // the fact predicts nothing.
        let plan_expectations = self.register_plan_expectations(&planner_event, &plan);
        if guard.is_some_and(|guard| !guard()) {
            // 这一轮一条动作都不会发出去：刚登记的预期当场收回，不留悬空预期。
            self.withdraw_plan_expectations(&plan_expectations);
            return Ok(PlannedProcessingOutcome::Planned {
                observation,
                plan: DecisionPlan::silent(),
                actions: Vec::new(),
                feedback: Vec::new(),
            });
        }
        self.settle_expression_proposal(&planner_event, &input, &plan)
            .await;
        let due_open_loop = due_open_loop_id(&planner_event);
        let deferred_due_resolution = deferred_due_open_loop_resolution(&planner_event, &plan);
        let applied_state_updates = match self
            .apply_state_updates(&input, &plan, deferred_due_resolution)
            .await
        {
            Ok(applied) => applied,
            Err(error) => {
                return Err(error);
            }
        };
        // "这条到期线索办完了吗"只看**真的送到人面前**的动作：工具成功不算送达，
        // 因此 `due_delivery_attempted` 为 false 时一律不结案。
        let mut all_due_deliveries_succeeded = true;
        let mut due_delivery_attempted = false;
        let mut due_terminal_non_success = false;
        let mut actions = Vec::with_capacity(plan.intents.len());
        let mut feedback = Vec::new();
        // Fixed for the whole round, and computed before any of this round's
        // intents run: a plan is one step, so it is judged as one step. Letting
        // a failure inside the round narrow the round would refuse the sibling
        // intents a plan deliberately batched together.
        let round_effect_ceiling = self.effect_ceiling_for(planner_event.trace().root_event_id());
        let mut tool_follow_up_events = Vec::new();
        let mut selected_action = None;
        let action_dispatch_started = std::time::Instant::now();
        // Freeze pre-decision deltas before any speak/act crosses the port.
        // Observe-only / silent paths never reach here; their running count
        // stays honest because nothing post-decision is recorded.
        self.freeze_pre_decision_deltas();
        if !plan.intents.is_empty() {
            observation = observation.with_stage(RuntimeStage::Arbitration);
        }
        for (intent_index, intent) in plan.intents.iter().enumerate() {
            if guard.is_some_and(|guard| !guard()) {
                // **已经执行过的那几条不能丢。** 回合中途被顶替（例如自主续聊的
                // 租约失效）时，前几条动作可能已经真的发出去了；此前这里返回一个
                // 全空的 plan + actions，宿主于是把一条已经在网上的消息记成"她没
                // 说话"（`record_silent_turn`），投递与撤回联动一起丢。
                //
                // 返回"已执行的前缀"，让宿主看得见真正发生过什么；未执行的部分
                // 连同状态更新一起丢掉——这一轮已经不属于她了。
                //
                // 预期整轮收回：这一轮作废，连已派发那几步的结果事件都还压在
                // `tool_follow_up_events` 里、随这次早退一起丢，留着谁也满足不了。
                self.withdraw_plan_expectations(&plan_expectations);
                return Ok(PlannedProcessingOutcome::Planned {
                    observation,
                    plan: DecisionPlan {
                        disposition: crate::DecisionDisposition::Silent,
                        intents: plan.intents[..intent_index].to_vec(),
                        state_updates: Vec::new(),
                        expectations: Vec::new(),
                        goal: None,
                    },
                    actions,
                    feedback,
                });
            }
            // `Noop` is the model accepting a no-action proposal. It has no
            // capability, port call, receipt, or feedback event, so it must not
            // cross the action boundary merely to manufacture `ActionResult::Noop`.
            if matches!(intent, crate::CognitiveIntent::Noop) {
                continue;
            }
            let tool_notification_policy = intent.tool_notification_policy().unwrap_or_default();
            let mut proposed = match intent.propose_action() {
                Ok(proposed) => proposed,
                Err(error) => {
                    return Err(PlannerError::InvalidOutput(
                        PlannerOutputValidationError::InvalidIntent(error),
                    ));
                }
            };
            if proposed.actor().is_none()
                && let Some(actor) = trusted_action_actor(&planner_event)
            {
                proposed = proposed.with_actor(actor);
            }
            if let Err(error) =
                apply_planned_action_idempotency(&mut proposed, &planner_event, intent_index)
            {
                return Err(PlannerError::InvalidOutput(
                    PlannerOutputValidationError::InvalidIntent(
                        crate::IntentValidationError::Action(error),
                    ),
                ));
            }
            if matches!(&proposed, crate::ProposedAction::Act(_))
                && let Err(error) = self.reserve_tool_actions(&planner_event, 1)
            {
                return Err(error);
            }
            // The ceiling is Core's own judgement and is per task, not per
            // host configuration: a task that has read material from outside
            // this conversation may still read and may still change its own
            // person's state, but must not speak in her name. The arbiter has
            // already refused anything the host never declared.
            //
            // It applies to **acts** only. Expression (and Core's own state)
            // is exempt by name — see `ActionClass` — so the reply that answers
            // the person talking to her is never the thing the ceiling kills.
            if let crate::action::types::ActionClass::Act { tool_name } = proposed.classify()
                && let Some(effect) = arbiter.config().capabilities.effect_of(tool_name)
                && !effect.within(round_effect_ceiling)
            {
                let result = ActionResult::Rejected(crate::ActionRejection::Unauthorized {
                    action_id: proposed.action_id(),
                    reason: format!(
                        "tool `{tool_name}` reaches {effect:?}, beyond this task's ceiling"
                    ),
                });
                if let Some(attempt) =
                    crate::state::working_memory::attempt_from_intent(intent, &result)
                {
                    let changes = self.cognitive.update_task(
                        planner_event.trace().root_event_id(),
                        crate::TaskUpdate::Attempts(std::slice::from_ref(&attempt)),
                        Utc::now(),
                    );
                    self.note_state_transition(&changes);
                }
                actions.push(result);
                continue;
            }
            if selected_action.is_none() && !matches!(&proposed, crate::ProposedAction::Noop) {
                selected_action = Some(proposed.clone());
            }
            let action_timeout =
                action_dispatch_timeout_for_elapsed(action_dispatch_started.elapsed());
            observation = observation.with_stage(RuntimeStage::ActionDispatch);
            let result = arbiter
                .dispatch_with_timeout(proposed.clone(), port, action_timeout)
                .await;
            if matches!(
                &result,
                ActionResult::Rejected(rejection)
                    if !matches!(rejection, crate::ActionRejection::Duplicate { .. })
            ) || matches!(&result, ActionResult::Failed { .. })
                || matches!(
                    &result,
                    ActionResult::Executed {
                        outcome: crate::ActionOutcome::Deferred { .. },
                        ..
                    }
                )
            {
                // Rejections, port failures, and deferred outcomes can all
                // leave a host-side capability live. Release is idempotent and
                // only disarms still-Prepared host state. A duplicate may
                // refer to another dispatch that already crossed this
                // boundary, so its capability must be left alone.
            }
            let replay_terminal = match &result {
                ActionResult::Rejected(crate::ActionRejection::Duplicate {
                    idempotency_key,
                    original_action_id,
                    ..
                }) => arbiter.terminal_outcome(idempotency_key, *original_action_id),
                _ => None,
            };
            let delivery_succeeded = matches!(
                &result,
                ActionResult::Executed {
                    outcome: crate::ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                    ..
                } | ActionResult::Executed {
                    outcome: crate::ActionOutcome::Act(ActOutcome::ToolCompleted { .. }),
                    ..
                }
            ) || replay_terminal
                == Some(crate::executive::arbiter::AdmittedTerminal::Succeeded);
            let delivery_indeterminate = matches!(
                &result,
                ActionResult::Executed {
                    outcome: crate::ActionOutcome::Expression(
                        ExpressionOutcome::DeliveryIndeterminate { .. }
                    ),
                    ..
                }
            ) || replay_terminal
                == Some(crate::executive::arbiter::AdmittedTerminal::Indeterminate);
            let terminal_non_success = delivery_indeterminate
                || matches!(
                    &result,
                    ActionResult::Executed {
                        outcome: crate::ActionOutcome::Act(
                            ActOutcome::ToolFailed { .. } | ActOutcome::Indeterminate { .. },
                        ),
                        ..
                    } | ActionResult::Rejected(
                        crate::ActionRejection::TargetUnavailable { .. }
                            | crate::ActionRejection::DeliveryResolutionFailed { .. },
                    ) | ActionResult::Failed {
                        error: crate::ActionPortError {
                            retryable: false,
                            ..
                        },
                        ..
                    }
                )
                || replay_terminal == Some(crate::executive::arbiter::AdmittedTerminal::Failed);
            // 只有"真的往人面前送"的那个动作才决定这条到期线索结不结。
            //
            // 两半都要按这条判据：工具成功不是投递成功（它之后还有一轮可见回复，
            // 线索要等那一轮），**工具失败也不是投递失败**——同批里一个失败的工具
            // 曾经会把一条已经送到人面前的提醒判成"这轮没办成"，于是刚发出去的
            // 提醒又被重排一遍。
            if due_open_loop.is_some() && action_delivers_to_target(&proposed) {
                // 真的有一个"送到人面前"的动作：它的结果决定这条线索结不结。
                due_delivery_attempted = true;
                if terminal_non_success || !delivery_succeeded {
                    all_due_deliveries_succeeded = false;
                }
                if terminal_non_success {
                    due_terminal_non_success = true;
                }
            }
            if matches!(&proposed, crate::ProposedAction::Act(_)) {
                // A successful duplicate already produced its result during
                // the original turn. Replaying it as a rejection would turn a
                // known success into a false ToolFailed follow-up.
                if !duplicate_action_already_succeeded(&result, replay_terminal)
                    && let Some(tool_event) = tool_follow_up_event(
                        &planner_event,
                        &proposed,
                        &result,
                        self.max_trace_depth,
                    )
                {
                    tool_follow_up_events
                        .push(tool_event.with_tool_notification_policy(tool_notification_policy));
                }
            } else if let Some(feedback_event) =
                action_result_event(&planner_event, &proposed, &result, self.max_trace_depth)
            {
                // Non-tool action feedback retains its historical behavior,
                // including the defensive case where a host returns a tool
                // outcome for a different proposed action.
                if tool_event_requires_follow_up(&feedback_event) {
                    self.enqueue_tool_follow_up(feedback_event, &mut feedback);
                } else if let ProcessingOutcome::Observed(feedback_observation) =
                    self.process_event(feedback_event)
                {
                    feedback.push(feedback_observation.with_stage(RuntimeStage::Feedback));
                    observation = observation.with_stage(RuntimeStage::Feedback);
                }
            }
            if let Some(sent_event) =
                message_sent_event(&planner_event, &proposed, &result, self.max_trace_depth)
                && let ProcessingOutcome::Observed(feedback_observation) =
                    self.process_event(sent_event)
            {
                feedback.push(feedback_observation.with_stage(RuntimeStage::Feedback));
                observation = observation.with_stage(RuntimeStage::Feedback);
            }
            // Record what this task just tried at the moment it resolves, not
            // once the round is over.
            //
            // Order matters: a non-tool intent in this same round has its
            // derived event observed inline, so batching every attempt to the
            // end of the round would file an expectation ahead of the call that
            // caused it.
            if let Some(attempt) =
                crate::state::working_memory::attempt_from_intent(intent, &result)
            {
                let changes = self.cognitive.update_task(
                    planner_event.trace().root_event_id(),
                    crate::TaskUpdate::Attempts(std::slice::from_ref(&attempt)),
                    Utc::now(),
                );
                self.note_state_transition(&changes);
            }
            actions.push(result);
        }
        // A task that keeps failing the same call is not making progress, and
        // the next round is the only party that can change approach. Say so,
        // rather than letting it have to notice the pattern in the log.
        if !tool_follow_up_events.is_empty()
            && let Some(memory) = self.cognitive.task(planner_event.trace().root_event_id())
            && let Some((tool, run)) = memory.stuck_on()
        {
            let note = crate::state::working_memory::WorkingObservation::new(
                format!("工具 `{tool}` 已经连续失败 {run} 次"),
                crate::state::working_memory::WorkingObservationOutcome::Violated,
            );
            let changes = self.cognitive.update_task(
                planner_event.trace().root_event_id(),
                crate::TaskUpdate::Observation(note),
                Utc::now(),
            );
            self.note_state_transition(&changes);
        }
        let mut final_tool_follow_ups = Vec::new();
        for tool_event in tool_follow_up_events {
            match tool_event.tool_notification_policy().unwrap_or_default() {
                crate::ToolNotificationPolicy::Final => final_tool_follow_ups.push(tool_event),
                crate::ToolNotificationPolicy::Each => {
                    if let Some(tool_follow_up) = bounded_single_tool_follow_up_event(
                        &planner_event,
                        tool_event,
                        self.max_trace_depth,
                    ) {
                        self.enqueue_tool_follow_up(tool_follow_up, &mut feedback);
                    }
                }
                crate::ToolNotificationPolicy::EachAndFinal => {
                    if let Some(tool_follow_up) = bounded_single_tool_follow_up_event(
                        &planner_event,
                        tool_event.clone(),
                        self.max_trace_depth,
                    ) {
                        self.enqueue_tool_follow_up(tool_follow_up, &mut feedback);
                    }
                    final_tool_follow_ups.push(tool_event);
                }
            }
        }
        if let Some(tool_follow_up) = aggregate_tool_follow_up_events(
            &planner_event,
            final_tool_follow_ups,
            self.max_trace_depth,
        ) {
            self.enqueue_tool_follow_up(tool_follow_up, &mut feedback);
        }
        if due_open_loop.is_some() && due_terminal_non_success {
            // 有一次**投递**终态失败（工具的成败不算）：这条线索这一轮没办成。
            // 按本模块既定政策，终态失败之后不再自动重排——关掉调度租约、
            // 线索保持打开，不反复打扰对方。
            self.defer_due_open_loop_without_schedule(&input, applied_state_updates)
                .await?;
        } else if deferred_due_resolution.is_some() {
            // 计划提出结案，但"结案"要有依据：这一轮真的把东西送到人面前了。
            // 纯工具轮次（以及任何没有投递动作的轮次）还没有对这个人说任何话，
            // 按"这轮没办成"处理——线索保持打开，别在提醒还没发出去的时候结掉它。
            if due_delivery_attempted && all_due_deliveries_succeeded {
                self.resolve_due_open_loop(&input, applied_state_updates)
                    .await?;
            } else {
                self.defer_due_open_loop_without_schedule(&input, applied_state_updates)
                    .await?;
            }
        }
        record_planner_decision(
            &self.executive,
            &input,
            &plan,
            selected_action.as_ref(),
            &execution,
        );
        Ok(PlannedProcessingOutcome::Planned {
            observation,
            plan,
            actions,
            feedback,
        })
    }

    /// Queue variant of [`Self::process_event_with_planner`].
    pub async fn process_next_with_planner(
        &mut self,
    ) -> Option<Result<PlannedProcessingOutcome, PlannerError>> {
        let event = self.next_event().await?;
        Some(self.process_event_with_planner(event).await)
    }

    /// Queue variant of [`Self::process_event_with_planner_and_actions`].
    pub async fn process_next_with_planner_and_actions(
        &mut self,
        arbiter: &ActionArbiter,
        port: &dyn ActionPort,
    ) -> Option<Result<PlannedProcessingOutcome, PlannerError>> {
        self.process_next_with_planner_and_actions_with_event(arbiter, port)
            .await
            .map(|(_, result)| result)
    }

    /// Queue variant that also returns the event being processed. Hosts that
    /// maintain an external lease (for example the autonomous conversation
    /// scheduler) can use the event to release that lease when planning fails
    /// before a normal `PlannedProcessingOutcome` is available.
    pub async fn process_next_with_planner_and_actions_with_event(
        &mut self,
        arbiter: &ActionArbiter,
        port: &dyn ActionPort,
    ) -> Option<(WorldEvent, Result<PlannedProcessingOutcome, PlannerError>)> {
        let event = self.next_event().await?;
        let result = self
            .process_event_with_planner_and_actions(event.clone(), arbiter, port)
            .await;
        Some((event, result))
    }

    /// Queue variant with a host cancellation guard. The event is returned so
    /// the host can correlate any planner error with its external lease.
    pub async fn process_next_with_planner_and_actions_with_event_and_guard(
        &mut self,
        arbiter: &ActionArbiter,
        port: &dyn ActionPort,
        guard: &(dyn Fn(&WorldEvent) -> bool + Send + Sync),
    ) -> Option<(WorldEvent, Result<PlannedProcessingOutcome, PlannerError>)> {
        let event = self.next_event().await?;
        let should_continue = || guard(&event);
        let result = self
            .process_event_with_planner_and_actions_guarded(
                event.clone(),
                arbiter,
                port,
                &should_continue,
            )
            .await;
        Some((event, result))
    }

    /// Builds a planner context from the current runtime state.  Hosts that
    /// have retrieved durable memories, open loops, or goals can extend the
    /// returned input before calling [`Planner::plan`].
    pub fn planner_input(&self, event: WorldEvent) -> PlannerInput {
        let conversation = event
            .scope()
            .conversation_id()
            .and_then(|conversation_id| self.cognitive.working().conversation(conversation_id));
        let working_memory = self
            .cognitive
            .task(event.trace().root_event_id())
            .cloned()
            .unwrap_or_default();
        // Read before `event` is moved into the input below.
        let event_for_notes = event.clone();
        // 模型输入按作用域取，而不是拿全局快照：预期与决策账里存着别的作用域的
        // 私有内容（谁在等什么、上一轮为什么沉默）。快照本身是全局诊断视图，
        // 可以给运维看，不能给模型看。
        let executive_scope = ExecutiveScope::for_event(&event_for_notes);
        let effect_ceiling = self.effect_ceiling_for(event.trace().root_event_id());
        PlannerInput::new(
            event,
            PlannerStateSnapshot::new(self.cognitive.working().global_version(), conversation),
        )
        .with_executive(self.executive.snapshot_for_scope(&executive_scope))
        .with_working_memory(working_memory)
        .with_expectation_notes(self.expectation_notes_for(&event_for_notes))
        .with_effect_ceiling(effect_ceiling)
    }

    /// Builds a planner input and opportunistically hydrates bounded durable
    /// context from the installed Core service ports. Storage failures are
    /// intentionally non-fatal during migration: a host can bring the new
    /// runtime online before every legacy store has been moved.
    pub async fn planner_input_with_context(&self, event: WorldEvent) -> PlannerInput {
        let input = self.planner_input_with_person_state(event).await;
        self.hydrate_planner_context(input).await
    }

    /// 装配这一轮的模型输入。
    ///
    /// `observe` 为假时**只做读取与装配，不跑减量**——那是"这条消息已经进过感知层"
    /// 的重放（`WorldEvent::already_observed`，给决策补交用）。少了这一步，
    /// 同一条消息的情绪/关系增量会被记两遍（§9.87）。
    async fn prepare_turn_input(
        &mut self,
        event: WorldEvent,
        observe: bool,
    ) -> Result<PlannerInput, PlannerError> {
        self.flush_prediction_affect().await;
        let mut input = self.planner_input_with_person_state(event).await;
        // Replace both fields even for a newcomer or an unavailable store:
        // the previous person's working copy must not enter this turn.
        self.cognitive.hydrate_person_state(
            planner_person_id(&input).map(|person_id| crate::state::cognitive::PersonStateOwner {
                person_id,
                conversation_id: input.event.scope().conversation_id(),
            }),
            input.affect,
            input.relation,
        );
        if !observe {
            // **重放**：这一条消息的观察已经发生过了。只保留读取到的状态
            // （上面 `hydrate_person_state` 已经把它们填进 `input`），不跑减量、
            // 也不记状态迁移——否则她会因为同一条消息对这个人的熟悉度涨两次。
            //
            // 测试专用计数：**"跳过"这件事本身要可观测**。否则这条分支只能靠
            // "有没有多记一条迁移"来验，而减量的增量本来是条件性的（关系状态不存在时
            // 一条都不记），于是用例会在"两条都没记"的情况下空过。
            #[cfg(test)]
            REPLAY_REDUCTIONS_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Ok(input);
        }
        let mut reducer = crate::StateReducer::new(
            self.services.clone(),
            &mut self.cognitive,
            &self.affect_transition,
        );
        let result = reducer.observe_interaction(&input).await;
        let changes = reducer.into_changes();
        self.note_state_transition(&changes);
        result.map_err(|failure| {
            state_update_error(
                failure.kind,
                failure.message,
                failure.applied_before_failure,
            )
        })?;
        input.affect = self.cognitive.affect();
        input.relation = self.cognitive.relation();
        Ok(input)
    }

    async fn planner_input_with_person_state(&self, event: WorldEvent) -> PlannerInput {
        let mut input = self.planner_input(event);
        let person_id = planner_person_id(&input);
        if let Some(services) = self.services.as_ref()
            && let Some(person_id) = person_id
        {
            // Missing rows permit initialization; failed reads must remain
            // unavailable so a neutral fallback cannot overwrite stored state.
            match services.relations.get(person_id).await {
                Ok(relation) => input = input.with_relation(relation),
                Err(_) => input = input.with_relation_unavailable(true),
            }
            match services.affect.get(person_id).await {
                Ok(affect) => input = input.with_affect(affect),
                Err(_) => input = input.with_affect_unavailable(true),
            }
        }
        input
    }

    async fn hydrate_planner_context(&self, mut input: PlannerInput) -> PlannerInput {
        let event = input.event.clone();
        // Retrieval query is the recent conversation window plus who is speaking,
        // not only the last utterance. A 3-character group message like「差一点」
        // used to be the whole query and then matched dozens of「一点」memories.
        let recall_query = retrieval_query_from_input(&input);

        let mind = self
            .retrieve_mind_snapshot(&input, recall_query.text())
            .await;
        // 校准回路的出口：她在哪些工具/领域上最近不准、总体上还准不准、以及
        // 世界那一边怎么说。规划看得见它们，才谈得上"影响未来的预测"。
        //
        // 它挂在**服务容器之前**：这几项要么是 runtime 自己记的账，要么来自
        // 宿主装进来的来源，都不依赖 store——一个没有 store 的宿主同样该看得见
        // "这个工具她最近老用不准"。
        let calibration_now = Utc::now();
        input = input
            .with_mind(mind)
            .with_self_assessment(self.calibration.self_assessment(calibration_now))
            .with_tool_reliability(
                self.calibration
                    .weakest(calibration_now, MAX_CALIBRATION_RECORDS),
            )
            .with_world_confidence(self.world_confidence_readings());

        let Some(services) = self.services.as_ref() else {
            return input;
        };
        let conversation_id = event.scope().conversation_id();
        let person_id = planner_person_id(&input);

        let mut memories = Vec::new();
        let mut person_profile = Vec::new();
        let mut open_loops = Vec::new();
        let mut goals = Vec::new();
        let mut participants = Vec::new();

        if let Some(conversation_id) = conversation_id {
            let scope = MemoryScope::Conversation(conversation_id);
            let query = memory_query_from_retrieval(scope, &recall_query, 32);
            if let Ok(recalled) = services.memory.recall(&query).await {
                extend_unique_memories(&mut memories, recalled);
            }
            let owner = Owner::Conversation(conversation_id);
            if let Ok(listed) = services.open_loops.list(&owner, 32).await {
                extend_unique_open_loops(&mut open_loops, listed);
            }
            hydrate_goal_owner(
                services.goals.as_ref(),
                Owner::Conversation(conversation_id),
                &mut goals,
            )
            .await;
            if let Ok(listed) = services
                .conversation_members
                .list(conversation_id, MAX_PLANNER_PARTICIPANTS)
                .await
            {
                participants = listed;
            }
        }
        // 这个人**私下的**那一份记忆（person 作用域）：私聊、或明确以他为作用域的事件里
        // 照旧；**群聊里也给他本人**——2026-09-16 用户定下的口径。
        //
        // 为什么可以放宽到这一步：作用域是**按发言人**取的（`person_id` 就是这条消息的
        // 发送者），所以群聊里放进去的永远只是"提问者自己跟她说过的话"，别人的私聊记忆
        // 一条也不会进群。用户要的正是"我刚跟她通过电话，在群里问她得记得"。
        //
        // 仍未放开的是他名下的**未完结线索与目标**：那是她的行为状态（她打算做的事），
        // 不是"他记起自己说过什么"，公开场合展开会改变她在群里的行为。Mind 那条路对
        // 私聊作用域的整体恢复仍走 `ConversationKind::Direct`。
        //
        // 关系与情绪不在闸门之内：那是她自己的状态，不是用户说过的话；群聊的语气档
        // 与静默门控正是靠它工作的。
        if let Some(person_id) = person_id {
            let scope = MemoryScope::Person(person_id);
            let query = memory_query_from_retrieval(scope, &recall_query, 32);
            if let Ok(recalled) = services.memory.recall(&query).await {
                extend_unique_memories(&mut memories, recalled);
            }
            // 档案是**另一条路**：不看这一轮说了什么，只按作用域与类别取。
            // 读失败就留空（档案是加分项，不该让整轮没有输入）。
            let profile = MemoryQuery::profile(scope, crate::MAX_PERSON_PROFILE_FACTS);
            if let Ok(recalled) = services.memory.recall(&profile).await {
                person_profile = recalled;
            }
            if event_is_private_to(&event, person_id) {
                let owner = Owner::Person(person_id);
                if let Ok(listed) = services.open_loops.list(&owner, 32).await {
                    extend_unique_open_loops(&mut open_loops, listed);
                }
                hydrate_goal_owner(
                    services.goals.as_ref(),
                    Owner::Person(person_id),
                    &mut goals,
                )
                .await;
            }
        }

        match event.scope() {
            EventScope::Global => {
                hydrate_goal_owner(services.goals.as_ref(), Owner::Global, &mut goals).await;
            }
            EventScope::Goal { goal_id } => {
                if let Ok(Some(goal)) = services.goals.get(goal_id).await
                    && goal.id() == goal_id
                {
                    let owner = goal.owner();
                    extend_unique_goals(&mut goals, [goal]);
                    hydrate_goal_owner(services.goals.as_ref(), owner, &mut goals).await;
                }
            }
            EventScope::Conversation { .. } | EventScope::Person { .. } => {}
        }

        // 未结之事的**激活**：把这一轮的话与她名下那些还没闭合的事接起来。
        // 它必须在 `open_loops` 装好之后算——激活度是"相对这句话"的性质，
        // 而 `open_loops` 是"她手上所有还没闭合的事"。
        let now = Utc::now();
        let activations = crate::activate_open_loops(
            &open_loops,
            recall_query.text(),
            now,
            self.expression.parameters().open_loop,
        );
        // **未结之事也要把相关的记忆捞上来。** 这一步是"未完成的事影响 recall"
        // 的落点：上面那次召回用的是**这一轮说了什么**，答不了"关于这件还没做完
        // 的事，她记得什么"。所以只在这一轮确实激活了某件未结之事时，再用**那件
        // 事**当查询词补一次召回——没有激活就不多花这一次读库。
        //
        // 合并进的是同一个 `memories`（按 id 去重），所以它不会挤掉按本轮话召回的
        // 结果；上限仍由 `PlannerInput` 自己那道校验兜着。
        if let Some(focus) = activations.first()
            && !focus.summary().trim().is_empty()
            && let Some(conversation_id) = conversation_id
        {
            let query = crate::MemoryQuery::new_truncating(
                MemoryScope::Conversation(conversation_id),
                focus.summary().to_owned(),
                RECALL_LIMIT,
            );
            if let Ok(recalled) = services.memory.recall(&query).await {
                extend_unique_memories(&mut memories, recalled);
            }
        }
        // Speaker + conversation-kind stay on the recalled set. Group turns
        // keep every member's conversation row; a DM must not present another
        // person's (or a group's) utterance as if this peer said it. Filter
        // before thought generation so a leaked row cannot seed a thought.
        let memories =
            retain_memories_for_turn(memories, person_id, planner_conversation_kind(&input));
        // 还没消化的预测误差：她原本以为会怎样、现实差了多少。
        // 它是"情绪为什么不对"的唯一解释来源，所以和记忆、目标一样进上下文。
        let prediction_errors = self.predictions.salient_for(
            &crate::executive::ExecutiveScope::for_event(&event),
            now,
            MAX_PREDICTION_ERRORS_IN_CONTEXT,
        );

        // **她此刻想到什么。** 纯函数，一次模型调用都没有：从刚装好的记忆、未结
        // 之事、预测误差、目标与她此刻的状态里折出来。念头随后走两条路——进这一轮
        // 的上下文（模型因此看得到她在想什么），以及表达冲动里的一个因子；
        // **没有任何一条路把它变成一条要发出去的消息**。
        let thoughts = crate::think(
            &crate::ThinkInput {
                memories: &memories,
                open_loops: &activations,
                prediction_errors: &prediction_errors,
                goals: &goals,
                affect: input.affect,
                now,
            },
            self.thought_tuning,
        );

        // **离线时想出来的事也跟着进这一轮**：她安静的时候没有闲着，只是没有输出。
        //
        // **但只带这一轮看得见的那几批**（见 `visible_offline_owners`）。念头正文是
        // 被召回记忆的原文，全量并进来等于让一个会话的私事出现在另一个会话的提示词里；
        // 擦除之后更是直接把删掉的那段话端给外部模型。
        let mut thoughts = thoughts;
        for thought in self
            .offline_thoughts
            .visible(&visible_offline_owners(&event, person_id))
        {
            thoughts.insert(thought.clone(), now, self.thought_tuning);
        }
        input = input
            .with_thoughts(thoughts.iter().cloned().collect())
            .with_memories(memories)
            .with_person_profile(person_profile)
            .with_open_loops(open_loops)
            .with_goals(goals)
            .with_participants(participants)
            .with_activated_open_loops(activations)
            .with_prediction_errors(prediction_errors);

        if let Some(view) = self
            .services
            .as_ref()
            .and_then(|services| services.behavioral_view.as_deref())
        {
            input = input
                .with_own_promises(view.open_promises(person_id, conversation_id, now))
                .with_open_threads(view.open_threads(person_id, conversation_id, now))
                .with_feelings(view.feelings(
                    person_id,
                    conversation_id,
                    now,
                    &crate::FeelingScaleParams::default(),
                ))
                .with_episodes(view.episodes(
                    person_id,
                    conversation_id,
                    now,
                    &crate::EpisodeScaleParams::default(),
                ));
        }

        input
    }

    async fn retrieve_mind_snapshot(
        &self,
        input: &PlannerInput,
        recall_query: &str,
    ) -> crate::MindSnapshot {
        let Some(mind) = self.mind.as_ref() else {
            return crate::MindSnapshot::empty();
        };
        if mind.influence_mode == MindInfluenceMode::Disabled {
            return crate::MindSnapshot::empty();
        }
        let topic = input
            .state
            .conversation
            .as_ref()
            .and_then(|conversation| conversation.current_topic.as_deref());
        let person_id = autonomous_direct_person(input);
        let Ok(request) = MindSnapshotRequest::for_autonomous_conversation(
            &input.event,
            person_id,
            topic,
            mind.limits,
            mind.influence_mode,
        ) else {
            return crate::MindSnapshot::empty();
        };
        // Overlay the windowed retrieval query so Mind ranking sees the same
        // conversation context as long-term memory, not only the last line.
        let request = request
            .with_query(recall_query)
            .with_self_efficacy(self.self_efficacy);
        // Latest *completed* snapshot: inbound agenda/open-loop settlement
        // now runs in the background, so this turn may still see the previous
        // completed state. That matches the old 150ms timeout path (which
        // already planned on a stale/empty snapshot) while letting settlement
        // finish instead of being cancelled mid-recall.
        match timeout(mind.timeout, mind.provider.snapshot(&request)).await {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(_)) | Err(_) => crate::MindSnapshot::empty(),
        }
    }

    async fn apply_state_updates(
        &mut self,
        input: &PlannerInput,
        plan: &DecisionPlan,
        deferred_open_loop_resolution: Option<crate::OpenLoopId>,
    ) -> Result<usize, PlannerError> {
        let event = &input.event;
        let person_id = event_person_id(event).or_else(|| match event.scope() {
            EventScope::Person { person_id } => Some(person_id),
            _ => None,
        });

        // Validate every target before the first persistence call. A planner
        // may only mutate state that was durably hydrated into this turn;
        // otherwise one bad later proposal could leave earlier store updates
        // partially applied or cross a conversation/person boundary.
        //
        // StateWriteScope owns preflight; StateReducer owns the subsequent
        // port writes and working-copy transitions.
        let write_scope = crate::StateWriteScope::for_turn(input);
        for update in &plan.state_updates {
            write_scope
                .validate(update)
                .map_err(|violation| state_update_error(violation.kind, violation.message, 0))?;
        }

        // Core service ports are intentionally independent. We therefore use
        // fail-fast commits and report how many earlier proposals were already
        // applied instead of pretending the batch is transactional.
        //
        // 执行本身住在 `state_transition`（v2 那条 StateChange / StateReducer 通道）：
        // 判据与写入在同一处，runtime 只负责把失败包成 `PlannerError`。
        let (applied, changes) = {
            let mut reducer = crate::StateReducer::new(
                self.services.clone(),
                &mut self.cognitive,
                &self.affect_transition,
            );
            let turn = crate::TurnWrites {
                input,
                person_id,
                deferred_open_loop_resolution,
                // 积压读数按这一轮事件的作用域取（与表达驱动那边同一个口径）。
                prediction_pressure: self.predictions.pressure_for(
                    &crate::executive::ExecutiveScope::for_event(event),
                    Utc::now(),
                ),
            };
            let applied = reducer.apply_all(&plan.state_updates, &turn).await;
            (applied, reducer.into_changes())
        };
        // Earlier independent commits remain real even when a later write fails.
        self.note_state_transition(&changes);
        applied.map_err(|failure| {
            state_update_error(
                failure.kind,
                failure.message,
                failure.applied_before_failure,
            )
        })
    }

    async fn resolve_due_open_loop(
        &mut self,
        input: &PlannerInput,
        applied_before_failure: usize,
    ) -> Result<(), PlannerError> {
        let event = &input.event;
        let open_loop_id = due_open_loop_id(event).ok_or_else(|| {
            state_update_error(
                "resolve_open_loop",
                "the event is not an open-loop due event",
                applied_before_failure,
            )
        })?;
        if !planner_input_contains_open_loop(input, open_loop_id) {
            return Err(state_update_error(
                "resolve_open_loop",
                format!("open loop {open_loop_id} was not hydrated for the event owner"),
                applied_before_failure,
            ));
        }
        let services = self.services.as_ref().ok_or_else(|| {
            state_update_error(
                "resolve_open_loop",
                "Core services are unavailable",
                applied_before_failure,
            )
        })?;
        services
            .open_loops
            .resolve(open_loop_id, Utc::now())
            .await
            .map_err(|error| {
                state_update_error(
                    "resolve_open_loop",
                    error.to_string(),
                    applied_before_failure,
                )
            })?;
        self.cognitive
            .apply(
                crate::StateInput::ResolveOpenLoop { open_loop_id },
                Utc::now(),
                crate::AffectTuning::default(),
            )
            .map_err(|error| {
                state_update_error(
                    "resolve_open_loop",
                    error.to_string(),
                    applied_before_failure,
                )
            })?;
        Ok(())
    }

    /// 这一轮没能把到期线索送到人面前：关掉它的调度租约、让线索保持打开。
    ///
    /// `defer(id, None, ..)` 会把 `due_at` 清成 NULL，而 `claim_due` 要求
    /// `due_at IS NOT NULL`——也就是**不再自动重排**。这是本模块的既定政策
    /// （`due_*_is_unscheduled_and_not_dispatched_again` 那一组测试钉着它）：
    /// 一次提醒送不到就不再自动重试，避免反复打扰对方；线索本身仍然开着，
    /// 她想起来时还看得见它。它**不等于**结案：结案另有判据（真的送达过），
    /// 见 [`Self::resolve_due_open_loop`]。
    async fn defer_due_open_loop_without_schedule(
        &mut self,
        input: &PlannerInput,
        applied_before_failure: usize,
    ) -> Result<(), PlannerError> {
        let event = &input.event;
        let open_loop_id = due_open_loop_id(event).ok_or_else(|| {
            state_update_error(
                "defer_open_loop",
                "the event is not an open-loop due event",
                applied_before_failure,
            )
        })?;
        if !planner_input_contains_open_loop(input, open_loop_id) {
            return Err(state_update_error(
                "defer_open_loop",
                format!("open loop {open_loop_id} was not hydrated for the event owner"),
                applied_before_failure,
            ));
        }
        let services = self.services.as_ref().ok_or_else(|| {
            state_update_error(
                "defer_open_loop",
                "Core services are unavailable",
                applied_before_failure,
            )
        })?;
        services
            .open_loops
            .defer(open_loop_id, None, Utc::now())
            .await
            .map_err(|error| {
                state_update_error("defer_open_loop", error.to_string(), applied_before_failure)
            })?;
        Ok(())
    }

    #[must_use]
    pub const fn state(&self) -> &WorkingState {
        self.cognitive.working()
    }

    /// 她此刻的认知状态。**只读**：改它必须经 `CognitiveState::apply`。
    #[must_use]
    pub const fn cognitive_state(&self) -> &crate::CognitiveState {
        &self.cognitive
    }

    /// 最近几次状态迁移的一行摘要，**由新到旧**。
    ///
    /// 这是"一次 state transition 可以被观察"的对外接口：宿主自己决定往哪写
    /// （日志、后台面板、诊断命令）——core 没有日志依赖，也不该为这一件事引入一个。
    #[must_use]
    /// **仅供测试**：有多少条事件因为"已经观察过"而跳过了减量。
    #[cfg(test)]
    pub(crate) fn replay_reductions_skipped() -> u64 {
        REPLAY_REDUCTIONS_SKIPPED.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn recent_transitions(&self) -> Vec<String> {
        self.transition_log.iter().rev().cloned().collect()
    }

    /// 记下这次迁移改了什么。
    ///
    /// 只留一行摘要、只留最近 [`MAX_TRANSITION_LOG`] 次：它是给人看的诊断面，不是
    /// 账本。真要复盘一次决策的因果，请用决策记录与校准账本那几本有界的持久账。
    /// 记一条**开机期**的存储失败。
    ///
    /// 这些失败没有事件可以挂靠（那时还没有任何一轮），但"她带着多少过去的记录
    /// 开机"是诊断面必须看得见的一件事：没有这一行，一次读库失败与"本来就是空
    /// 账本"在界面上完全一样。
    pub(crate) fn note_startup_failure(&mut self, what: impl Into<String>) {
        self.note_diagnostic(what);
    }

    /// 记一条给人看的诊断行（有界，最新的在后）。
    pub(crate) fn note_diagnostic(&mut self, what: impl Into<String>) {
        let what = what.into();
        if self.transition_log.len() >= MAX_TRANSITION_LOG {
            self.transition_log.pop_front();
        }
        self.transition_log.push_back(what.clone());
        self.note_turn_transition(what);
    }

    fn note_state_transition(&mut self, changes: &[crate::StateChange]) {
        if changes.is_empty() {
            return;
        }
        let described = crate::state::cognitive::describe_changes(changes);
        if self.transition_log.len() >= MAX_TRANSITION_LOG {
            self.transition_log.pop_front();
        }
        self.transition_log.push_back(described.clone());
        self.note_turn_transition(described);
    }

    /// 把一行诊断同时记进"本轮"那本账（有界，取走即清）。
    fn note_turn_transition(&mut self, described: String) {
        if self.turn_transitions.len() >= MAX_TRANSITION_LOG {
            self.turn_transitions.remove(0);
        }
        self.turn_transitions.push(described);
        if !self.pre_decision_deltas_frozen {
            self.pre_decision_delta_lines =
                crate::pre_decision::count_delta_lines(&self.turn_transitions);
        }
    }

    /// Freeze the pre-decision state-delta count. Call immediately before
    /// action dispatch so speak-induced transitions cannot inflate the value.
    fn freeze_pre_decision_deltas(&mut self) {
        self.pre_decision_delta_lines =
            crate::pre_decision::count_delta_lines(&self.turn_transitions);
        self.pre_decision_deltas_frozen = true;
    }

    #[must_use]
    pub fn pre_decision_delta_lines(&self) -> u16 {
        self.pre_decision_delta_lines
    }

    #[must_use]
    pub fn scope_activity(&self) -> &crate::ScopeActivityTracker {
        &self.scope_activity
    }

    #[must_use]
    pub fn scope_activity_mut(&mut self) -> &mut crate::ScopeActivityTracker {
        &mut self.scope_activity
    }

    /// 取走**本轮**产出的状态迁移（由回合报告调用，取走即清）。
    ///
    /// 这是"一次 state transition 在回合边界上可见"的接口：`recent_transitions()`
    /// 给的是跨回合的尾巴，这个给的是"刚刚这一轮改了什么"——宿主拿它记日志、上面板。
    #[must_use]
    pub fn take_turn_transitions(&mut self) -> Vec<String> {
        self.pre_decision_deltas_frozen = false;
        self.pre_decision_delta_lines = 0;
        std::mem::take(&mut self.turn_transitions)
    }

    fn peek_turn_transitions(&self) -> &[String] {
        &self.turn_transitions
    }

    /// Consult the neuro advisor **before** speak intents dispatch.
    ///
    /// Features are built from the observation and the event's own timestamp —
    /// the same pre-decision columns the trainer uses. A neuro `silent` strips
    /// turn-output speak intents; a neuro `speak` allows an already-planned
    /// reply and never invents one.
    fn apply_neuro_speak_gate(
        &self,
        observation: &mut RuntimeObservation,
        plan: crate::DecisionPlan,
        event: &WorldEvent,
    ) -> crate::DecisionPlan {
        use crate::neuro_advisor::{
            consult_speak_gate, rule_replay_action_from_plan, suppress_turn_output_speak,
        };
        use chrono::Timelike;

        let rule_chosen = rule_replay_action_from_plan(&plan);
        let mut preliminary = crate::replay::TurnReplay::planned(
            observation,
            rule_chosen,
            false,
            0,
            self.peek_turn_transitions(),
            observation.expression_disposition,
        );
        preliminary.hour_of_day = u8::try_from(event.occurred_at().hour()).ok();

        let advisor = self
            .services()
            .and_then(|services| services.neuro_advisor.as_deref());
        let (suppress, record) = consult_speak_gate(advisor, &preliminary, rule_chosen);
        observation.neuro_decision = Some(record);
        if suppress {
            suppress_turn_output_speak(plan)
        } else {
            plan
        }
    }

    /// Drop planned speak when a host quiet commitment applies.
    ///
    /// Runs after the neuro gate so a commitment is the recorded reason even
    /// if the advisor would also have silenced. Continue directives are
    /// demoted here, before state updates land.
    fn apply_quiet_speak_gate(
        &self,
        observation: &mut RuntimeObservation,
        plan: crate::DecisionPlan,
        event: &WorldEvent,
    ) -> crate::DecisionPlan {
        let Some(gate) = self
            .services()
            .and_then(|services| services.quiet_speak_gate.as_deref())
        else {
            return plan;
        };
        let consult = gate.consult(event);
        if !consult.applies() {
            return plan;
        }
        observation.neuro_decision = Some(crate::neuro_advisor::NeuroDecisionRecord {
            source: crate::neuro_advisor::NeuroDecisionSource::Rules,
            reason: crate::neuro_advisor::NeuroDecisionReason::QuietCommitment,
        });
        crate::quiet_speak::apply_quiet_consult(plan, &consult)
    }
}

/// 一次表达闸门的产物：判定本身 + 同一批状态上算出来的记忆编码判据。
struct ExpressionPass {
    assessment: ExpressionAssessment,
    /// **这一轮的冲动处置**，当场从 `assessment` 取出（判据只有一处：
    /// [`ExpressionAssessment::disposition`]）。它随观察结果走到回合报告，
    /// 再落成回放账本的那一列——运维侧"她今天为什么这么安静"靠的就是它。
    disposition: ImpulseDisposition,
    encoding: crate::EncodingStrength,
    /// 折出 `encoding` 的那份证据。痕迹那一层直接复用它——重算一次会让两层
    /// 对"这一轮是什么"有两份可能分叉的看法。
    encoding_evidence: crate::EncodingEvidence,
}

/// 一次表达闸门的入口结论。
// 判定那一支比"判据表怎么填"这一支大得多（评估里带着冲动、决定与表达约束）；
// 它每轮只走一次、不驻留，为它加一层间接（`Box`）换来的只是每次都要解引用。
#[allow(clippy::large_enum_variant)]
enum ExpressionGate {
    /// 判定跑完了：`ExpressionSystem::assess` 给出的决定说了算。
    Assessed(ExpressionPass),
    /// **判定之前就被拦下**：这一轮结构上就没有得说——没有可投递的落点、这个人
    /// 名下没有任何一条有据可依的理由、或者她今天已经没有社交电量。
    ///
    /// 这三条都没有冲动读数，所以**不编一份评估出来**：编出来的数字（冲动多少、
    /// 社交风险多少）只会是假的，而决策账本与运维面读的正是那些数字。
    Prejudged {
        reason: ExpressionSilenceReason,
        /// 判定发生的那一刻（决策记录要它；与评估那条路读的是同一个钟）。
        judged_at: DateTime<Utc>,
    },
}

/// 主动开口那一轮里，"判定之前"就要成立的三件事。
///
/// 它们不是"她有多想说"，而是"这一轮有没有得说"：
///
/// - **没有落点**（宿主说这个人此刻不可达）：结构上就送不出去；
/// - **没有理由**（五条动机一条都不成立，见 `proactive::project_motive`）：
///   光"好奇"不算理由，得有记忆或近期事件做锚点；
/// - **没有电量**（宿主那本按人设记的社会电量低于它自己那道硬闸门）。
///
/// 顺序与并进回合之前那三道一致，理由是诊断面读到的应当是**最先**挡住它的那一条。
fn prejudged_initiative_silence(
    context: crate::proactive::ProactiveContext,
    candidate: crate::proactive::ProactiveCandidate,
) -> Option<ExpressionSilenceReason> {
    if !candidate.delivery_available() {
        return Some(ExpressionSilenceReason::NoDeliverableTarget);
    }
    if context.social_energy() < MIN_INITIATIVE_SOCIAL_ENERGY {
        return Some(ExpressionSilenceReason::LowSocialEnergy);
    }
    None
}

/// 宿主那道"今天还有没有力气主动开口"的下限（`ProactiveContext::social_energy`，
/// 由人设的能量与社会自信折出来）。
///
/// **它原本写在宿主里**（`decide_with_state` 的第一段闸门），并进回合之后搬到这里：
/// 判定点只能有一个，硬闸门跟着它一起走，否则"她今天不该开口"会在两个地方各判一次。
const MIN_INITIATIVE_SOCIAL_ENERGY: u8 = 30;

/// 一次判定落进决策账本时用的理由标签。
fn expression_reason_tags(decision: &ExpressionDecision) -> Vec<crate::ExecutiveReasonTag> {
    use crate::ExecutiveReasonTag as Tag;
    match decision {
        ExpressionDecision::Speak => Vec::new(),
        ExpressionDecision::Wait(_) => vec![Tag::ExpressionDeferred],
        ExpressionDecision::Silence(silence) => vec![reason_tag_of(silence.reason())],
    }
}

/// 沉默理由落进决策账本时用的标签。
///
/// 抽出来是因为它现在有两个生产者：判定给出的沉默，以及**判定之前**的拦下
/// （[`ExpressionGate::Prejudged`]）——两条路必须落同一个词，否则"她为什么没开口"
/// 会因为走的哪条路而有两种拼写。
fn reason_tag_of(reason: ExpressionSilenceReason) -> crate::ExecutiveReasonTag {
    use crate::ExecutiveReasonTag as Tag;
    match reason {
        ExpressionSilenceReason::NoImpulse => Tag::NoExpressionImpulse,
        ExpressionSilenceReason::Suppressed => Tag::ExpressionSuppressed,
        ExpressionSilenceReason::AlreadyExpressed => Tag::ExpressionCooldown,
        ExpressionSilenceReason::NotForHer => Tag::NotAddressedToHer,
        ExpressionSilenceReason::ReplyNotAllowed => Tag::ReplyNotAllowed,
        ExpressionSilenceReason::NoDeliverableTarget => Tag::NoDeliverableTarget,
        ExpressionSilenceReason::DailyLimitReached => Tag::ExpressionDailyLimitReached,
        ExpressionSilenceReason::SystemBusy => Tag::ExpressionSystemBusy,
        ExpressionSilenceReason::LowSocialEnergy => Tag::ExpressionLowSocialEnergy,
        ExpressionSilenceReason::NoGroundedSignal => Tag::NoGroundedReason,
        // "想说但现在不说"落进账本时用的是**等待**那个词：它是一个决定，不是一个
        // 沉默理由（见 `ExpressionSilenceReason::NotTheRightMoment` 的说明）。
        ExpressionSilenceReason::NotTheRightMoment => Tag::ExpressionDeferred,
    }
}

/// 这一轮经历了什么——痕迹那一层要的那一句话。
///
/// 它**由 Core 从事件本身折出来**，不是模型写的：痕迹的键要稳定，才能把
/// "同一件事"认出来，而模型的措辞每次都会变（见 `trace_key`）。
fn trace_summary(event: &WorldEvent) -> String {
    if let Some(text) = event.kind().message_text() {
        return text
            .trim()
            .chars()
            .take(crate::MAX_MEMORY_TRACE_SUMMARY_CHARS)
            .collect();
    }
    match event.kind() {
        WorldEventKind::HostDeclared(host) => host.summary().to_owned(),
        WorldEventKind::ToolCompleted(tool) => format!("{} 完成", tool.operation),
        WorldEventKind::ToolFailed(tool) => format!("{} 失败", tool.operation),
        _ => String::new(),
    }
}

/// 一件未结之事该挂在谁名下：会话作用域的事件挂在会话上。
fn open_loop_owner_for_event(event: &WorldEvent) -> crate::Owner {
    match event.scope() {
        EventScope::Conversation { conversation_id } => crate::Owner::Conversation(conversation_id),
        EventScope::Person { person_id } => crate::Owner::Person(person_id),
        EventScope::Goal { .. } | EventScope::Global => crate::Owner::Global,
    }
}

/// 归属折成记忆作用域。
///
/// 两个枚举是同一个维度（人 / 会话 / 不属于任何一段关系），只是落库那一侧叫
/// `MemoryScope`、认知对象那一侧叫 `Owner`。转换写在这里而不是各处 `match`，
/// 免得某一天有一处把 `Person` 和 `Conversation` 接反。
const fn memory_scope_for_owner(owner: crate::Owner) -> crate::MemoryScope {
    match owner {
        crate::Owner::Person(person_id) => crate::MemoryScope::Person(person_id),
        crate::Owner::Conversation(conversation_id) => {
            crate::MemoryScope::Conversation(conversation_id)
        }
        crate::Owner::Global => crate::MemoryScope::Global,
    }
}

fn observed_without_planning(observation: RuntimeObservation) -> PlannedProcessingOutcome {
    PlannedProcessingOutcome::Planned {
        observation,
        plan: DecisionPlan::silent(),
        actions: Vec::new(),
        feedback: Vec::new(),
    }
}

/// Append only bounded metadata that is useful for future arbitration.
/// PlannerInput deliberately has no model-confidence field, so zero means
/// "unknown" rather than inventing confidence from event salience or output
/// quality. A failed record write is telemetry loss, not a runtime failure.
///
/// 模型归因取自 `execution`——**实际答了这一轮的那一档**，由分发了这次调用的
/// 端口层报告。以前它是从 `input` 里调用前的 `current_tier` 推的，于是"强档失败、
/// 本体接手"的那一轮被记成 `Standard / fallback_used=false / version=None`。
fn record_planner_decision(
    executive: &ExecutiveController,
    input: &PlannerInput,
    plan: &DecisionPlan,
    materialized_action: Option<&crate::ProposedAction>,
    execution: &crate::ModelExecution,
) {
    let capability = &input.executive.cognitive_capability;
    let selected_cognitive_tier = execution.tier();
    let fallback_used = execution.fallback_used();
    let mut record = DecisionRecord::new(input.event.id(), plan.disposition, Utc::now());
    record.selected_action = materialized_action
        .and_then(decision_action_kind_from_proposed_action)
        .or_else(|| {
            plan.intents
                .iter()
                .find_map(decision_action_kind_from_intent)
        });
    record.selected_action_id = materialized_action.and_then(crate::ProposedAction::action_id);
    record.relevant_agenda_items = input
        .mind
        .agenda()
        .iter()
        .take(crate::MAX_SNAPSHOT_ITEMS)
        .map(|item| item.id)
        .collect();
    record.selected_cognitive_tier = selected_cognitive_tier;
    record.fallback_used = fallback_used;
    // 版本只在本体真的答了的时候记。执行来源说不出是哪一档时留空，
    // 而不是拿快照里"装了哪个本体"冒充"这一轮用了它"。
    record.intrinsic_model_version = match selected_cognitive_tier {
        Some(crate::CognitiveTier::Intrinsic) => execution
            .intrinsic_version()
            .cloned()
            .or_else(|| capability.intrinsic_version.clone()),
        _ => None,
    };
    record.reason_tags = decision_reason_tags(input, selected_cognitive_tier, fallback_used);
    if let Some(proposal) = input.expression_proposal.as_ref() {
        record.confidence = proposal.brief().impulse();
        match proposal.decision() {
            ExpressionDecision::Speak => {
                // Core 候选开口，而计划里一个表达都没有：留下模型反向改判的痕迹。
                if !plan
                    .intents
                    .iter()
                    .any(|intent| matches!(intent, crate::CognitiveIntent::Speak { .. }))
                {
                    record
                        .reason_tags
                        .push(crate::ExecutiveReasonTag::ExpressionDropped);
                }
            }
            ExpressionDecision::Wait(_) | ExpressionDecision::Silence(_) => {
                record
                    .reason_tags
                    .extend(expression_reason_tags(proposal.decision()));
                if proposal.authority() == crate::ExpressionAuthority::Protected {
                    record
                        .reason_tags
                        .push(crate::ExecutiveReasonTag::ExpressionProtected);
                }
                if plan.requests_expression_reconsideration() {
                    record
                        .reason_tags
                        .push(crate::ExecutiveReasonTag::ExpressionReconsidered);
                }
            }
        }
    }

    let scope = crate::executive::ExecutiveScope::for_event(&input.event);
    // 记账不在这里：它记在**投递成真**那一刻（观察到 `ActionSucceeded`）。判出
    // "要说"而计划里没有、或计划有而投递被拒的那一轮都没有发生，不该吃掉冷却与
    // 配额——更重要的是，主动开口那条路不经过这里，记在这里它永远看不见。
    let _ = executive.record_decision_for_scope(scope, record);
}

fn decision_action_kind_from_intent(intent: &crate::CognitiveIntent) -> Option<DecisionActionKind> {
    Some(match intent {
        // 表达就是表达：**决策记录不再区分"回复"与"主动接触"**（第五步）。
        //
        // 这个区分以前靠 `send_message` / `reach_out` 两个落盘取值承担，而它们正是
        // "同一个动作两个变体"的产物（台账 §2.2）。收口之后 Core 只有一个表达动作，
        // 决策记录照实记 `speak`；"送给谁"从来不在这条记录里，而真正发出去了的东西
        // 由投递账本记（那张表的 `target_kind` 就是对话/人）。
        //
        // 也就是说：这是一处**有意的信息收窄**，不是漏记。谁需要知道"她那轮是回了
        // 话还是主动找人"，看投递账本的 `target_kind`。
        crate::CognitiveIntent::Speak { .. } => DecisionActionKind::Speak,
        crate::CognitiveIntent::Act { .. } => DecisionActionKind::Act,
        crate::CognitiveIntent::Noop => return None,
    })
}

fn decision_action_kind_from_proposed_action(
    action: &crate::ProposedAction,
) -> Option<DecisionActionKind> {
    Some(match action {
        crate::ProposedAction::Speak(_) => DecisionActionKind::Speak,
        crate::ProposedAction::Act(_) => DecisionActionKind::Act,
        crate::ProposedAction::Noop => return None,
    })
}

fn decision_reason_tags(
    input: &PlannerInput,
    selected_cognitive_tier: Option<crate::CognitiveTier>,
    fallback_used: bool,
) -> Vec<ExecutiveReasonTag> {
    let capability = &input.executive.cognitive_capability;
    let mut tags = Vec::new();
    let mut add = |tag| {
        if !tags.contains(&tag) && tags.len() < crate::MAX_REASON_TAGS {
            tags.push(tag);
        }
    };

    if !capability.strong_available {
        add(ExecutiveReasonTag::StrongModelUnavailable);
    }
    if !capability.intrinsic_health.can_serve() {
        add(ExecutiveReasonTag::IntrinsicModelUnavailable);
    }
    if selected_cognitive_tier == Some(crate::CognitiveTier::Intrinsic) {
        add(ExecutiveReasonTag::CognitiveTierIntrinsic);
    }
    if selected_cognitive_tier == Some(crate::CognitiveTier::Reflex) {
        add(ExecutiveReasonTag::ReflexOnly);
    }
    // 来源不可归因时不比档位：`None` 不是"最低档"，说它降级是编的。
    if selected_cognitive_tier.is_some_and(|tier| tier < capability.preferred_tier) {
        add(ExecutiveReasonTag::CognitiveTierDowngraded);
    }
    if fallback_used {
        add(ExecutiveReasonTag::IntrinsicFallbackUsed);
    }
    if !input.executive.pending_expectations.is_empty() {
        add(ExecutiveReasonTag::ExpectationPending);
    }
    tags
}

/// 这个事件是不是发生在"只属于这个人"的场合。
///
/// 私聊，或明确以他为作用域的事件，才算；群聊消息一律不算，哪怕它来自同一个人。
/// 它决定 `planner_input_with_context` 要不要展开这个人的私聊上下文（记忆、他名下
/// 的未完结线索与目标）——把私聊里知道的事带进群聊的提示词，就是让那些内容有机会
/// 被说给群里听。
fn event_is_private_to(event: &WorldEvent, person_id: PersonId) -> bool {
    match event.scope() {
        EventScope::Person {
            person_id: scoped, ..
        } => scoped == person_id,
        EventScope::Conversation { .. } => matches!(
            event.kind(),
            crate::WorldEventKind::MessageReceived(message)
                if message.conversation_kind == ConversationKind::Direct
        ),
        EventScope::Global | EventScope::Goal { .. } => false,
    }
}

fn planner_conversation_kind(input: &PlannerInput) -> Option<ConversationKind> {
    match input.event.kind() {
        crate::WorldEventKind::MessageReceived(message) => Some(message.conversation_kind),
        crate::WorldEventKind::AutonomousConversationTick(tick) => {
            tick.conversation_kind.or_else(|| {
                input
                    .state
                    .conversation
                    .as_ref()
                    .and_then(|conversation| conversation.conversation_kind)
            })
        }
        _ => input
            .state
            .conversation
            .as_ref()
            .and_then(|conversation| conversation.conversation_kind),
    }
}

/// Build the retrieval query from recent turns, topic, and the current line.
fn retrieval_query_from_input(input: &PlannerInput) -> FormedRetrievalQuery {
    let current = input
        .event
        .kind()
        .message_text()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_default();
    let conversation = input.state.conversation.as_ref();
    let empty: &[crate::state::working::CompactEvent] = &[];
    let window = conversation
        .map(|snapshot| snapshot.recent_events.as_slice())
        .unwrap_or(empty);
    form_retrieval_query(RetrievalQueryParts {
        speaker: planner_person_id(input),
        topic: conversation.and_then(|snapshot| snapshot.current_topic.as_deref()),
        window,
        current,
        max_turns: DEFAULT_RETRIEVAL_WINDOW_TURNS,
    })
}

fn memory_query_from_retrieval(
    scope: MemoryScope,
    formed: &FormedRetrievalQuery,
    limit: usize,
) -> MemoryQuery {
    MemoryQuery::new_truncating(scope, formed.text(), limit)
        .with_speakers(formed.speakers().iter().copied())
}

fn planner_person_id(input: &PlannerInput) -> Option<PersonId> {
    event_person_id(&input.event)
        .or_else(|| match input.event.scope() {
            EventScope::Person { person_id } => Some(person_id),
            _ => None,
        })
        .or_else(|| autonomous_direct_person(input))
}

fn autonomous_direct_person(input: &PlannerInput) -> Option<PersonId> {
    let crate::WorldEventKind::AutonomousConversationTick(tick) = input.event.kind() else {
        return None;
    };
    let conversation_kind = tick.conversation_kind.or_else(|| {
        input
            .state
            .conversation
            .as_ref()
            .and_then(|conversation| conversation.conversation_kind)
    });
    if conversation_kind != Some(crate::ConversationKind::Direct) {
        return None;
    }
    tick.person_id.or_else(|| {
        input
            .state
            .conversation
            .as_ref()
            .and_then(|conversation| conversation.active_people.first().copied())
    })
}

fn validate_due_open_loop_context(input: &PlannerInput) -> Result<(), PlannerError> {
    let Some(open_loop_id) = due_open_loop_id(&input.event) else {
        return Ok(());
    };
    if planner_input_contains_open_loop(input, open_loop_id) {
        Ok(())
    } else {
        Err(state_update_error(
            "resolve_open_loop",
            format!("open loop {open_loop_id} was not hydrated for the event owner"),
            0,
        ))
    }
}

fn tool_intent_count(plan: &DecisionPlan) -> usize {
    plan.intents
        .iter()
        .filter(|intent| matches!(intent, crate::CognitiveIntent::Act { .. }))
        .count()
}

fn deferred_due_open_loop_resolution(
    event: &WorldEvent,
    plan: &DecisionPlan,
) -> Option<crate::OpenLoopId> {
    let open_loop_id = due_open_loop_id(event)?;
    let resolves_due = plan.state_updates.iter().any(|update| {
        matches!(
            update,
            StateUpdateProposal::ResolveOpenLoop { open_loop_id: candidate }
                if *candidate == open_loop_id
        )
    });
    // 计划只要提出结案，结案就**一律**推迟到本轮投递结果出来之后——不再看
    // "计划里有没有动作"。
    //
    // 这里曾经要求"计划里还有非 Noop 意图"才推迟，理由是"没有动作就不可能办成，
    // 那就当场结掉"。那条推理是反的：没有动作恰恰意味着**这一轮一个字都没送到
    // 人面前**（模型这一轮决定沉默，或者只打算用工具），当场结案等于把一条从没
    // 发出去的提醒记成"已办完"，而且因为 `due_at` 被清掉，它再也不会回来。
    //
    // 真正的准入判据只有一个，就在下面：`due_delivery_attempted &&
    // all_due_deliveries_succeeded`——只有真的送达才算办完；其余一切情况走重排。
    resolves_due.then_some(open_loop_id)
}

fn state_update_error(
    kind: &'static str,
    message: impl Into<String>,
    applied_before_failure: usize,
) -> PlannerError {
    PlannerError::StateUpdate {
        kind,
        message: message.into(),
        applied_before_failure,
    }
}

fn extend_unique_memories(target: &mut Vec<crate::Memory>, values: Vec<crate::Memory>) {
    for memory in values {
        if !target.iter().any(|existing| existing.id() == memory.id()) {
            target.push(memory);
        }
    }
}

fn extend_unique_open_loops(target: &mut Vec<crate::OpenLoop>, values: Vec<crate::OpenLoop>) {
    for open_loop in values {
        if !target
            .iter()
            .any(|existing| existing.id() == open_loop.id())
        {
            target.push(open_loop);
        }
    }
}

async fn hydrate_goal_owner(
    store: &dyn crate::GoalStore,
    owner: Owner,
    target: &mut Vec<crate::Goal>,
) {
    let remaining = MAX_PLANNER_GOALS.saturating_sub(target.len());
    let limit = remaining.min(MAX_GOALS_PER_CONTEXT_OWNER);
    if limit == 0 {
        return;
    }
    if let Ok(listed) = store.list(&owner, limit).await {
        extend_unique_goals(
            target,
            listed
                .into_iter()
                .filter(|goal| goal.owner() == owner)
                .take(limit),
        );
    }
}

fn extend_unique_goals(
    target: &mut Vec<crate::Goal>,
    values: impl IntoIterator<Item = crate::Goal>,
) {
    for goal in values {
        if target.len() >= MAX_PLANNER_GOALS {
            break;
        }
        if !target.iter().any(|existing| existing.id() == goal.id()) {
            target.push(goal);
        }
    }
}

fn trusted_action_actor(event: &WorldEvent) -> Option<crate::PersonId> {
    match event.kind() {
        crate::WorldEventKind::MessageReceived(message) => Some(message.sender),
        crate::WorldEventKind::ToolCompleted(_) | crate::WorldEventKind::ToolFailed(_) => {
            event.actor()
        }
        _ => None,
    }
}

fn duplicate_action_already_succeeded(
    result: &ActionResult,
    terminal: Option<crate::executive::arbiter::AdmittedTerminal>,
) -> bool {
    matches!(
        result,
        ActionResult::Rejected(crate::ActionRejection::Duplicate { .. })
    ) && terminal == Some(crate::executive::arbiter::AdmittedTerminal::Succeeded)
}

fn action_result_event(
    parent: &WorldEvent,
    action: &crate::ProposedAction,
    result: &ActionResult,
    max_trace_depth: u8,
) -> Option<WorldEvent> {
    let idempotency_key = action.idempotency_key()?.to_owned();
    let scope = match action.scope() {
        crate::ActionScope::Conversation(conversation_id) => {
            EventScope::Conversation { conversation_id }
        }
        crate::ActionScope::Person(person_id) => EventScope::Person { person_id },
        crate::ActionScope::Global => EventScope::Global,
    };
    let kind = match result {
        ActionResult::Executed {
            outcome: crate::ActionOutcome::Act(ActOutcome::ToolCompleted { operation, output }),
            ..
        } => crate::WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
            operation: bounded_tool_text(
                operation,
                MAX_TOOL_BATCH_OPERATION_CHARS,
                MAX_TOOL_OPERATION_BYTES,
            ),
            output: bounded_tool_text(output, MAX_TOOL_RESULT_CHARS, MAX_TOOL_RESULT_BYTES),
            requires_follow_up: true,
        }),
        ActionResult::Executed {
            outcome:
                crate::ActionOutcome::Act(ActOutcome::ToolFailed {
                    operation,
                    error_category,
                    detail,
                }),
            ..
        } => crate::WorldEventKind::ToolFailed(crate::ToolFailedEvent {
            operation: bounded_tool_text(
                operation,
                MAX_TOOL_BATCH_OPERATION_CHARS,
                MAX_TOOL_OPERATION_BYTES,
            ),
            error_category: bounded_tool_text(
                error_category,
                MAX_TOOL_BATCH_OPERATION_CHARS,
                MAX_TOOL_ERROR_CATEGORY_BYTES,
            ),
            detail: bounded_tool_text(
                detail,
                crate::MAX_TOOL_ERROR_DETAIL_CHARS,
                crate::MAX_TOOL_ERROR_DETAIL_BYTES,
            ),
            requires_follow_up: true,
        }),
        ActionResult::Executed {
            outcome: crate::ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
            ..
        } => {
            crate::WorldEventKind::ActionSucceeded(crate::ActionSucceededEvent { idempotency_key })
        }
        ActionResult::Executed {
            outcome:
                crate::ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate {
                    reason,
                    ..
                }),
            ..
        } => crate::WorldEventKind::ActionFailed(crate::ActionFailedEvent {
            idempotency_key,
            error_category: format!("delivery_indeterminate:{reason}"),
        }),
        // 作为的不确定**不再冒用投递的说法**：不确定的是"工具有没有产生副作用"，
        // 不是"话有没有说出去"（台账 §6.4）。类别名因此分开，模型看到的是
        // `tool_indeterminate`——它要据此判断"要不要换个办法"，与"话没送到"不同。
        ActionResult::Executed {
            outcome: crate::ActionOutcome::Act(ActOutcome::Indeterminate { reason, .. }),
            ..
        } => crate::WorldEventKind::ActionFailed(crate::ActionFailedEvent {
            idempotency_key,
            error_category: format!("tool_indeterminate:{reason}"),
        }),
        ActionResult::Executed {
            outcome: crate::ActionOutcome::Deferred { reason },
            ..
        } => crate::WorldEventKind::ActionFailed(crate::ActionFailedEvent {
            idempotency_key,
            error_category: format!("deferred:{reason}"),
        }),
        ActionResult::Failed { error, .. } => {
            crate::WorldEventKind::ActionFailed(crate::ActionFailedEvent {
                idempotency_key,
                error_category: error.category.clone(),
            })
        }
        ActionResult::Rejected(rejection) => {
            crate::WorldEventKind::ActionRejected(crate::ActionRejectedEvent {
                idempotency_key,
                reason: rejection.to_string(),
            })
        }
        ActionResult::Noop => return None,
    };
    let event = WorldEvent::derived_from(
        parent,
        Utc::now(),
        scope,
        EventPriority::High,
        kind,
        max_trace_depth,
    )
    .ok()?;
    Some(match action.actor() {
        Some(actor) => event.with_actor(actor),
        None => event,
    })
}

/// A bounded record of which traces have ended.
///
/// Terminal roots are held as tombstones with a cap, so the record cannot grow
/// with traffic. A tombstone that ages out only means a very stale root is no
/// longer recognised as finished — a registration for it would then be accepted
/// and settled by the tracker's own quota, which is bounded either way.
#[derive(Debug, Default)]
struct TraceLifecycle {
    ended: HashSet<EventId>,
    ended_order: VecDeque<EventId>,
}

impl TraceLifecycle {
    fn record_ended(&mut self, root: EventId) {
        if !self.ended.insert(root) {
            return;
        }
        self.ended_order.push_back(root);
        while self.ended_order.len() > MAX_ENDED_TRACE_TOMBSTONES {
            let Some(expired) = self.ended_order.pop_front() else {
                break;
            };
            self.ended.remove(&expired);
        }
    }

    fn has_ended(&self, root: EventId) -> bool {
        self.ended.contains(&root)
    }
}

/// Converts every tool action result into one follow-up event. Normal adapter
/// completions retain their richer result kind; failures that happen before a
/// `ToolCompleted`/`ToolFailed` outcome are normalized to `ToolFailed` so a
/// sibling batch cannot hide a requested operation.
fn tool_follow_up_event(
    parent: &WorldEvent,
    action: &crate::ProposedAction,
    result: &ActionResult,
    max_trace_depth: u8,
) -> Option<WorldEvent> {
    let event = action_result_event(parent, action, result, max_trace_depth);
    if event.as_ref().is_some_and(|event| {
        matches!(
            event.kind(),
            WorldEventKind::ToolCompleted(_) | WorldEventKind::ToolFailed(_)
        )
    }) {
        return event;
    }
    tool_failure_follow_up_event(parent, action, result, max_trace_depth)
}

/// Normalizes failures that happen outside the tool adapter into the same
/// follow-up envelope as an ordinary `ToolFailed` result. Without this, a
/// mixed batch could hide rejected/deferred operations from the model.
fn tool_failure_follow_up_event(
    parent: &WorldEvent,
    action: &crate::ProposedAction,
    result: &ActionResult,
    max_trace_depth: u8,
) -> Option<WorldEvent> {
    let crate::ProposedAction::Act(tool) = action else {
        return None;
    };
    let (category, detail) = match result {
        ActionResult::Executed {
            outcome: crate::ActionOutcome::Deferred { reason },
            ..
        } => ("deferred".to_owned(), reason.clone()),
        ActionResult::Executed {
            outcome: crate::ActionOutcome::Act(ActOutcome::Indeterminate { reason, .. }),
            ..
        } => ("tool_indeterminate".to_owned(), reason.clone()),
        ActionResult::Failed { error, .. } => (error.category.clone(), error.to_string()),
        ActionResult::Rejected(rejection) => ("rejected".to_owned(), rejection.to_string()),
        ActionResult::Executed {
            outcome:
                crate::ActionOutcome::Act(ActOutcome::ToolCompleted { .. })
                | crate::ActionOutcome::Act(ActOutcome::ToolFailed { .. }),
            ..
        } => return None,
        // 一个工具动作拿到表达的形状：派发阶段已经按契约拒了，所以这里是纵深——
        // 真到了这一步，就记成"答非所问"，绝不落进任何"当作成功"的分支。
        ActionResult::Executed {
            outcome: crate::ActionOutcome::Expression(_),
            ..
        } => (
            "unexpected_tool_outcome".to_owned(),
            "tool action returned an expression outcome".to_owned(),
        ),
        ActionResult::Noop => (
            "noop".to_owned(),
            "tool action produced no result".to_owned(),
        ),
    };
    let scope = match tool.scope {
        crate::ActionScope::Conversation(conversation_id) => {
            EventScope::Conversation { conversation_id }
        }
        crate::ActionScope::Person(person_id) => EventScope::Person { person_id },
        crate::ActionScope::Global => EventScope::Global,
    };
    let event = WorldEvent::derived_from(
        parent,
        Utc::now(),
        scope,
        EventPriority::High,
        WorldEventKind::ToolFailed(crate::ToolFailedEvent {
            operation: bounded_tool_text(
                &tool.tool_name,
                MAX_TOOL_BATCH_OPERATION_CHARS,
                MAX_TOOL_OPERATION_BYTES,
            ),
            error_category: bounded_tool_text(
                &category,
                MAX_TOOL_BATCH_OPERATION_CHARS,
                MAX_TOOL_ERROR_CATEGORY_BYTES,
            ),
            detail: bounded_tool_text(
                &detail,
                crate::MAX_TOOL_ERROR_DETAIL_CHARS,
                crate::MAX_TOOL_ERROR_DETAIL_BYTES,
            ),
            requires_follow_up: true,
        }),
        max_trace_depth,
    )
    .ok()?;
    Some(match action.actor() {
        Some(actor) => event.with_actor(actor),
        None => event,
    })
}

/// Coalesces sibling tool results from one planner turn into one follow-up
/// event. Keeping the aggregate as a normal `ToolCompleted` event preserves
/// the existing attention/state path while giving the model one coherent
/// result set to summarize.
fn aggregate_tool_follow_up_events(
    parent: &WorldEvent,
    mut events: Vec<WorldEvent>,
    max_trace_depth: u8,
) -> Option<WorldEvent> {
    match events.len() {
        0 => return None,
        1 => {
            return bounded_single_tool_follow_up_event(parent, events.pop()?, max_trace_depth);
        }
        _ => {}
    }

    let mut operation_limit = MAX_TOOL_BATCH_OPERATION_CHARS;
    let mut field_limit = INITIAL_TOOL_BATCH_FIELD_CHARS;
    let output = loop {
        let encoded = serialize_tool_batch(&events, operation_limit, field_limit)?;
        if encoded.len() <= MAX_TOOL_RESULT_BYTES
            && encoded.chars().count() <= MAX_TOOL_RESULT_CHARS
        {
            break encoded;
        }

        if field_limit > 0 {
            field_limit = field_limit.saturating_sub(field_limit.div_ceil(2));
        } else if operation_limit > 1 {
            operation_limit = operation_limit.saturating_sub(operation_limit.div_ceil(2));
        } else {
            // The fixed envelope itself should fit comfortably under the
            // event bound. Returning None is safer than emitting an invalid
            // event if a future schema change makes that assumption false.
            return None;
        }
    };

    let actor = events
        .first()
        .and_then(WorldEvent::actor)
        .filter(|actor| events.iter().all(|event| event.actor() == Some(*actor)));
    let notification_policy = if events.iter().any(|event| {
        event.tool_notification_policy() == Some(crate::ToolNotificationPolicy::EachAndFinal)
    }) {
        crate::ToolNotificationPolicy::EachAndFinal
    } else {
        crate::ToolNotificationPolicy::Final
    };
    let event = WorldEvent::derived_from(
        parent,
        Utc::now(),
        parent.scope(),
        EventPriority::High,
        WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
            operation: crate::executive::TOOL_BATCH_OPERATION.to_owned(),
            output,
            requires_follow_up: true,
        }),
        max_trace_depth,
    )
    .ok()?
    .with_tool_notification_policy(notification_policy);
    Some(match actor {
        Some(actor) => event.with_actor(actor),
        None => event,
    })
}

fn serialize_tool_batch(
    events: &[WorldEvent],
    operation_limit: usize,
    field_limit: usize,
) -> Option<String> {
    let results = events
        .iter()
        .map(|event| {
            let mut result = serde_json::Map::new();
            match event.kind() {
                WorldEventKind::ToolCompleted(tool) => {
                    result.insert(
                        "operation".to_owned(),
                        serde_json::Value::String(bounded_tool_batch_text(
                            &tool.operation,
                            operation_limit,
                        )),
                    );
                    result.insert(
                        "status".to_owned(),
                        serde_json::Value::String("completed".to_owned()),
                    );
                    result.insert(
                        "output".to_owned(),
                        serde_json::Value::String(bounded_tool_batch_text(
                            &tool.output,
                            field_limit,
                        )),
                    );
                    result.insert("error".to_owned(), serde_json::Value::Null);
                }
                WorldEventKind::ToolFailed(tool) => {
                    result.insert(
                        "operation".to_owned(),
                        serde_json::Value::String(bounded_tool_batch_text(
                            &tool.operation,
                            operation_limit,
                        )),
                    );
                    result.insert(
                        "status".to_owned(),
                        serde_json::Value::String("failed".to_owned()),
                    );
                    result.insert(
                        "output".to_owned(),
                        serde_json::Value::String(String::new()),
                    );
                    let mut error = serde_json::Map::new();
                    error.insert(
                        "category".to_owned(),
                        serde_json::Value::String(bounded_tool_batch_text(
                            &tool.error_category,
                            field_limit,
                        )),
                    );
                    error.insert(
                        "detail".to_owned(),
                        serde_json::Value::String(bounded_tool_batch_text(
                            &tool.detail,
                            field_limit,
                        )),
                    );
                    result.insert("error".to_owned(), serde_json::Value::Object(error));
                }
                _ => return None,
            }
            Some(serde_json::Value::Object(result))
        })
        .collect::<Option<Vec<_>>>()?;
    serde_json::to_string(&serde_json::json!({ "results": results })).ok()
}

fn bounded_tool_batch_text(value: &str, max_chars: usize) -> String {
    bounded_tool_text(value, max_chars, MAX_TOOL_RESULT_BYTES)
}

fn bounded_tool_text(value: &str, max_chars: usize, max_bytes: usize) -> String {
    let mut bounded = String::with_capacity(value.len().min(max_bytes));
    for character in value.chars().take(max_chars) {
        if bounded.len().saturating_add(character.len_utf8()) > max_bytes {
            break;
        }
        bounded.push(character);
    }
    bounded
}

fn bounded_single_tool_follow_up_event(
    parent: &WorldEvent,
    event: WorldEvent,
    max_trace_depth: u8,
) -> Option<WorldEvent> {
    if event.validate(max_trace_depth).is_ok() {
        return Some(event);
    }

    let kind = match event.kind() {
        WorldEventKind::ToolCompleted(tool) => {
            WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                operation: bounded_tool_text(
                    &tool.operation,
                    MAX_TOOL_BATCH_OPERATION_CHARS,
                    MAX_TOOL_OPERATION_BYTES,
                ),
                output: bounded_tool_text(
                    &tool.output,
                    MAX_TOOL_RESULT_CHARS,
                    MAX_TOOL_RESULT_BYTES,
                ),
                requires_follow_up: tool.requires_follow_up,
            })
        }
        WorldEventKind::ToolFailed(tool) => WorldEventKind::ToolFailed(crate::ToolFailedEvent {
            operation: bounded_tool_text(
                &tool.operation,
                MAX_TOOL_BATCH_OPERATION_CHARS,
                MAX_TOOL_OPERATION_BYTES,
            ),
            error_category: bounded_tool_text(
                &tool.error_category,
                MAX_TOOL_BATCH_OPERATION_CHARS,
                MAX_TOOL_ERROR_CATEGORY_BYTES,
            ),
            detail: bounded_tool_text(
                &tool.detail,
                crate::MAX_TOOL_ERROR_DETAIL_CHARS,
                crate::MAX_TOOL_ERROR_DETAIL_BYTES,
            ),
            requires_follow_up: tool.requires_follow_up,
        }),
        _ => return None,
    };
    let actor = event.actor();
    let notification_policy = event.tool_notification_policy();
    let bounded = WorldEvent::derived_from(
        parent,
        event.occurred_at(),
        event.scope(),
        event.priority(),
        kind,
        max_trace_depth,
    )
    .ok()?;
    bounded.validate(max_trace_depth).ok()?;
    let bounded = match notification_policy {
        Some(policy) => bounded.with_tool_notification_policy(policy),
        None => bounded,
    };
    Some(match actor {
        Some(actor) => bounded.with_actor(actor),
        None => bounded,
    })
}

fn tool_event_requires_follow_up(event: &WorldEvent) -> bool {
    match event.kind() {
        WorldEventKind::ToolCompleted(tool) => tool.requires_follow_up,
        WorldEventKind::ToolFailed(tool) => tool.requires_follow_up,
        _ => false,
    }
}

fn message_sent_event(
    parent: &WorldEvent,
    action: &crate::ProposedAction,
    result: &ActionResult,
    max_trace_depth: u8,
) -> Option<WorldEvent> {
    let crate::ActionResult::Executed {
        outcome:
            crate::ActionOutcome::Expression(ExpressionOutcome::Delivered {
                message_id: Some(message_id),
                conversation_id: delivered_conversation_id,
                ..
            }),
        ..
    } = result
    else {
        return None;
    };
    let crate::ProposedAction::Speak(speak) = action else {
        return None;
    };
    let (conversation_id, content) = match speak.target {
        crate::SpeakTarget::Conversation(conversation_id) => {
            if delivered_conversation_id.is_some_and(|delivered| delivered != conversation_id) {
                return None;
            }
            (conversation_id, speak.content.clone())
        }
        // 主动接触说给的是一个人：投递回执里的会话才是落点。
        crate::SpeakTarget::Person(_) => ((*delivered_conversation_id)?, speak.content.clone()),
    };
    let delivered_at = Utc::now();
    WorldEvent::derived_from(
        parent,
        delivered_at,
        EventScope::Conversation { conversation_id },
        EventPriority::High,
        crate::WorldEventKind::MessageSent(crate::MessageSentEvent {
            message_id: *message_id,
            conversation_id,
            timestamp: delivered_at,
            content: Some(content),
        }),
        max_trace_depth,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn planner_context_isolates_executive_records_before_truncation() {
        let (_, runtime) = CognitiveRuntime::new(RuntimeConfig::default()).unwrap();
        let own = direct_message(ConversationId::new(), PersonId::new());
        let other = direct_message(ConversationId::new(), PersonId::new());
        let own_scope = ExecutiveScope::for_event(&own);
        let other_scope = ExecutiveScope::for_event(&other);
        let executive = runtime.executive();
        let expectation = crate::Expectation::new(
            crate::ActionId::new(),
            crate::ExpectedEventPattern::MessageContains("private detail".to_owned()),
            0.8,
            None,
        );
        let decision =
            crate::DecisionRecord::new(own.id(), DecisionDisposition::Silent, Utc::now());
        assert!(
            executive
                .record_decision_for_scope(own_scope.clone(), decision.clone())
                .unwrap()
        );
        // Fill the opposite ends of the two windows with another owner's data.
        for _ in 0..8 {
            assert!(
                executive
                    .register_expectation_for_scope(
                        other_scope.clone(),
                        crate::Expectation::new(
                            crate::ActionId::new(),
                            crate::ExpectedEventPattern::MessageContains(
                                "other private detail".to_owned()
                            ),
                            0.8,
                            None,
                        )
                    )
                    .unwrap()
            );
            assert!(
                executive
                    .record_decision_for_scope(
                        other_scope.clone(),
                        crate::DecisionRecord::new(
                            EventId::new(),
                            DecisionDisposition::Silent,
                            Utc::now(),
                        )
                    )
                    .unwrap()
            );
        }
        assert!(
            executive
                .register_expectation_for_scope(own_scope, expectation.clone())
                .unwrap()
        );
        let global = crate::Expectation::new(
            crate::ActionId::new(),
            crate::ExpectedEventPattern::Custom("global state".to_owned()),
            0.8,
            None,
        );
        assert!(executive.register_expectation(global.clone()).unwrap());

        let input = runtime.planner_input(own);
        assert_eq!(
            input.executive.pending_expectations,
            vec![expectation, global.clone()]
        );
        assert_eq!(input.executive.recent_decisions, vec![decision]);
        let unrelated =
            runtime.planner_input(direct_message(ConversationId::new(), PersonId::new()));
        assert_eq!(
            unrelated.executive.pending_expectations,
            vec![global.clone()]
        );
        assert!(unrelated.executive.recent_decisions.is_empty());
        let global_input = runtime.planner_input(WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::IdleTick,
        ));
        assert_eq!(global_input.executive.pending_expectations, vec![global]);
        assert!(global_input.executive.recent_decisions.is_empty());
    }

    /// **本轮账一轮一取**：`take_turn_transitions()` 交出的正是这一轮产出的迁移，
    /// 取走之后就空了；而跨回合那本尾巴（`recent_transitions()`）继续留着。
    ///
    /// 这是"状态迁移在回合边界上可见"的机制本身——宿主靠它把每轮改了什么记进日志与面板。
    #[test]
    fn turn_transitions_are_drained_once_per_report() {
        let (_handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        runtime.note_diagnostic("第一轮的一行");

        assert_eq!(
            runtime.take_turn_transitions(),
            vec!["第一轮的一行".to_string()],
            "取走的是这一轮的那一行"
        );
        assert!(
            runtime.take_turn_transitions().is_empty(),
            "取走之后本轮就空了——否则同一行会在下一份报告里再出现一次"
        );
        assert!(
            runtime
                .recent_transitions()
                .iter()
                .any(|line| line == "第一轮的一行"),
            "跨回合那本尾巴不受影响"
        );

        runtime.note_diagnostic("第二轮的一行");
        assert_eq!(
            runtime.take_turn_transitions(),
            vec!["第二轮的一行".to_string()]
        );
    }

    /// A round records its tool calls in dispatch order, ahead of any
    /// expectation its later intents resolve.
    ///
    /// The round below fills the whole history window with tool calls and
    /// settles one expectation from its *last* intent. If the observation were
    /// written before the calls instead of after them, it would survive inside
    /// the window and show up here.
    #[tokio::test]
    async fn a_round_records_its_calls_ahead_of_the_expectations_they_settle() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ManyToolCallsModel { conversation_id }),
        )
        .expect("valid runtime");
        let event = direct_message(conversation_id, PersonId::new());
        assert_eq!(
            runtime.register_expectation(
                &event,
                crate::executive::Expectation::new(
                    crate::ActionId::new(),
                    crate::executive::ExpectedEventPattern::EventType(
                        crate::EventType::MessageSent
                    ),
                    0.9,
                    // No deadline: only the observation of the sent message can
                    // settle it, which happens inside the round.
                    None,
                ),
            ),
            Ok(true)
        );
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        runtime
            .process_event_with_planner_and_actions(event, &arbiter, &ImmediateActionPort)
            .await
            .expect("turn runs");

        let memory = runtime
            .cognitive_state()
            .tasks()
            .next()
            .expect("the round left a history");
        assert_eq!(memory.len(), crate::MAX_WORKING_ENTRIES);
        let described: Vec<String> = memory
            .entries()
            .iter()
            .map(|entry| match &entry.payload {
                crate::WorkingEntryPayload::Attempt(attempt) => attempt.tool().to_owned(),
                crate::WorkingEntryPayload::Observation(observation) => observation.describe(),
            })
            .collect();
        // The window is the newest 16 entries: the last calls dispatched, in
        // order, and then the expectation their last intent settled. The
        // observation trails every call because it belongs after them.
        assert_eq!(
            described,
            (5..=19)
                .map(|index| format!("tool.{index}"))
                .chain(std::iter::once(
                    "接下来应当出现 MessageSent 事件：如期发生".to_owned()
                ))
                .collect::<Vec<_>>(),
            "history must read in dispatch order"
        );
    }

    /// Asks for many tools and then sends one message, so the round has a tool
    /// prefix and a non-tool intent whose derived event settles an expectation.
    struct ManyToolCallsModel {
        conversation_id: ConversationId,
    }

    impl crate::ModelBackend for ManyToolCallsModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> crate::ModelBackendFuture<'a> {
            Box::pin(async move {
                let mut intents: Vec<crate::CognitiveIntent> = (0..(crate::MAX_WORKING_ENTRIES
                    + 4))
                    .map(|index| crate::CognitiveIntent::Act {
                        tool_name: format!("tool.{index}"),
                        input: "{}".to_owned(),
                        scope: crate::ActionScope::Conversation(self.conversation_id),
                        notification_policy: crate::ToolNotificationPolicy::Final,
                    })
                    .collect();
                intents.push(crate::CognitiveIntent::reply(
                    self.conversation_id,
                    crate::perception::event::MessageContent::text("先说一句"),
                ));
                Ok(crate::DecisionPlan {
                    disposition: crate::DecisionDisposition::Reply,
                    intents,
                    state_updates: Vec::new(),
                    expectations: Vec::new(),

                    goal: None,
                })
            })
        }
    }

    /// Completes tools and delivers messages, so the round can settle an
    /// expectation about its own message.
    struct ImmediateActionPort;

    impl ActionPort for ImmediateActionPort {
        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                {
                    Ok(crate::PortAnswer::Outcome(ActOutcome::ToolCompleted {
                        operation: tool.tool_name.clone(),
                        output: "ok".to_owned(),
                    }))
                }
            })
        }
        fn execute_expression<'a>(
            &'a self,
            speak: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: None,
                    message_id: Some(crate::MessageId::new()),
                    conversation_id: speak.conversation_id(),
                }))
            })
        }
    }

    /// A plan that declares an expectation gets it registered, and the round
    /// that settles it hands the result to the next round.
    ///
    /// This is the producer end to end: the plan says "I expect this to
    /// happen", Core registers it, the event settles it, and the follow-up
    /// round can see that it did. Nothing else in Core can report this, because
    /// an event that never happens produces nothing to observe.
    #[tokio::test]
    async fn a_declared_expectation_is_registered_and_its_result_reaches_the_next_round() {
        let conversation_id = ConversationId::new();
        let probe = Arc::new(RoundProbe::default());
        let (handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::clone(&probe) as Arc<dyn crate::ModelBackend>),
        )
        .expect("valid runtime");
        assert_eq!(
            handle
                .submit(direct_message(conversation_id, PersonId::new()))
                .await,
            Ok(Admission::Accepted)
        );
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        // The first round calls a tool, which makes the task continue and gives
        // Core a tool outcome to derive an expectation from.
        let first = runtime
            .process_next_with_planner_and_actions(&arbiter, &DeclaredExpectationPort)
            .await
            .expect("first round")
            .expect("first round plans");
        assert!(matches!(first, PlannedProcessingOutcome::Planned { .. }));
        // The follow-up round is where the settled expectation must be visible.
        let second = runtime
            .process_next_with_planner_and_actions(&arbiter, &DeclaredExpectationPort)
            .await
            .expect("follow-up round")
            .expect("follow-up plans");
        let PlannedProcessingOutcome::Planned { .. } = second else {
            panic!("the follow-up round must plan");
        };

        let seen = probe
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(seen.len(), 2, "one record per round");
        assert!(seen[0].is_empty(), "the first round has no history yet");
        let describe = |memory: &crate::PlannerWorkingMemory| -> Vec<String> {
            memory
                .entries()
                .iter()
                .map(|entry| match &entry.payload {
                    crate::WorkingEntryPayload::Attempt(attempt) => {
                        format!("attempt:{}", attempt.tool())
                    }
                    crate::WorkingEntryPayload::Observation(observation) => {
                        format!("observation:{}", observation.describe())
                    }
                })
                .collect()
        };
        let _ = describe;
        // The plan never declared this one: Core derived it from the tool the
        // plan called, and the follow-up round is told whether it held.
        assert!(
            seen[1]
                .iter()
                .any(|line| line.starts_with("attempt:web.search")),
            "the follow-up round sees the call it made: {:?}",
            seen[1]
        );
        assert!(
            seen[1]
                .iter()
                .any(|line| { line.contains("observation:") && line.contains("如期发生") }),
            "the follow-up round is told the prediction held: {:?}",
            seen[1]
        );
    }

    /// A plan-declared expectation is registered and settled by the event it
    /// names, so the round that observes that event can report it.
    #[tokio::test]
    async fn a_plan_declared_expectation_is_registered_and_settled() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DeclaredOnlyModel { conversation_id }),
        )
        .expect("valid runtime");
        let event = direct_message(conversation_id, PersonId::new());
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        runtime
            .process_event_with_planner_and_actions(event, &arbiter, &DeliveringPort)
            .await
            .expect("turn runs");
        // The turn sent a message and declared that it expects the send to
        // happen; the delivery settled it, so nothing is left pending.
        assert!(
            runtime
                .executive()
                .snapshot()
                .pending_expectations
                .is_empty(),
            "the declared expectation must be settled by the event it named"
        );
    }

    /// Declares an expectation about the message it is about to send.
    struct DeclaredOnlyModel {
        conversation_id: ConversationId,
    }

    impl crate::ModelBackend for DeclaredOnlyModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> crate::ModelBackendFuture<'a> {
            Box::pin(async move {
                Ok(DecisionPlan {
                    disposition: crate::DecisionDisposition::Reply,
                    intents: vec![crate::CognitiveIntent::reply(
                        self.conversation_id,
                        crate::perception::event::MessageContent::text("先说一句"),
                    )],
                    state_updates: Vec::new(),
                    expectations: vec![crate::executive::plan::PlanExpectation::ExpectEvent {
                        event_type: crate::EventType::MessageSent,
                        within_secs: 60,
                    }],

                    goal: None,
                })
            })
        }
    }

    /// Delivers messages with an id, which is what produces a `MessageSent`.
    struct DeliveringPort;

    impl ActionPort for DeliveringPort {
        fn execute_expression<'a>(
            &'a self,
            speak: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: None,
                    message_id: Some(crate::MessageId::new()),
                    conversation_id: speak.conversation_id(),
                }))
            })
        }
    }

    /// Records what each round could see of the task history.
    #[derive(Default)]
    struct RoundProbe {
        seen: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl crate::ModelBackend for RoundProbe {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> crate::ModelBackendFuture<'a> {
            Box::pin(async move {
                let seen: Vec<String> = input
                    .working_memory
                    .entries()
                    .iter()
                    .map(|entry| match &entry.payload {
                        crate::WorkingEntryPayload::Attempt(attempt) => {
                            format!("attempt:{}", attempt.tool())
                        }
                        crate::WorkingEntryPayload::Observation(observation) => {
                            format!("observation:{}", observation.describe())
                        }
                    })
                    .collect();
                self.seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(seen);
                let conversation_id = input
                    .event
                    .scope()
                    .conversation_id()
                    .ok_or(crate::ModelBackendError::Unavailable)?;
                if !matches!(
                    input.event.kind(),
                    crate::WorldEventKind::MessageReceived(_)
                ) {
                    // The follow-up round just answers.
                    return Ok(DecisionPlan::silent());
                }
                Ok(DecisionPlan {
                    disposition: crate::DecisionDisposition::Reply,
                    intents: vec![
                        crate::CognitiveIntent::Act {
                            tool_name: "web.search".to_owned(),
                            input: "{}".to_owned(),
                            scope: crate::ActionScope::Conversation(conversation_id),
                            notification_policy: crate::ToolNotificationPolicy::Final,
                        },
                        crate::CognitiveIntent::reply(
                            conversation_id,
                            crate::perception::event::MessageContent::text("先说一句"),
                        ),
                    ],
                    state_updates: Vec::new(),
                    // The plan declares what should follow: the message it is
                    // about to send should go out.
                    expectations: vec![crate::executive::plan::PlanExpectation::ExpectEvent {
                        event_type: crate::EventType::MessageSent,
                        within_secs: 60,
                    }],

                    goal: None,
                })
            })
        }
    }

    /// Completes tools and delivers messages, so a declared expectation about
    /// the message can be settled inside the same round.
    struct DeclaredExpectationPort;

    impl ActionPort for DeclaredExpectationPort {
        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                {
                    Ok(crate::PortAnswer::Outcome(ActOutcome::ToolCompleted {
                        operation: tool.tool_name.clone(),
                        output: "ok".to_owned(),
                    }))
                }
            })
        }
        fn execute_expression<'a>(
            &'a self,
            speak: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: None,
                    message_id: Some(crate::MessageId::new()),
                    conversation_id: speak.conversation_id(),
                }))
            })
        }
    }

    /// A control command is bookkeeping, not cognition: it must never be
    /// reported as work, and it must not hide an event queued behind it.
    #[tokio::test]
    async fn the_quiescence_probe_ignores_control_commands_but_not_events() {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");

        // Queue the erasure command first, then the event, so the probe has to
        // look past the command to find the work. The erasure call blocks until
        // the runtime acknowledges it, so it runs on its own task; the turns
        // below are what let that acknowledgement happen.
        let erasure_handle = handle.clone();
        let erasure = tokio::spawn(async move {
            erasure_handle
                .begin_data_erasure(PersonId::new(), Vec::new())
                .await
        });
        // Give the erasure command the queue first.
        tokio::task::yield_now().await;
        assert_eq!(
            handle
                .submit(direct_message(conversation_id, PersonId::new()))
                .await,
            Ok(Admission::Accepted)
        );
        assert!(
            runtime.has_pending_event(),
            "an event behind a control command is still work"
        );
        assert!(matches!(
            runtime.process_next_with_event().await,
            Some((_, ProcessingOutcome::Observed(_)))
        ));
        assert!(erasure.await.expect("erasure task").is_ok());
        assert!(
            !runtime.has_pending_event(),
            "bookkeeping alone must not be reported as work"
        );
    }

    /// A task that runs out of steps without saying anything counts against her
    /// own effectiveness; a tool that merely reported an error does not.
    #[tokio::test]
    async fn only_her_own_failures_count_toward_self_efficacy() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig {
                task_budget: crate::TaskBudget {
                    max_rounds: 2,
                    ..crate::TaskBudget::default()
                },
                ..RuntimeConfig::default()
            },
            CoreServices::with_model(EndlessToolModel),
        )
        .expect("valid runtime");
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(crate::ActionDescriptor::tool(
            "web.search",
            crate::EffectScope::read(),
            false,
        ));
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let event = direct_message(conversation_id, PersonId::new());
        runtime
            .process_event_with_planner_and_actions(event, &arbiter, &AlwaysCompletingPort)
            .await
            .expect("the turn runs");

        let evidence = runtime.self_efficacy_evidence();
        assert_eq!(
            evidence.unfinished_tasks, 0,
            "a task that has not run out of steps is not evidence against her"
        );

        // Drive it to the end of its budget. It never speaks, so this is a task
        // she did not manage to finish.
        while runtime.has_pending_event() {
            let _ = runtime
                .process_next_with_planner_and_actions(&arbiter, &AlwaysCompletingPort)
                .await;
        }
        assert_eq!(
            runtime.self_efficacy_evidence().unfinished_tasks,
            1,
            "a task that spent its whole budget without saying anything counts"
        );
        // **这里原来还有一句 `assert!(!…is_notable())`——已随那个方法一起删掉。**
        // 它是上面那句的同义反复（`1 < 3`），测不出任何东西；而那个方法本身
        // 生产上一次都没被读到，还把门限写死在 `MIN_UNFINISHED_TASKS_FOR_LIMITATION`
        // 上——真正的判据在 `mind/self_evidence.rs`，读的是**可配置**的
        // `tuning.unfinished_tasks_floor`（默认恰好同值）。两份门限迟早会漂开，
        // 所以留一份可配置的、删掉这份写死的。
    }

    /// A task that says something is finished, even if it also called tools.
    #[tokio::test]
    async fn a_task_that_speaks_does_not_count_as_unfinished() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig {
                task_budget: crate::TaskBudget {
                    max_rounds: 2,
                    ..crate::TaskBudget::default()
                },
                ..RuntimeConfig::default()
            },
            CoreServices::with_model(ToolThenSpeakModel { conversation_id }),
        )
        .expect("valid runtime");
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(crate::ActionDescriptor::tool(
            "web.search",
            crate::EffectScope::read(),
            false,
        ));
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let event = direct_message(conversation_id, PersonId::new());
        runtime
            .process_event_with_planner_and_actions(event, &arbiter, &AlwaysCompletingPort)
            .await
            .expect("the turn runs");
        while runtime.has_pending_event() {
            let _ = runtime
                .process_next_with_planner_and_actions(&arbiter, &AlwaysCompletingPort)
                .await;
        }
        assert_eq!(
            runtime.self_efficacy_evidence().unfinished_tasks,
            0,
            "saying something means the task did its job"
        );
    }

    /// Calls a tool first, then speaks.
    struct ToolThenSpeakModel {
        conversation_id: ConversationId,
    }

    impl ModelBackend for ToolThenSpeakModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                if matches!(
                    input.event.kind(),
                    WorldEventKind::ToolCompleted(tool) if tool.requires_follow_up
                ) {
                    return Ok(DecisionPlan {
                        disposition: DecisionDisposition::Reply,
                        intents: vec![crate::CognitiveIntent::reply(
                            self.conversation_id,
                            MessageContent::text("查到了"),
                        )],
                        state_updates: Vec::new(),
                        expectations: Vec::new(),
                        goal: None,
                    });
                }
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![crate::CognitiveIntent::Act {
                        tool_name: "web.search".to_owned(),
                        input: "{}".to_owned(),
                        scope: crate::ActionScope::Conversation(self.conversation_id),
                        notification_policy: crate::ToolNotificationPolicy::Final,
                    }],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),
                    goal: None,
                })
            })
        }
    }

    /// Keeps asking for a tool and never speaks.
    struct EndlessToolModel;

    impl ModelBackend for EndlessToolModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let conversation_id = input
                    .event
                    .scope()
                    .conversation_id()
                    .ok_or(crate::ModelBackendError::Unavailable)?;
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![crate::CognitiveIntent::Act {
                        tool_name: "web.search".to_owned(),
                        input: "{}".to_owned(),
                        scope: crate::ActionScope::Conversation(conversation_id),
                        notification_policy: crate::ToolNotificationPolicy::Final,
                    }],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),
                    goal: None,
                })
            })
        }
    }

    /// An expectation owned by a conversation outlives the task that formed it,
    /// and its answer waits for the next turn in that conversation.
    ///
    /// This is the case the task-owned design could not express: "I sent it and
    /// I am waiting for a reply" starts mattering exactly when the task ends.
    #[tokio::test]
    async fn a_conversation_owned_expectation_survives_its_task_and_reports_back() {
        let conversation_id = ConversationId::new();
        let other_conversation = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(PlainReporterModel {
                conversation_id,
                declared: std::sync::atomic::AtomicBool::new(false),
            }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_execution_timer(ExecutionTimer::Declared),
        );

        // The turn declares that it will wait for a reply, and then ends. The
        // declaration is registered after this turn's own event was observed,
        // so it cannot be satisfied by the message that formed it.
        let event = direct_message(conversation_id, PersonId::new());
        let outcome = runtime
            .process_event_with_planner_and_actions(event.clone(), &arbiter, &QuietPort)
            .await
            .expect("the turn runs");
        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));

        // The task is over, and the expectation is still waiting — the whole
        // point of owning it by conversation.
        assert_eq!(
            runtime.executive().snapshot().pending_expectations.len(),
            1,
            "a conversation-owned expectation must not die with its task"
        );

        // An event in another conversation is not what it is waiting for.
        let other = direct_message(other_conversation, PersonId::new());
        runtime
            .process_event_with_planner_and_actions(other, &arbiter, &QuietPort)
            .await
            .expect("the other turn runs");
        assert_eq!(
            runtime.executive().snapshot().pending_expectations.len(),
            1,
            "another conversation's event must not settle it"
        );

        // The event it was actually waiting for does settle it, and the outcome
        // waits for the next turn in that conversation.
        let arrived = direct_message(conversation_id, PersonId::new());
        runtime
            .process_event_with_planner_and_actions(arrived.clone(), &arbiter, &QuietPort)
            .await
            .expect("the awaited turn runs");
        assert!(
            runtime
                .executive()
                .snapshot()
                .pending_expectations
                .is_empty(),
            "the awaited event settles it"
        );
        let notes = runtime.expectation_notes_for(&arrived);
        assert_eq!(notes.len(), 1, "the outcome must be waiting: {notes:?}");
        assert!(
            notes[0].describe().contains("如期发生"),
            "and it says what happened: {}",
            notes[0].describe()
        );

        // The next turn in this conversation can see it.
        let next = direct_message(conversation_id, PersonId::new());
        let input = runtime.planner_input(next);
        assert_eq!(input.expectation_notes.len(), 1);
    }

    /// A conversation-owned expectation that is never answered expires on the
    /// clock, and that outcome is reported too.
    #[tokio::test]
    async fn an_unanswered_conversation_expectation_is_reported_as_missing() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(PlainReporterModel {
                conversation_id,
                declared: std::sync::atomic::AtomicBool::new(false),
            }),
        )
        .expect("valid runtime");
        let event = direct_message(conversation_id, PersonId::new());
        assert_eq!(
            runtime.register_conversation_expectation(
                &event,
                crate::executive::Expectation::new(
                    crate::ActionId::new(),
                    crate::executive::ExpectedEventPattern::EventType(
                        crate::EventType::MessageReceived
                    ),
                    0.9,
                    // Already due: nothing will ever arrive in time.
                    Some(Utc::now() - chrono::Duration::seconds(1)),
                ),
            ),
            Ok(true)
        );
        // Any event passing through notices the deadline — including one from
        // an unrelated subject, because a deadline is about time, not about who
        // the event is about.
        let unrelated = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            crate::WorldEventKind::IdleTick,
        );
        runtime.process_event(unrelated);
        let notes = runtime.expectation_notes_for(&event);
        assert_eq!(
            notes.len(),
            1,
            "the missed expectation must be filed: {notes:?}"
        );
        assert!(
            notes[0].describe().contains("没有发生"),
            "and it must say it did not happen: {}",
            notes[0].describe()
        );
    }

    /// Fails every tool, so the round's ceiling is narrowed afterwards.
    struct FailingToolPort;

    impl ActionPort for FailingToolPort {
        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                {
                    Ok(crate::PortAnswer::Outcome(ActOutcome::ToolFailed {
                        operation: tool.tool_name.clone(),
                        error_category: "network".to_owned(),
                        detail: "timeout".to_owned(),
                    }))
                }
            })
        }
    }

    /// Answers whichever conversation it was addressed in, and declares that it
    /// will wait for a reply.
    struct PlainReporterModel {
        conversation_id: ConversationId,
        /// Declares once, the way a task states its purpose once.
        declared: std::sync::atomic::AtomicBool,
    }

    impl ModelBackend for PlainReporterModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let conversation_id = input
                    .event
                    .scope()
                    .conversation_id()
                    .ok_or(crate::ModelBackendError::Unavailable)?;
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![crate::CognitiveIntent::reply(
                        conversation_id,
                        MessageContent::text("好"),
                    )],
                    state_updates: Vec::new(),
                    // Declares once, in the conversation under test, so the
                    // test can count what is pending.
                    expectations: if conversation_id == self.conversation_id
                        && !self
                            .declared
                            .swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        vec![crate::PlanExpectation::ExpectEvent {
                            event_type: crate::EventType::MessageReceived,
                            within_secs: 3_600,
                        }]
                    } else {
                        Vec::new()
                    },
                    goal: None,
                })
            })
        }
    }

    /// Refuses every action; the tests above only care about expectations.
    struct QuietPort;

    impl ActionPort for QuietPort {
        fn execute_expression<'a>(
            &'a self,
            action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            let _ = action;
            Box::pin(async { Err(crate::ActionPortError::new("unsupported", false)) })
        }

        fn execute_act<'a>(&'a self, action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            let _ = action;
            Box::pin(async { Err(crate::ActionPortError::new("unsupported", false)) })
        }
    }

    /// A plan that both calls a tool and sends a message records the call before
    /// the expectation its own message settles.
    ///
    /// The message's derived event is observed *inside* the dispatch loop, so an
    /// implementation that records a round's attempts only at the end would file
    /// the observation ahead of the call that caused it.
    #[tokio::test]
    async fn a_mixed_round_records_the_call_before_the_expectation_it_settles() {
        let conversation_id = ConversationId::new();
        let probe = Arc::new(OrderProbe::default());
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::clone(&probe) as Arc<dyn ModelBackend>),
        )
        .expect("valid runtime");
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(crate::ActionDescriptor::tool(
            "web.search",
            crate::EffectScope::read(),
            false,
        ));
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let event = direct_message(conversation_id, PersonId::new());
        // Bound to this task, so its result lands in this task's history.
        assert_eq!(
            runtime.register_expectation(
                &event,
                crate::executive::Expectation::new(
                    crate::ActionId::new(),
                    crate::executive::ExpectedEventPattern::EventType(
                        crate::EventType::MessageSent
                    ),
                    0.9,
                    Some(Utc::now() + chrono::Duration::hours(1)),
                ),
            ),
            Ok(true)
        );
        let _ = runtime
            .process_event_with_planner_and_actions(event, &arbiter, &AlwaysCompletingPort)
            .await
            .expect("the round runs");
        // The follow-up round is where the recorded history is visible.
        let _ = runtime
            .process_next_with_planner_and_actions(&arbiter, &AlwaysCompletingPort)
            .await
            .expect("a follow-up round is due")
            .expect("the round plans");

        let seen = probe
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(seen.len(), 2, "one record per round: {seen:?}");
        let history = &seen[1];
        // The tool call, then the expectation its own sibling message settled,
        // then the tool-outcome expectation this round's own event settled.
        assert_eq!(
            history.len(),
            3,
            "the call and both settled expectations: {history:?}"
        );
        assert!(
            history[0].starts_with("attempt:web.search"),
            "the call came first: {history:?}"
        );
        assert!(
            history[1].contains("MessageSent"),
            "the expectation the call's own round settled follows it: {history:?}"
        );
        assert!(
            history[2].contains("web.search") && history[2].contains("如期发生"),
            "the tool-outcome expectation settles when its result is observed: {history:?}"
        );
    }

    /// Records the shape of each round's history.
    #[derive(Default)]
    struct OrderProbe {
        seen: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl ModelBackend for OrderProbe {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let history: Vec<String> = input
                    .working_memory
                    .entries()
                    .iter()
                    .map(|entry| match &entry.payload {
                        crate::WorkingEntryPayload::Attempt(attempt) => {
                            format!("attempt:{}", attempt.tool())
                        }
                        crate::WorkingEntryPayload::Observation(observation) => {
                            format!("observation:{}", observation.describe())
                        }
                    })
                    .collect();
                self.seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(history);
                let conversation_id = input
                    .event
                    .scope()
                    .conversation_id()
                    .ok_or(crate::ModelBackendError::Unavailable)?;
                if !matches!(
                    input.event.kind(),
                    crate::WorldEventKind::MessageReceived(_)
                ) {
                    return Ok(DecisionPlan::silent());
                }
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![
                        crate::CognitiveIntent::Act {
                            tool_name: "web.search".to_owned(),
                            input: "{}".to_owned(),
                            scope: crate::ActionScope::Conversation(conversation_id),
                            notification_policy: crate::ToolNotificationPolicy::Final,
                        },
                        crate::CognitiveIntent::reply(
                            conversation_id,
                            MessageContent::text("先说一句"),
                        ),
                    ],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),
                    goal: None,
                })
            })
        }
    }

    /// One failing step narrows the *next* round, and the whole round keeps one
    /// ceiling so a plan's sibling intents are judged together.
    #[tokio::test]
    async fn a_failed_step_narrows_the_rounds_that_follow() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(AlwaysAnotherToolModel { conversation_id }),
        )
        .expect("valid runtime");
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(crate::ActionDescriptor::tool(
            "web.search",
            crate::EffectScope::read(),
            false,
        ));
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let event = direct_message(conversation_id, PersonId::new());
        assert_eq!(
            runtime.effect_ceiling_for(event.trace().root_event_id()),
            crate::EffectScope::outward(),
            "nothing has gone wrong yet"
        );
        // A step fails, and the rounds after it are judged more carefully.
        let _ = runtime
            .process_event_with_planner_and_actions(event.clone(), &arbiter, &FailingToolPort)
            .await
            .expect("the round runs");
        assert_eq!(
            runtime.effect_ceiling_for(event.trace().root_event_id()),
            crate::EffectScope::own_state(),
            "a failed step narrows the task for the rounds that follow"
        );
    }

    /// The goal a task states reaches every later round, and a call that keeps
    /// failing is surfaced as going in circles.
    #[tokio::test]
    async fn the_goal_and_a_stuck_notice_reach_the_follow_up_rounds() {
        let conversation_id = ConversationId::new();
        let probe = Arc::new(TaskShapeProbe::default());
        let (handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig {
                task_budget: crate::TaskBudget {
                    max_rounds: 5,
                    ..crate::TaskBudget::default()
                },
                ..RuntimeConfig::default()
            },
            CoreServices::new(Arc::clone(&probe) as Arc<dyn ModelBackend>),
        )
        .expect("valid runtime");
        assert_eq!(
            handle
                .submit(direct_message(conversation_id, PersonId::new()))
                .await,
            Ok(Admission::Accepted)
        );
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(crate::ActionDescriptor::tool(
            "web.search",
            crate::EffectScope::read(),
            false,
        ));
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );

        while let Some(round) = runtime
            .process_next_with_planner_and_actions(&arbiter, &AlwaysFailingPort)
            .await
        {
            let outcome = round.expect("each round plans");
            let PlannedProcessingOutcome::Planned { actions, .. } = outcome else {
                break;
            };
            if actions.is_empty() {
                break;
            }
        }

        let seen = probe
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The first round is the one that states the goal, so it cannot read it
        // back; every round after it must.
        assert_eq!(
            seen[0].goal, None,
            "the forming round states the goal, it does not read it"
        );
        assert!(
            seen[1..]
                .iter()
                .all(|round| round.goal.as_deref() == Some("查清楚这件事")),
            "every later round must know what the task is for: {seen:?}"
        );
        // A task cannot be stuck before it has tried anything.
        assert!(
            !seen[0].stuck,
            "a task cannot be stuck before it has tried anything"
        );
        assert!(
            seen.iter().any(|round| round.stuck),
            "three identical failures must be surfaced: {seen:?}"
        );
    }

    /// Records the goal and stuck state each round could see.
    #[derive(Default)]
    struct TaskShapeProbe {
        seen: std::sync::Mutex<Vec<RoundShape>>,
    }

    #[derive(Debug)]
    struct RoundShape {
        goal: Option<String>,
        stuck: bool,
    }

    impl ModelBackend for TaskShapeProbe {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let stuck = input
                    .working_memory
                    .observations()
                    .any(|observation| observation.describe().contains("连续失败"));
                self.seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(RoundShape {
                        goal: input.working_memory.goal().map(str::to_owned),
                        stuck,
                    });
                let conversation_id = input
                    .event
                    .scope()
                    .conversation_id()
                    .ok_or(crate::ModelBackendError::Unavailable)?;
                Ok(DecisionPlan {
                    disposition: crate::DecisionDisposition::Reply,
                    intents: vec![crate::CognitiveIntent::Act {
                        tool_name: "web.search".to_owned(),
                        input: "{}".to_owned(),
                        scope: crate::ActionScope::Conversation(conversation_id),
                        notification_policy: crate::ToolNotificationPolicy::Final,
                    }],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),
                    goal: Some(
                        crate::executive::plan::PlanGoal::new("查清楚这件事").expect("valid goal"),
                    ),
                })
            })
        }
    }

    /// **普通事件不会创建 durable Goal，哪怕这一轮的计划里明确写了一个目的。**
    ///
    /// 这是"Goal 提供长期方向、不由普通事件反复生成"的落点。两侧一起断言，才
    /// 排除"压根没提 goal"这种巧合：
    ///
    /// - 计划里那个 `goal` **确实**进了这一趟任务的记忆（探针在后续轮次里看得到它）；
    /// - 但 durable 目标账本**一次写入都没有**（`created_owners` 为空）。
    ///
    /// 这条测试钉住的是另一条边界：普通回合即使有任务级目的，也不会隐式创建
    /// durable Goal；只有 planner 明确发出 `goal.start`，才会进入下面的状态写入通道。
    /// 目标生产入口现在由 QQ 宿主的 native planner 提供，CLI `/todo` 仍然只创建
    /// `CreateOpenLoop`。两条测试合起来覆盖"普通回合不误建"与"显式目标真的落库"。
    #[tokio::test]
    async fn an_ordinary_turn_never_creates_a_durable_goal() {
        let conversation_id = ConversationId::new();
        let probe = Arc::new(TaskShapeProbe::default());
        let goals = Arc::new(TestGoalStore::default());
        let (handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig {
                task_budget: crate::TaskBudget {
                    max_rounds: 3,
                    ..crate::TaskBudget::default()
                },
                ..RuntimeConfig::default()
            },
            CoreServices::new(Arc::clone(&probe) as Arc<dyn ModelBackend>)
                .with_goals(Arc::clone(&goals) as Arc<dyn crate::GoalStore>),
        )
        .expect("valid runtime");
        assert_eq!(
            handle
                .submit(direct_message(conversation_id, PersonId::new()))
                .await,
            Ok(Admission::Accepted)
        );
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(crate::ActionDescriptor::tool(
            "web.search",
            crate::EffectScope::read(),
            false,
        ));
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );

        while let Some(round) = runtime
            .process_next_with_planner_and_actions(&arbiter, &AlwaysFailingPort)
            .await
        {
            let Ok(PlannedProcessingOutcome::Planned { actions, .. }) = round else {
                break;
            };
            if actions.is_empty() {
                break;
            }
        }

        // ① 计划里的目的确实成了这一趟任务的目的。
        let probe_seen = probe.seen.lock().expect("probe lock");
        assert!(
            probe_seen
                .iter()
                .any(|round| round.goal.as_deref() == Some("查清楚这件事")),
            "任务级目的该进任务工作记忆，探针却没见过它"
        );
        drop(probe_seen);
        // ② 长期目标账本一次都没被写过。
        assert!(
            goals.created_owners.lock().expect("goal lock").is_empty(),
            "普通事件不该创建 durable Goal"
        );
    }

    /// 一条**真的带着 `StartGoal`** 的计划：目标与它的跟踪交代一起落库。
    struct GoalStartingModel {
        owner: Owner,
    }

    impl ModelBackend for GoalStartingModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let draft =
                    crate::GoalDraft::new(self.owner, crate::GoalKind::Project, "把海报画完")
                        .map_err(|error| crate::ModelBackendError::InvalidPlan {
                            reason: error.to_string(),
                        })?;
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Silent,
                    intents: Vec::new(),
                    state_updates: vec![StateUpdateProposal::StartGoal { draft }],
                    expectations: Vec::new(),
                    goal: None,
                })
            })
        }
    }

    /// **目标那条通道是通的：凡是有计划带着 `StartGoal`，两张账本都会写。**
    ///
    /// 与上面那条配对。QQ 宿主的 native planner 现在可以生产 `StartGoal`；这一条
    /// 钉住它会一路走到 `GoalStore` 与 `OpenLoopStore`，并派生出那条 `goal:<id>`
    /// 去重键的跟踪交代。缺了这一面，planner 的工具调用就只是表面接线。
    ///
    /// 归属取**这一轮自己的作用域**（会话）：`StateWriteScope` 只放行落在本轮作用域上
    /// 的提案。将来接生产者时这条约束同样适用，不是测试的将就。
    #[tokio::test]
    async fn a_plan_that_starts_a_goal_persists_the_goal_and_its_tracking_open_loop() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let owner = Owner::Conversation(conversation_id);
        let goals = Arc::new(TestGoalStore::default());
        let open_loops = Arc::new(TestOpenLoopStore::default());
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(GoalStartingModel { owner }))
                .with_goals(Arc::clone(&goals) as Arc<dyn crate::GoalStore>)
                .with_open_loops(Arc::clone(&open_loops) as Arc<dyn crate::OpenLoopStore>),
        )
        .expect("valid runtime");

        let outcome = runtime
            .process_event_with_planner(direct_message(conversation_id, person_id))
            .await
            .expect("a plan carrying StartGoal must be applied, not rejected");
        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));

        // ① 目标落库，且落在这一轮的作用域上。
        assert_eq!(
            goals.created_owners.lock().expect("goal lock").as_slice(),
            &[owner],
            "计划说要起的目标必须写进 durable 账本"
        );
        let listed = goals.created.lock().expect("goal lock").clone();
        let goal_id = listed.first().expect("启了目标之后账本里该有一条").id();
        // ② v2 的 `goal → open_loop`：跟踪条同批派生，去重键是 `goal:<id>`。
        let created = open_loops
            .created_dedupe_keys
            .lock()
            .expect("open loop lock")
            .clone();
        assert_eq!(
            created,
            vec![Some(format!("goal:{goal_id}"))],
            "目标是落库了，但它那条跟踪交代没有按 `goal:<id>` 派生出来"
        );
    }

    /// Fails every tool call, so the task keeps repeating one failing call.
    struct AlwaysFailingPort;

    impl ActionPort for AlwaysFailingPort {
        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                {
                    Ok(crate::PortAnswer::Outcome(ActOutcome::ToolFailed {
                        operation: tool.tool_name.clone(),
                        error_category: "network".to_owned(),
                        detail: "timeout".to_owned(),
                    }))
                }
            })
        }
    }

    /// A task stops taking steps once it has used its rounds.
    ///
    /// Before this, the only bound on the reply path was the trace depth Core
    /// happened to default to, and the operator's `tools.max_rounds` reached
    /// only the legacy host loop — so the configured number and the effective
    /// one were different values in different units.
    #[tokio::test]
    async fn a_task_stops_at_its_round_budget() {
        let conversation_id = ConversationId::new();
        let rounds = 3;
        let (handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig {
                task_budget: crate::TaskBudget {
                    max_rounds: rounds,
                    ..crate::TaskBudget::default()
                },
                ..RuntimeConfig::default()
            },
            CoreServices::with_model(AlwaysAnotherToolModel { conversation_id }),
        )
        .expect("valid runtime");
        assert_eq!(
            handle
                .submit(direct_message(conversation_id, PersonId::new()))
                .await,
            Ok(Admission::Accepted)
        );
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(crate::ActionDescriptor::tool(
            "web.search",
            crate::EffectScope::read(),
            false,
        ));
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );

        // Every round asks for another tool, so only the budget can stop it.
        for round in 1..=rounds {
            let outcome = runtime
                .process_next_with_planner_and_actions(&arbiter, &AlwaysCompletingPort)
                .await
                .expect("a round is due")
                .expect("the round plans");
            assert!(
                matches!(
                    &outcome,
                    PlannedProcessingOutcome::Planned { actions, .. }
                        if matches!(
                            actions.as_slice(),
                            [ActionResult::Executed {
                                outcome: ActionOutcome::Act(ActOutcome::ToolCompleted { .. }),
                                ..
                            }]
                        )
                ),
                "round {round} should still run and call its tool: {outcome:?}"
            );
        }

        // The next turn is observed into state instead of planned.
        let exhausted = runtime
            .process_next_with_planner_and_actions(&arbiter, &AlwaysCompletingPort)
            .await
            .expect("the follow-up event still arrives")
            .expect("an exhausted task settles instead of failing");
        assert!(
            matches!(
                &exhausted,
                PlannedProcessingOutcome::Planned { plan, actions, .. }
                    if actions.is_empty() && plan.intents.is_empty()
            ),
            "a task past its budget must settle silently, not plan again: {exhausted:?}"
        );
    }

    /// Asks for one more tool every single round.
    struct AlwaysAnotherToolModel {
        conversation_id: ConversationId,
    }

    impl ModelBackend for AlwaysAnotherToolModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![crate::CognitiveIntent::Act {
                        tool_name: "web.search".to_owned(),
                        input: "{}".to_owned(),
                        scope: crate::ActionScope::Conversation(self.conversation_id),
                        notification_policy: crate::ToolNotificationPolicy::Final,
                    }],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),

                    goal: None,
                })
            })
        }
    }

    /// Completes every tool and delivers every message, so a task can both take
    /// tool steps and end by saying something.
    struct AlwaysCompletingPort;

    impl ActionPort for AlwaysCompletingPort {
        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                {
                    Ok(crate::PortAnswer::Outcome(ActOutcome::ToolCompleted {
                        operation: tool.tool_name.clone(),
                        output: "ok".to_owned(),
                    }))
                }
            })
        }
        fn execute_expression<'a>(
            &'a self,
            speak: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: None,
                    message_id: Some(crate::MessageId::new()),
                    conversation_id: speak.conversation_id(),
                }))
            })
        }
    }

    /// Reading material from outside this conversation narrows what a task may
    /// still do on the strength of it.
    ///
    /// The result of `web.fetch` may contain text somebody else wrote, so after
    /// it a task may still read (`web.fetch`) but must not speak as her
    /// (`group.send`). A tool whose result cannot carry foreign text does not
    /// narrow anything.
    #[tokio::test]
    async fn a_task_that_read_foreign_text_may_no_longer_act_outward() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ReadThenSpeakModel { conversation_id }),
        )
        .expect("valid runtime");
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.extend([
            crate::ActionDescriptor::tool("web.fetch", crate::EffectScope::read(), true),
            crate::ActionDescriptor::tool("group.send", crate::EffectScope::outward(), false),
        ]);
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let event = direct_message(conversation_id, PersonId::new());
        let first = runtime
            .process_event_with_planner_and_actions(event, &arbiter, &ToolAndMessagePort)
            .await
            .expect("first turn runs");
        assert!(
            matches!(
                &first,
                PlannedProcessingOutcome::Planned { actions, .. }
                    if matches!(
                        actions.as_slice(),
                        [ActionResult::Executed {
                            outcome: ActionOutcome::Act(ActOutcome::ToolCompleted { .. }),
                            ..
                        }]
                    )
            ),
            "the read must go through: {first:?}"
        );

        // The follow-up turn, now that the task has read outside material.
        let second = runtime
            .process_next_with_planner_and_actions(&arbiter, &ToolAndMessagePort)
            .await
            .expect("follow-up turn exists")
            .expect("follow-up turn plans");
        let PlannedProcessingOutcome::Planned { actions, .. } = second else {
            panic!("the follow-up turn must plan");
        };
        assert!(
            matches!(
                actions.as_slice(),
                [ActionResult::Rejected(ActionRejection::Unauthorized { reason, .. })]
                    if reason.contains("beyond this task's ceiling")
            ),
            "speaking outward after reading outside material must be refused: {actions:?}"
        );
    }

    /// Reads an outside source, then tries to speak outward on the next turn.
    struct ReadThenSpeakModel {
        conversation_id: ConversationId,
    }

    impl ModelBackend for ReadThenSpeakModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let follow_up = matches!(
                    input.event.kind(),
                    WorldEventKind::ToolCompleted(tool) if tool.requires_follow_up
                );
                let tool_name = if follow_up { "group.send" } else { "web.fetch" };
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![crate::CognitiveIntent::Act {
                        tool_name: tool_name.to_owned(),
                        input: "{}".to_owned(),
                        scope: crate::ActionScope::Conversation(self.conversation_id),
                        notification_policy: crate::ToolNotificationPolicy::Final,
                    }],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),

                    goal: None,
                })
            })
        }
    }

    /// Completes tools so the first turn produces a follow-up.
    struct ToolAndMessagePort;

    /// §6.1 的另一半：同一个"读过外人文字"的任务，**下一轮仍然必须能回答**
    /// 正在跟她说话的人。
    ///
    /// 这条以前隐式成立（档位恰好只检查 `UseTool`）。现在它靠分类点给表达的
    /// 那条**有名字的**豁免，所以这条测试端到端跑一遍，而且把两件事放进**同一
    /// 轮**：她先回一句话，再试图对外写一次。回复必须送达，对外写必须被档位
    /// 挡下——两件事同时成立，才证明"豁免是给表达的"，而不是"档位根本没生效"。
    #[tokio::test]
    async fn a_task_that_read_foreign_text_may_still_reply() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ReadThenReplyModel { conversation_id }),
        )
        .expect("valid runtime");
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.extend([
            crate::ActionDescriptor::tool("web.fetch", crate::EffectScope::read(), true),
            crate::ActionDescriptor::tool("group.send", crate::EffectScope::outward(), false),
        ]);
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let first = runtime
            .process_event_with_planner_and_actions(
                direct_message(conversation_id, PersonId::new()),
                &arbiter,
                &ToolAndReplyPort,
            )
            .await
            .expect("first turn runs");
        assert!(
            matches!(
                &first,
                PlannedProcessingOutcome::Planned { actions, .. }
                    if matches!(
                        actions.as_slice(),
                        [ActionResult::Executed {
                            outcome: ActionOutcome::Act(ActOutcome::ToolCompleted { .. }),
                            ..
                        }]
                    )
            ),
            "the read must go through: {first:?}"
        );

        // 读过外人文字的下一轮：一句回复 + 一次对外写。
        let second = runtime
            .process_next_with_planner_and_actions(&arbiter, &ToolAndReplyPort)
            .await
            .expect("follow-up turn exists")
            .expect("follow-up turn plans");
        let PlannedProcessingOutcome::Planned { actions, .. } = second else {
            panic!("the follow-up turn must plan");
        };
        assert!(
            matches!(
                actions.as_slice(),
                [
                    ActionResult::Executed {
                        outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                        ..
                    },
                    ActionResult::Rejected(ActionRejection::Unauthorized { reason, .. }),
                ] if reason.contains("beyond this task's ceiling")
            ),
            "回复必须发得出去，同一轮的对外写必须被档位挡住: {actions:?}"
        );
    }

    /// Reads an outside source, then — on the follow-up turn it earns — answers
    /// the person talking to her **and** tries one outward write.
    struct ReadThenReplyModel {
        conversation_id: ConversationId,
    }

    impl ModelBackend for ReadThenReplyModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let follow_up = matches!(
                    input.event.kind(),
                    WorldEventKind::ToolCompleted(tool) if tool.requires_follow_up
                );
                let intents = if follow_up {
                    vec![
                        crate::CognitiveIntent::reply(
                            self.conversation_id,
                            crate::MessageContent::text("我在"),
                        ),
                        crate::CognitiveIntent::Act {
                            tool_name: "group.send".to_owned(),
                            input: "{}".to_owned(),
                            scope: crate::ActionScope::Conversation(self.conversation_id),
                            notification_policy: crate::ToolNotificationPolicy::Final,
                        },
                    ]
                } else {
                    vec![crate::CognitiveIntent::Act {
                        tool_name: "web.fetch".to_owned(),
                        input: "{}".to_owned(),
                        scope: crate::ActionScope::Conversation(self.conversation_id),
                        notification_policy: crate::ToolNotificationPolicy::Final,
                    }]
                };
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents,
                    state_updates: Vec::new(),
                    expectations: Vec::new(),

                    goal: None,
                })
            })
        }
    }

    /// Completes tools, and delivers messages the way a real host does.
    struct ToolAndReplyPort;

    impl ActionPort for ToolAndReplyPort {
        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                {
                    Ok(crate::PortAnswer::Outcome(ActOutcome::ToolCompleted {
                        operation: tool.tool_name.clone(),
                        output: "someone else wrote this".to_owned(),
                    }))
                }
            })
        }
        fn execute_expression<'a>(
            &'a self,
            speak: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: None,
                    message_id: Some(crate::MessageId::new()),
                    conversation_id: speak.conversation_id(),
                }))
            })
        }
    }

    impl ActionPort for ToolAndMessagePort {
        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                {
                    Ok(crate::PortAnswer::Outcome(ActOutcome::ToolCompleted {
                        operation: tool.tool_name.clone(),
                        output: "someone else wrote this".to_owned(),
                    }))
                }
            })
        }
    }

    /// Capabilities for a test environment that exposes the fixture tools.
    ///
    /// Core refuses a tool the host never declared, so a test exercising the
    /// tool path has to say what the environment exposes — exactly as a real
    /// host does.
    fn all_capabilities() -> EnvironmentCapabilities {
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.extend([
            crate::ActionDescriptor::tool("web.search", crate::EffectScope::outward(), false),
            crate::ActionDescriptor::tool("calculator", crate::EffectScope::outward(), false),
            crate::ActionDescriptor::tool("weather.current", crate::EffectScope::outward(), false),
            crate::ActionDescriptor::tool("background.task", crate::EffectScope::outward(), false),
            crate::ActionDescriptor::tool("step.one", crate::EffectScope::outward(), false),
            crate::ActionDescriptor::tool("step.two", crate::EffectScope::outward(), false),
            crate::ActionDescriptor::tool("time.now", crate::EffectScope::outward(), false),
        ]);
        capabilities
    }

    use super::{
        Admission, CognitiveRuntime, DataErasureError, MAX_DATA_ERASURE_CONVERSATIONS,
        MAX_GOALS_PER_CONTEXT_OWNER, PlannedProcessingOutcome, ProcessingOutcome, RuntimeConfig,
        RuntimeConfigError, RuntimeStage, SubmitError, action_dispatch_timeout_for_elapsed,
        aggregate_tool_follow_up_events, apply_event_action_idempotency,
        apply_planned_action_idempotency, bounded_conversation_ids,
        duplicate_action_already_succeeded, message_sent_event, tool_follow_up_event,
        validate_intent_targets,
    };
    use crate::executive::arbiter::{
        ActOutcome, ActionArbiter, ActionArbiterConfig, ActionOutcome, ActionPort, ActionReceipt,
        ActionRejection, ActionResult, EnvironmentCapabilities, ExecutionTimer, ExpressionOutcome,
        PortAnswer,
    };
    use crate::executive::plan::{
        AffectState, DecisionDisposition, DecisionPlan, InteractionCues, Planner, PlannerError,
        PlannerInput, RelationState, StateUpdateProposal,
    };
    use crate::identity::{
        ConversationId, ConversationKind, EventId, GoalId, MemoryId, MessageId, OpenLoopId, Owner,
        PersonId,
    };
    use crate::memory::{
        CONTEXT_DIRECT_TAG, CONTEXT_GROUP_TAG, Memory, MemoryDraft, MemoryKind, MemoryQuery,
        MemoryScope, format_memory_for_recall, speaker_tag,
    };
    use crate::mind::{
        MindInfluenceMode, MindSnapshot, MindSnapshotFuture, MindSnapshotProvider,
        MindSnapshotRequest, SelfModel, SelfModelSnapshot,
    };
    use crate::model::{
        CognitiveCapabilitySnapshot, CognitiveModelStack, CognitiveTier, IntrinsicModelVersion,
        ModelBackend, ModelBackendFuture, ModelFallbackPolicy, ModelHealth,
    };
    use crate::motivation::goal::{Goal, GoalDraft, GoalKind};
    use crate::motivation::open_loop::{OpenLoop, OpenLoopDraft, OpenLoopKind, OpenLoopStatus};
    use crate::perception::event::{
        EventPriority, EventScope, EventValidationError, GoalUpdatedEvent,
        InteractionCuesObservedEvent, MessageContent, MessageInterpretedEvent,
        MessageReceivedEvent, WorldEvent, WorldEventKind,
    };
    use crate::perception::interpretation::{
        InterpretationEvidence, InterpretationTarget, InterpretedMessage, SpeechAct,
    };
    use crate::platform::ports::{
        AffectStore, AffectStoreFuture, CoreServices, GoalStore, GoalStoreFuture, MemoryStore,
        MemoryStoreFuture, OpenLoopStore, OpenLoopStoreFuture, RelationStore, RelationStoreError,
        RelationStoreFuture,
    };
    use crate::{DecisionActionKind, ExecutiveScope, ToolNotificationPolicy};
    use chrono::Utc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct StaticMindProvider {
        snapshot: MindSnapshot,
    }

    impl MindSnapshotProvider for StaticMindProvider {
        fn snapshot<'a>(&'a self, _request: &'a MindSnapshotRequest) -> MindSnapshotFuture<'a> {
            let snapshot = self.snapshot.clone();
            Box::pin(async move { Ok(snapshot) })
        }
    }

    struct SlowMindProvider;

    impl MindSnapshotProvider for SlowMindProvider {
        fn snapshot<'a>(&'a self, _request: &'a MindSnapshotRequest) -> MindSnapshotFuture<'a> {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                Ok(MindSnapshot::empty())
            })
        }
    }

    fn event(priority: EventPriority) -> WorldEvent {
        WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            priority,
            WorldEventKind::IdleTick,
        )
    }

    fn direct_message(conversation_id: ConversationId, sender: PersonId) -> WorldEvent {
        message(conversation_id, sender, ConversationKind::Direct)
    }

    fn group_message(conversation_id: ConversationId, sender: PersonId) -> WorldEvent {
        message(conversation_id, sender, ConversationKind::Group)
    }

    fn message(
        conversation_id: ConversationId,
        sender: PersonId,
        conversation_kind: ConversationKind,
    ) -> WorldEvent {
        WorldEvent::message_received(
            EventPriority::High,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id,
                sender,
                content: MessageContent::text("hello"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: true,
                visible_reply_allowed: true,
            },
        )
    }

    fn due_event(conversation_id: ConversationId, open_loop_id: OpenLoopId) -> WorldEvent {
        WorldEvent::new(
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::ProspectiveMemoryDue(crate::ProspectiveMemoryEvent { open_loop_id }),
        )
    }

    struct FakeModel;

    impl ModelBackend for FakeModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async {
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Silent,
                    intents: vec![crate::CognitiveIntent::noop()],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),

                    goal: None,
                })
            })
        }
    }

    struct CountingModel {
        calls: Arc<AtomicUsize>,
    }

    impl ModelBackend for CountingModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(DecisionPlan::silent().with_intent(crate::CognitiveIntent::noop()))
            })
        }
    }

    struct ActionModel {
        conversation_id: ConversationId,
    }

    impl ModelBackend for ActionModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            Box::pin(async move {
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![crate::CognitiveIntent::reply(
                        conversation_id,
                        MessageContent::text("planned reply"),
                    )],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),

                    goal: None,
                })
            })
        }
    }

    struct ToolModel {
        conversation_id: ConversationId,
    }

    impl ModelBackend for ToolModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::Reply).with_intent(
                    crate::CognitiveIntent::use_tool(
                        "calculator",
                        r#"{"expression":"1+1"}"#,
                        crate::ActionScope::Conversation(conversation_id),
                    ),
                ))
            })
        }
    }

    struct ToolWithInvalidStateModel {
        conversation_id: ConversationId,
        foreign_conversation_id: ConversationId,
    }

    impl ModelBackend for ToolWithInvalidStateModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            let foreign_conversation_id = self.foreign_conversation_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::SpecialAction)
                    .with_intent(crate::CognitiveIntent::use_tool(
                        "calculator",
                        r#"{"expression":"1+1"}"#,
                        crate::ActionScope::Conversation(conversation_id),
                    ))
                    // This target is deliberately outside the incoming
                    // conversation. Runtime preflight must reject it before
                    // dispatching the tool, then release the capability.
                    .with_state_update(StateUpdateProposal::SetTopic {
                        conversation_id: foreign_conversation_id,
                        topic: "invalid target".to_owned(),
                    }))
            })
        }
    }

    struct BudgetProbeModel {
        conversation_id: ConversationId,
        saw_tool_capability: Arc<Mutex<Option<bool>>>,
    }

    impl ModelBackend for BudgetProbeModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            *self.saw_tool_capability.lock().expect("budget probe lock") =
                Some(input.supports(crate::ActionCapability::Act));
            let conversation_id = self.conversation_id;
            Box::pin(async move {
                Ok(
                    DecisionPlan::new(DecisionDisposition::SpecialAction).with_intent(
                        crate::CognitiveIntent::use_tool(
                            "calculator",
                            r#"{"expression":"1+1"}"#,
                            crate::ActionScope::Conversation(conversation_id),
                        ),
                    ),
                )
            })
        }
    }

    struct MultiToolModel {
        conversation_id: ConversationId,
        calls: Arc<AtomicUsize>,
    }

    impl ModelBackend for MultiToolModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let call_number = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let conversation_id = self.conversation_id;
            let plan = match input.event.kind() {
                WorldEventKind::MessageReceived(_) => {
                    DecisionPlan::new(DecisionDisposition::SpecialAction)
                        .with_intent(crate::CognitiveIntent::use_tool(
                            "weather.current",
                            r#"{"location":"成都"}"#,
                            crate::ActionScope::Conversation(conversation_id),
                        ))
                        .with_intent(crate::CognitiveIntent::use_tool(
                            "web.search",
                            r#"{"query":"猫眼星云"}"#,
                            crate::ActionScope::Conversation(conversation_id),
                        ))
                }
                WorldEventKind::ToolCompleted(tool) => {
                    assert_eq!(call_number, 2);
                    assert_eq!(tool.operation, "core.tool_batch");
                    let payload: serde_json::Value =
                        serde_json::from_str(&tool.output).expect("tool batch JSON");
                    let results = payload
                        .get("results")
                        .and_then(serde_json::Value::as_array)
                        .expect("tool batch results");
                    assert_eq!(results.len(), 2);
                    let operations = results
                        .iter()
                        .filter_map(|result| {
                            result.get("operation").and_then(serde_json::Value::as_str)
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(operations, ["weather.current", "web.search"]);
                    assert!(results.iter().all(|result| {
                        result.get("status").is_some()
                            && result.get("output").is_some()
                            && result.get("error").is_some()
                    }));
                    DecisionPlan::new(DecisionDisposition::Reply).with_intent(
                        crate::CognitiveIntent::reply(
                            conversation_id,
                            MessageContent::text("已整理查询结果"),
                        ),
                    )
                }
                WorldEventKind::ToolFailed(_) => {
                    panic!("multi-tool test should aggregate failures too")
                }
                _ => DecisionPlan::silent(),
            };
            Box::pin(async move { Ok(plan) })
        }
    }

    struct NotificationPolicyModel {
        conversation_id: ConversationId,
        policy: ToolNotificationPolicy,
        calls: Arc<AtomicUsize>,
    }

    impl ModelBackend for NotificationPolicyModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let conversation_id = self.conversation_id;
            let policy = self.policy;
            let plan = match input.event.kind() {
                WorldEventKind::MessageReceived(_) => {
                    DecisionPlan::new(DecisionDisposition::SpecialAction)
                        .with_intent(crate::CognitiveIntent::use_tool_with_notification_policy(
                            "weather.current",
                            r#"{"location":"成都"}"#,
                            crate::ActionScope::Conversation(conversation_id),
                            policy,
                        ))
                        .with_intent(crate::CognitiveIntent::use_tool_with_notification_policy(
                            "web.search",
                            r#"{"query":"猫眼星云"}"#,
                            crate::ActionScope::Conversation(conversation_id),
                            policy,
                        ))
                }
                WorldEventKind::ToolCompleted(_) | WorldEventKind::ToolFailed(_) => {
                    DecisionPlan::new(DecisionDisposition::Reply).with_intent(
                        crate::CognitiveIntent::reply(
                            conversation_id,
                            MessageContent::text("已完成一项查询"),
                        ),
                    )
                }
                _ => DecisionPlan::silent(),
            };
            Box::pin(async move { Ok(plan) })
        }
    }

    struct MixedOutcomeToolModel {
        conversation_id: ConversationId,
        expected_statuses: Vec<&'static str>,
        calls: Arc<AtomicUsize>,
    }

    impl ModelBackend for MixedOutcomeToolModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let conversation_id = self.conversation_id;
            let expected_statuses = self.expected_statuses.clone();
            let plan = match input.event.kind() {
                WorldEventKind::MessageReceived(_) => {
                    DecisionPlan::new(DecisionDisposition::SpecialAction)
                        .with_intent(crate::CognitiveIntent::use_tool(
                            "weather.current",
                            r#"{"location":"成都"}"#,
                            crate::ActionScope::Conversation(conversation_id),
                        ))
                        .with_intent(crate::CognitiveIntent::use_tool(
                            "web.search",
                            r#"{"query":"猫眼星云"}"#,
                            crate::ActionScope::Conversation(conversation_id),
                        ))
                }
                WorldEventKind::ToolCompleted(tool) => {
                    assert_eq!(tool.operation, "core.tool_batch");
                    let payload: serde_json::Value =
                        serde_json::from_str(&tool.output).expect("tool batch JSON");
                    let statuses = payload
                        .get("results")
                        .and_then(serde_json::Value::as_array)
                        .expect("tool batch results")
                        .iter()
                        .filter_map(|result| {
                            result.get("status").and_then(serde_json::Value::as_str)
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(statuses, expected_statuses);
                    DecisionPlan::new(DecisionDisposition::Reply).with_intent(
                        crate::CognitiveIntent::reply(
                            conversation_id,
                            MessageContent::text("已整理查询结果"),
                        ),
                    )
                }
                _ => DecisionPlan::silent(),
            };
            Box::pin(async move { Ok(plan) })
        }
    }

    struct ToolFollowUpModel {
        conversation_id: ConversationId,
        calls: Arc<AtomicUsize>,
        recurse_on_result: bool,
    }

    impl ModelBackend for ToolFollowUpModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let call_number = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let conversation_id = self.conversation_id;
            let plan = match input.event.kind() {
                WorldEventKind::MessageReceived(_) => {
                    assert!(input.supports(crate::ActionCapability::Act));
                    DecisionPlan::new(DecisionDisposition::SpecialAction).with_intent(
                        crate::CognitiveIntent::use_tool(
                            "calculator",
                            r#"{"expression":"1+1"}"#,
                            crate::ActionScope::Conversation(conversation_id),
                        ),
                    )
                }
                WorldEventKind::ToolCompleted(tool) => {
                    assert!(tool.requires_follow_up);
                    assert_eq!(tool.output, "2");
                    assert!(input.supports(crate::ActionCapability::Act));
                    // Exercise one bounded tool chain, then finish with a
                    // visible reply so the test does not rely on trace-limit
                    // exhaustion to terminate.
                    if self.recurse_on_result && call_number == 2 {
                        DecisionPlan::new(DecisionDisposition::SpecialAction).with_intent(
                            crate::CognitiveIntent::use_tool(
                                "calculator",
                                r#"{"expression":"2+2"}"#,
                                crate::ActionScope::Conversation(conversation_id),
                            ),
                        )
                    } else {
                        DecisionPlan::new(DecisionDisposition::Reply).with_intent(
                            crate::CognitiveIntent::reply(
                                conversation_id,
                                MessageContent::text("结果是 2"),
                            ),
                        )
                    }
                }
                _ => DecisionPlan::silent(),
            };
            Box::pin(async move { Ok(plan) })
        }
    }

    struct DueActionModel {
        conversation_id: ConversationId,
        open_loop_id: OpenLoopId,
    }

    impl ModelBackend for DueActionModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            let open_loop_id = self.open_loop_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::Reply)
                    .with_intent(crate::CognitiveIntent::reply(
                        conversation_id,
                        MessageContent::text("checking in"),
                    ))
                    .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
            })
        }
    }

    struct DueReachOutModel {
        person_id: PersonId,
        open_loop_id: OpenLoopId,
    }

    impl ModelBackend for DueReachOutModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let person_id = self.person_id;
            let open_loop_id = self.open_loop_id;
            Box::pin(async move {
                let reach_out = crate::CognitiveIntent::proactive(
                    person_id,
                    MessageContent::text("checking in"),
                    crate::ProactiveMotive::FollowUp,
                    crate::SpeakMedium::Message,
                );
                Ok(DecisionPlan::new(DecisionDisposition::Reply)
                    .with_intent(reach_out)
                    .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
            })
        }
    }

    struct DueMultiActionModel {
        conversation_id: ConversationId,
        open_loop_id: OpenLoopId,
    }

    impl ModelBackend for DueMultiActionModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            let open_loop_id = self.open_loop_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::Reply)
                    .with_intent(crate::CognitiveIntent::reply(
                        conversation_id,
                        MessageContent::text("first delivery"),
                    ))
                    .with_intent(crate::CognitiveIntent::reply(
                        conversation_id,
                        MessageContent::text("second delivery"),
                    ))
                    .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
            })
        }
    }

    struct DueActionWithoutResolutionModel {
        conversation_id: ConversationId,
    }

    struct DueActActionModel {
        conversation_id: ConversationId,
        open_loop_id: OpenLoopId,
    }

    impl ModelBackend for DueActActionModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            let open_loop_id = self.open_loop_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::SpecialAction)
                    .with_intent(crate::CognitiveIntent::use_tool(
                        "calculator",
                        r#"{"expression":"1+1"}"#,
                        crate::ActionScope::Conversation(conversation_id),
                    ))
                    .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
            })
        }
    }

    /// 一轮里同时有一条投递和一条工具，用来钉住"两条轴分开判"。
    struct DeliveredReplyThenFailedToolModel {
        conversation_id: ConversationId,
        open_loop_id: OpenLoopId,
    }

    impl ModelBackend for DeliveredReplyThenFailedToolModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            let open_loop_id = self.open_loop_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::Reply)
                    .with_intent(crate::CognitiveIntent::reply(
                        conversation_id,
                        crate::perception::event::MessageContent::text("提醒你一下"),
                    ))
                    .with_intent(crate::CognitiveIntent::use_tool(
                        "calculator",
                        r#"{"expression":"1+1"}"#,
                        crate::ActionScope::Conversation(conversation_id),
                    ))
                    .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
            })
        }
    }

    /// 表达那条轴成功、作为那条轴失败。
    struct DeliveredExpressionThenFailedToolPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for DeliveredExpressionThenFailedToolPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("fake".to_owned()),
                    message_id: None,
                    conversation_id: None,
                }))
            })
        }

        fn execute_act<'a>(&'a self, _action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(ActOutcome::ToolFailed {
                    operation: "calculator".to_owned(),
                    error_category: "invalid_expression".to_owned(),
                    detail: "expression rejected".to_owned(),
                }))
            })
        }
    }

    /// 沉默的一轮，却顺手要求给这条线索结案。
    struct SilentResolveDueModel {
        open_loop_id: OpenLoopId,
    }

    impl ModelBackend for SilentResolveDueModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let open_loop_id = self.open_loop_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::Silent)
                    .with_intent(crate::CognitiveIntent::noop())
                    .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
            })
        }
    }

    /// 两个工具动作，用来钉住"撤回要按**已派发的前缀**切"。
    ///
    /// 一个工具不够：那样只能测"全撤"；而真正的判据是"已经发出去的留着等结果、
    /// 没发出去的撤回"，两者必须在同一轮里同时成立才说明下标切对了。
    struct DueTwoToolModel {
        conversation_id: ConversationId,
        open_loop_id: OpenLoopId,
    }

    impl ModelBackend for DueTwoToolModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            let open_loop_id = self.open_loop_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::SpecialAction)
                    .with_intent(crate::CognitiveIntent::use_tool(
                        "step.one",
                        "{}",
                        crate::ActionScope::Conversation(conversation_id),
                    ))
                    .with_intent(crate::CognitiveIntent::use_tool(
                        "step.two",
                        "{}",
                        crate::ActionScope::Conversation(conversation_id),
                    ))
                    .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
            })
        }
    }

    impl ModelBackend for DueActionWithoutResolutionModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::Reply).with_intent(
                    crate::CognitiveIntent::reply(
                        conversation_id,
                        MessageContent::text("leave the loop open"),
                    ),
                ))
            })
        }
    }

    struct FakeActionPort;

    impl ActionPort for FakeActionPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("fake".to_owned()),
                    message_id: None,
                    conversation_id: None,
                }))
            })
        }
    }

    /// 把动作里的工具名**原样**回成一个成功结果。
    ///
    /// `FakeActionPort` 没实现 `execute_act`（trait 默认是 `Err("host cannot act")`），
    /// 而 `CountingPort` 把工具名写死成 `calculator`——两者都做不了"每个工具各自
    /// 成功"。多工具用例要的正是这个：只有名字对得上，`ToolCompleted` 那条预期
    /// 才会被兑现。
    struct EchoingActPort;

    impl ActionPort for EchoingActPort {
        fn execute_act<'a>(&'a self, action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            let operation = action.tool_name.clone();
            Box::pin(async move {
                Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                    operation,
                    output: "ok".to_owned(),
                }))
            })
        }
    }

    struct CountingPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for CountingPort {
        fn execute_act<'a>(&'a self, _action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                    operation: "calculator".to_owned(),
                    output: "2".to_owned(),
                }))
            })
        }
    }

    struct ReleaseRecordingPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for ReleaseRecordingPort {
        fn execute_act<'a>(&'a self, _action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                    operation: "calculator".to_owned(),
                    output: "2".to_owned(),
                }))
            })
        }
    }

    struct FailingReleaseRecordingPort;

    impl ActionPort for FailingReleaseRecordingPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async { Err(crate::ActionPortError::new("route_unavailable", true)) })
        }

        fn execute_act<'a>(&'a self, _action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async { Err(crate::ActionPortError::new("route_unavailable", true)) })
        }
    }

    struct DeferredReleaseRecordingPort;

    impl ActionPort for DeferredReleaseRecordingPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async {
                Ok(PortAnswer::Deferred {
                    reason: "prepared_envelope_unavailable".to_owned(),
                })
            })
        }

        fn execute_act<'a>(&'a self, _action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async {
                Ok(PortAnswer::Deferred {
                    reason: "prepared_envelope_unavailable".to_owned(),
                })
            })
        }
    }

    struct ToolThenDeliveryPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for ToolThenDeliveryPort {
        fn execute_expression<'a>(
            &'a self,
            speak: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("fake-message".to_string()),
                    message_id: Some(MessageId::new()),
                    conversation_id: speak.conversation_id(),
                }))
            })
        }

        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                    operation: tool.tool_name.clone(),
                    output: "2".to_string(),
                }))
            })
        }
    }

    struct MixedToolPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for MixedToolPort {
        fn execute_expression<'a>(
            &'a self,
            speak: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("fake-message".to_owned()),
                    message_id: Some(MessageId::new()),
                    conversation_id: speak.conversation_id(),
                }))
            })
        }

        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                // 按名字分流在这一层：`execute_act` 只可能是作为。
                if tool.tool_name == "weather.current" {
                    Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                        operation: tool.tool_name.clone(),
                        output: "晴".to_owned(),
                    }))
                } else {
                    Ok(PortAnswer::Deferred {
                        reason: "search temporarily unavailable".to_owned(),
                    })
                }
            })
        }
    }

    struct AllFailedToolPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for AllFailedToolPort {
        fn execute_expression<'a>(
            &'a self,
            _speak: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("fake-message".to_owned()),
                    message_id: Some(MessageId::new()),
                    conversation_id: None,
                }))
            })
        }

        fn execute_act<'a>(&'a self, _tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(crate::ActionPortError::new("upstream_unavailable", true)) })
        }
    }

    struct ActorRecordingPort {
        actor: Arc<Mutex<Option<PersonId>>>,
    }

    impl ActionPort for ActorRecordingPort {
        fn execute_expression<'a>(
            &'a self,
            action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            let actor = Arc::clone(&self.actor);
            let action_actor = action.actor();
            Box::pin(async move {
                *actor.lock().expect("actor recording lock") = action_actor;
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("tool".to_owned()),
                    message_id: None,
                    conversation_id: None,
                }))
            })
        }

        fn execute_act<'a>(&'a self, action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            let actor = Arc::clone(&self.actor);
            let action_actor = action.actor();
            Box::pin(async move {
                *actor.lock().expect("actor recording lock") = action_actor;
                Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                    operation: action.tool_name.clone(),
                    output: "ok".to_owned(),
                }))
            })
        }
    }

    struct FailingActionPort;

    impl ActionPort for FailingActionPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async { Err(crate::ActionPortError::new("delivery_failed", true)) })
        }

        fn execute_act<'a>(&'a self, _action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async { Err(crate::ActionPortError::new("delivery_failed", true)) })
        }
    }

    struct TerminalFailingActionPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for TerminalFailingActionPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(crate::ActionPortError::new("delivery_rejected", false)) })
        }

        fn execute_act<'a>(&'a self, _action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(crate::ActionPortError::new("delivery_rejected", false)) })
        }
    }

    struct ToolFailedActionPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for ToolFailedActionPort {
        fn execute_act<'a>(&'a self, _action: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(ActOutcome::ToolFailed {
                    operation: "calculator".to_owned(),
                    error_category: "invalid_expression".to_owned(),
                    detail: "expression rejected".to_owned(),
                }))
            })
        }
    }

    struct IndeterminateActionPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for IndeterminateActionPort {
        fn execute_expression<'a>(
            &'a self,
            action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let conversation_id = action.conversation_id();
            Box::pin(async move {
                Ok(PortAnswer::Outcome(
                    ExpressionOutcome::DeliveryIndeterminate {
                        reason: "durable replay barrier".to_owned(),
                        conversation_id,
                    },
                ))
            })
        }
    }

    struct DeliverThenIndeterminatePort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for DeliverThenIndeterminatePort {
        fn execute_expression<'a>(
            &'a self,
            action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            let conversation_id = action.conversation_id();
            Box::pin(async move {
                if attempt == 0 {
                    Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                        external_reference: Some("fake".to_owned()),
                        message_id: None,
                        conversation_id,
                    }))
                } else {
                    Ok(PortAnswer::Outcome(
                        ExpressionOutcome::DeliveryIndeterminate {
                            reason: "second delivery outcome unknown".to_owned(),
                            conversation_id,
                        },
                    ))
                }
            })
        }
    }

    struct CountingDeliveredActionPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for CountingDeliveredActionPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("fake".to_owned()),
                    message_id: None,
                    conversation_id: None,
                }))
            })
        }
    }

    struct RejectingDeliveryResolver {
        resolution_failed: bool,
    }

    impl crate::DeliveryResolver for RejectingDeliveryResolver {
        fn resolve<'a>(&'a self, person_id: PersonId) -> crate::DeliveryResolverFuture<'a> {
            let resolution_failed = self.resolution_failed;
            Box::pin(async move {
                if resolution_failed {
                    Err(crate::DeliveryResolutionError::failed(
                        std::io::Error::other("route store unavailable"),
                    ))
                } else {
                    Err(crate::DeliveryResolutionError::Unavailable { person_id })
                }
            })
        }
    }

    struct FailOnceActionPort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for FailOnceActionPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if attempt == 0 {
                    Err(crate::ActionPortError::new(
                        "temporary_delivery_failure",
                        true,
                    ))
                } else {
                    Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                        external_reference: Some("fake".to_owned()),
                        message_id: None,
                        conversation_id: None,
                    }))
                }
            })
        }
    }

    struct FailSecondActionOncePort {
        calls: Arc<AtomicUsize>,
    }

    impl ActionPort for FailSecondActionOncePort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if attempt == 1 {
                    Err(crate::ActionPortError::new(
                        "temporary_second_delivery_failure",
                        true,
                    ))
                } else {
                    Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                        external_reference: Some("fake".to_owned()),
                        message_id: None,
                        conversation_id: None,
                    }))
                }
            })
        }
    }

    struct MappedActionPort {
        message_id: MessageId,
    }

    impl ActionPort for MappedActionPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            let message_id = self.message_id;
            Box::pin(async move {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("qq-message:42".to_owned()),
                    message_id: Some(message_id),
                    conversation_id: None,
                }))
            })
        }
    }

    #[derive(Default)]
    struct TestMemoryStore {
        recalled_scopes: Mutex<Vec<MemoryScope>>,
        recalled_kinds: Mutex<Vec<Vec<MemoryKind>>>,
        /// 每次召回用的查询词。作用域能说明"读了哪一片"，只有它才能说明
        /// **"她为什么去读"**——未结之事那条补召回就靠它认出来。
        recalled_queries: Mutex<Vec<String>>,
    }

    impl MemoryStore for TestMemoryStore {
        fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> MemoryStoreFuture<'a, Memory> {
            Box::pin(async move {
                Memory::from_draft(crate::MemoryId::new(), draft, Utc::now()).map_err(|error| {
                    crate::MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })
            })
        }

        fn recall<'a>(&'a self, query: &'a MemoryQuery) -> MemoryStoreFuture<'a, Vec<Memory>> {
            Box::pin(async move {
                self.recalled_scopes
                    .lock()
                    .expect("memory recorder lock")
                    .push(query.scope());
                self.recalled_kinds
                    .lock()
                    .expect("memory kind recorder lock")
                    .push(query.kinds().to_vec());
                self.recalled_queries
                    .lock()
                    .expect("memory query recorder lock")
                    .push(query.text().to_owned());
                // 端口契约要求按类别返回：档案查询只该拿到 profile，普通回忆拿到别的。
                let kind = if query.kinds() == [MemoryKind::Profile] {
                    MemoryKind::Profile
                } else {
                    MemoryKind::Fact
                };
                let draft = MemoryDraft::new(
                    query.scope(),
                    kind,
                    format!("memory for {:?}", query.scope()),
                    Utc::now(),
                )
                .expect("valid test memory");
                Ok(vec![
                    Memory::from_draft(crate::MemoryId::new(), &draft, Utc::now())
                        .expect("valid test memory record"),
                ])
            })
        }

        fn forget(&self, _scope: MemoryScope, _id: crate::MemoryId) -> MemoryStoreFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
    }

    #[derive(Default)]
    struct TestGoalStore {
        goals: Vec<Goal>,
        fetched_ids: Mutex<Vec<GoalId>>,
        listed_owners: Mutex<Vec<(Owner, usize)>>,
        created_owners: Mutex<Vec<Owner>>,
        /// 每次 `create` 真的落下去的那条目标。归属只说明"记在谁头上"，
        /// **id 才能跟下游派生出来的 `goal:<id>` 对上账**。
        created: Mutex<Vec<Goal>>,
        updated: Mutex<Vec<Goal>>,
    }

    impl TestGoalStore {
        fn with_goals(goals: Vec<Goal>) -> Self {
            Self {
                goals,
                ..Self::default()
            }
        }

        fn goal(id: GoalId, owner: Owner, title: impl Into<String>) -> Goal {
            let draft =
                GoalDraft::new(owner, GoalKind::Project, title).expect("valid test goal draft");
            Goal::from_draft(id, &draft, Utc::now()).expect("valid test goal")
        }
    }

    impl GoalStore for TestGoalStore {
        fn create<'a>(&'a self, draft: &'a GoalDraft) -> GoalStoreFuture<'a, Goal> {
            Box::pin(async move {
                self.created_owners
                    .lock()
                    .expect("goal create recorder lock")
                    .push(draft.owner());
                let goal = Goal::from_draft(GoalId::new(), draft, Utc::now()).map_err(|error| {
                    crate::GoalStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })?;
                self.created
                    .lock()
                    .expect("goal create recorder lock")
                    .push(goal.clone());
                Ok(goal)
            })
        }

        fn update<'a>(&'a self, goal: &'a Goal) -> GoalStoreFuture<'a, Goal> {
            Box::pin(async move {
                self.updated
                    .lock()
                    .expect("goal update recorder lock")
                    .push(goal.clone());
                Ok(goal.clone())
            })
        }

        fn get(&self, id: GoalId) -> GoalStoreFuture<'_, Option<Goal>> {
            Box::pin(async move {
                self.fetched_ids
                    .lock()
                    .expect("goal fetch recorder lock")
                    .push(id);
                Ok(self.goals.iter().find(|goal| goal.id() == id).cloned())
            })
        }

        fn list<'a>(&'a self, owner: &'a Owner, limit: usize) -> GoalStoreFuture<'a, Vec<Goal>> {
            Box::pin(async move {
                self.listed_owners
                    .lock()
                    .expect("goal list recorder lock")
                    .push((*owner, limit));
                // Deliberately ignore owner and limit; the runtime owns its context boundary.
                Ok(self.goals.clone())
            })
        }
    }

    #[derive(Default)]
    struct TestOpenLoopStore {
        /// 配置成"列出来的就是这几条"。空的时候退回一条默认的。
        loops: Vec<OpenLoop>,
        listed_owners: Mutex<Vec<Owner>>,
        created_owners: Mutex<Vec<Owner>>,
        /// 每次 `create` 收到的去重键。归属只说明"写给了谁"，**去重键才说明写的是
        /// 哪一条**（`goal:<id>` 那条跟踪条就靠它认出来）。
        created_dedupe_keys: Mutex<Vec<Option<String>>>,
        resolved: Mutex<Vec<OpenLoopId>>,
        deferred: Mutex<Vec<(OpenLoopId, Option<chrono::DateTime<Utc>>)>>,
        visible: Option<(OpenLoopId, Owner)>,
        resolve_failures_remaining: AtomicUsize,
    }

    impl TestOpenLoopStore {
        fn open_loop(id: OpenLoopId, owner: Owner) -> OpenLoop {
            OpenLoop::new(id, owner, OpenLoopKind::FollowUp, "follow up", Utc::now())
                .expect("valid test open loop")
        }

        fn with_visible(id: OpenLoopId, owner: Owner) -> Self {
            Self {
                visible: Some((id, owner)),
                ..Self::default()
            }
        }

        /// 列出这几条（而不是那条默认生成的）。
        fn with_loops(loops: Vec<OpenLoop>) -> Self {
            Self {
                loops,
                ..Self::default()
            }
        }

        fn with_resolve_failures(id: OpenLoopId, owner: Owner, failures: usize) -> Self {
            Self {
                visible: Some((id, owner)),
                resolve_failures_remaining: AtomicUsize::new(failures),
                ..Self::default()
            }
        }
    }

    impl OpenLoopStore for TestOpenLoopStore {
        fn create<'a>(&'a self, draft: &'a OpenLoopDraft) -> OpenLoopStoreFuture<'a, OpenLoop> {
            Box::pin(async move {
                self.created_owners
                    .lock()
                    .expect("open-loop create recorder lock")
                    .push(draft.owner());
                self.created_dedupe_keys
                    .lock()
                    .expect("open-loop dedupe-key recorder lock")
                    .push(draft.dedupe_key().map(str::to_owned));
                OpenLoop::from_draft(OpenLoopId::new(), draft, Utc::now()).map_err(|error| {
                    crate::OpenLoopStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })
            })
        }

        fn get<'a>(&'a self, _id: OpenLoopId) -> OpenLoopStoreFuture<'a, Option<OpenLoop>> {
            Box::pin(async { Ok(None) })
        }

        fn list<'a>(
            &'a self,
            owner: &'a Owner,
            _limit: usize,
        ) -> OpenLoopStoreFuture<'a, Vec<OpenLoop>> {
            Box::pin(async move {
                self.listed_owners
                    .lock()
                    .expect("open-loop recorder lock")
                    .push(*owner);
                if !self.loops.is_empty() {
                    return Ok(self.loops.clone());
                }
                let id = self
                    .visible
                    .filter(|(_, visible_owner)| visible_owner == owner)
                    .map_or_else(OpenLoopId::new, |(id, _)| id);
                Ok(vec![Self::open_loop(id, *owner)])
            })
        }

        fn claim_due(
            &self,
            _now: chrono::DateTime<Utc>,
            _limit: usize,
        ) -> OpenLoopStoreFuture<'_, Vec<OpenLoop>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn defer(
            &self,
            id: OpenLoopId,
            due_at: Option<chrono::DateTime<Utc>>,
            _now: chrono::DateTime<Utc>,
        ) -> OpenLoopStoreFuture<'_, OpenLoop> {
            Box::pin(async move {
                self.deferred
                    .lock()
                    .expect("open-loop recorder lock")
                    .push((id, due_at));
                Ok(Self::open_loop(id, Owner::Global))
            })
        }

        fn resolve(
            &self,
            id: OpenLoopId,
            now: chrono::DateTime<Utc>,
        ) -> OpenLoopStoreFuture<'_, OpenLoop> {
            Box::pin(async move {
                self.resolved
                    .lock()
                    .expect("open-loop recorder lock")
                    .push(id);
                if self.resolve_failures_remaining.load(Ordering::SeqCst) > 0 {
                    self.resolve_failures_remaining
                        .fetch_sub(1, Ordering::SeqCst);
                    return Err(crate::OpenLoopStoreError::storage(std::io::Error::other(
                        "temporary resolve failure",
                    )));
                }
                Self::open_loop(id, Owner::Global)
                    .transition(OpenLoopStatus::Resolved, now)
                    .map_err(|error| crate::OpenLoopStoreError::InvalidRequest {
                        reason: error.to_string(),
                    })
            })
        }

        fn cancel(
            &self,
            id: OpenLoopId,
            now: chrono::DateTime<Utc>,
        ) -> OpenLoopStoreFuture<'_, OpenLoop> {
            Box::pin(async move {
                Self::open_loop(id, Owner::Global)
                    .transition(OpenLoopStatus::Cancelled, now)
                    .map_err(|error| crate::OpenLoopStoreError::InvalidRequest {
                        reason: error.to_string(),
                    })
            })
        }

        fn recover_stale_triggered(
            &self,
            _now: chrono::DateTime<Utc>,
            _limit: usize,
        ) -> OpenLoopStoreFuture<'_, usize> {
            Box::pin(async { Ok(0) })
        }
    }

    /// 校准账本的假落库：只留一份内存里的拷贝，够断言"写出去的是什么"。
    #[derive(Default)]
    struct TestCalibrationStore {
        saved: Mutex<Vec<crate::ConfidenceRecord>>,
        writes: AtomicUsize,
    }

    impl crate::CalibrationStore for TestCalibrationStore {
        fn load(&self) -> crate::CalibrationStoreFuture<'_, Vec<crate::ConfidenceRecord>> {
            Box::pin(async move { Ok(self.saved.lock().expect("calibration store lock").clone()) })
        }

        fn save(
            &self,
            records: &[crate::ConfidenceRecord],
        ) -> crate::CalibrationStoreFuture<'_, ()> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            let records = records.to_vec();
            Box::pin(async move {
                *self.saved.lock().expect("calibration store lock") = records;
                Ok(())
            })
        }
    }

    #[derive(Default)]
    struct TestAffectStore {
        reads: Mutex<Vec<PersonId>>,
        updates: Mutex<Vec<(PersonId, AffectState)>>,
        receipt: Mutex<Option<AffectState>>,
        fail_reads: AtomicBool,
        fail_writes: AtomicBool,
        read_back_writes: bool,
    }

    impl AffectStore for TestAffectStore {
        fn get<'a>(&'a self, person_id: PersonId) -> AffectStoreFuture<'a, AffectState> {
            Box::pin(async move {
                self.reads
                    .lock()
                    .expect("affect recorder lock")
                    .push(person_id);
                if self.fail_reads.load(Ordering::SeqCst) {
                    return Err(crate::AffectStoreError::storage(std::io::Error::other(
                        "affect read failed",
                    )));
                }
                if self.read_back_writes {
                    let stored = self
                        .updates
                        .lock()
                        .expect("affect writes")
                        .iter()
                        .rev()
                        .find(|(person, _)| *person == person_id)
                        .map(|(_, state)| *state);
                    if let Some(stored) = stored {
                        return Ok(self.receipt.lock().expect("receipt").unwrap_or(stored));
                    }
                }
                Ok(AffectState::default())
            })
        }

        fn set<'a>(
            &'a self,
            person_id: PersonId,
            state: AffectState,
        ) -> AffectStoreFuture<'a, AffectState> {
            Box::pin(async move {
                if self.fail_writes.load(Ordering::SeqCst) {
                    return Err(crate::AffectStoreError::storage(std::io::Error::other(
                        "affect write failed",
                    )));
                }
                self.updates
                    .lock()
                    .expect("affect recorder lock")
                    .push((person_id, state));
                Ok(self
                    .receipt
                    .lock()
                    .expect("affect receipt lock")
                    .unwrap_or(state))
            })
        }
    }

    #[derive(Default)]
    struct TestRelationStore {
        reads: Mutex<Vec<PersonId>>,
        updates: Mutex<Vec<RelationState>>,
        receipt: Mutex<Option<RelationState>>,
        fail_reads: AtomicBool,
        fail_writes: AtomicBool,
    }

    impl RelationStore for TestRelationStore {
        fn get<'a>(
            &'a self,
            person_id: PersonId,
        ) -> RelationStoreFuture<'a, Option<RelationState>> {
            Box::pin(async move {
                self.reads
                    .lock()
                    .expect("relation recorder lock")
                    .push(person_id);
                if self.fail_reads.load(Ordering::SeqCst) {
                    return Err(RelationStoreError::storage(std::io::Error::other(
                        "relation store is down",
                    )));
                }
                Ok(None)
            })
        }

        fn set<'a>(&'a self, state: RelationState) -> RelationStoreFuture<'a, RelationState> {
            Box::pin(async move {
                if self.fail_writes.load(Ordering::SeqCst) {
                    return Err(RelationStoreError::storage(std::io::Error::other(
                        "relation write failed",
                    )));
                }
                self.updates
                    .lock()
                    .expect("relation recorder lock")
                    .push(state);
                Ok(self
                    .receipt
                    .lock()
                    .expect("relation receipt lock")
                    .unwrap_or(state))
            })
        }
    }

    /// 真的存得住的情绪 store。
    ///
    /// `TestAffectStore` 是**记录器**：`get` 永远回默认值。连续人格的场景需要
    /// "上一轮写下去的东西这一轮读得回来"，所以另起一个会往返的。
    #[derive(Default)]
    struct RoundTripAffectStore {
        states: Mutex<Vec<(PersonId, AffectState)>>,
    }

    impl RoundTripAffectStore {
        fn set(&self, person_id: PersonId, state: AffectState) {
            let mut states = self.states.lock().expect("affect state lock");
            states.retain(|(id, _)| *id != person_id);
            states.push((person_id, state));
        }

        fn get(&self, person_id: PersonId) -> Option<AffectState> {
            self.states
                .lock()
                .expect("affect state lock")
                .iter()
                .find(|(id, _)| *id == person_id)
                .map(|(_, state)| *state)
        }
    }

    impl AffectStore for RoundTripAffectStore {
        fn get<'a>(&'a self, person_id: PersonId) -> AffectStoreFuture<'a, AffectState> {
            Box::pin(async move { Ok(self.get(person_id).unwrap_or_default()) })
        }

        fn set<'a>(
            &'a self,
            person_id: PersonId,
            state: AffectState,
        ) -> AffectStoreFuture<'a, AffectState> {
            Box::pin(async move {
                self.set(person_id, state);
                Ok(state)
            })
        }
    }

    /// 真的存得住的关系 store，理由同上。
    #[derive(Default)]
    struct RoundTripRelationStore {
        states: Mutex<Vec<RelationState>>,
        fail_reads: AtomicBool,
        fail_nudges: AtomicBool,
        pause_nudges: AtomicBool,
        nudge_started: tokio::sync::Notify,
        nudges: Mutex<Vec<(PersonId, crate::RelationNudge)>>,
        receipt: Mutex<Option<RelationState>>,
    }

    impl RoundTripRelationStore {
        fn set(&self, state: RelationState) {
            let mut states = self.states.lock().expect("relation state lock");
            states.retain(|existing| existing.person_id != state.person_id);
            states.push(state);
        }

        fn get(&self, person_id: PersonId) -> Option<RelationState> {
            self.states
                .lock()
                .expect("relation state lock")
                .iter()
                .find(|state| state.person_id == person_id)
                .copied()
        }
    }

    impl RelationStore for RoundTripRelationStore {
        fn get<'a>(
            &'a self,
            person_id: PersonId,
        ) -> RelationStoreFuture<'a, Option<RelationState>> {
            Box::pin(async move {
                if self.fail_reads.load(Ordering::SeqCst) {
                    return Err(RelationStoreError::storage(std::io::Error::other(
                        "relation read failed",
                    )));
                }
                Ok(self.get(person_id))
            })
        }

        fn set<'a>(&'a self, state: RelationState) -> RelationStoreFuture<'a, RelationState> {
            Box::pin(async move {
                self.set(state);
                Ok(state)
            })
        }

        fn nudge<'a>(
            &'a self,
            person_id: PersonId,
            nudge: crate::RelationNudge,
        ) -> RelationStoreFuture<'a, Option<RelationState>> {
            Box::pin(async move {
                if self.pause_nudges.load(Ordering::SeqCst) {
                    self.nudge_started.notify_one();
                    std::future::pending::<()>().await;
                }
                if self.fail_nudges.load(Ordering::SeqCst) {
                    return Err(RelationStoreError::storage(std::io::Error::other(
                        "relation nudge failed",
                    )));
                }
                let mut states = self.states.lock().expect("relation state lock");
                let Some(state) = states.iter_mut().find(|state| state.person_id == person_id)
                else {
                    return Ok(None);
                };
                let next = crate::apply_relation_nudge_damped(
                    *state,
                    nudge,
                    crate::RelationConfidenceTuning { max_damping: 0.0 },
                )
                .0;
                *state = self.receipt.lock().expect("receipt lock").unwrap_or(next);
                self.nudges
                    .lock()
                    .expect("nudges lock")
                    .push((person_id, nudge));
                Ok(Some(*state))
            })
        }
    }

    struct StateUpdatingModel {
        conversation_id: ConversationId,
        open_loop_id: OpenLoopId,
        affect: AffectState,
        relation: RelationState,
    }

    impl ModelBackend for StateUpdatingModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            let open_loop_id = self.open_loop_id;
            let affect = self.affect;
            let relation = self.relation;
            Box::pin(async move {
                Ok(DecisionPlan::silent()
                    .with_state_update(StateUpdateProposal::Affect(affect))
                    .with_state_update(StateUpdateProposal::Relation(relation))
                    .with_state_update(StateUpdateProposal::SetTopic {
                        conversation_id,
                        topic: "runtime closure".to_owned(),
                    })
                    .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
            })
        }
    }

    #[tokio::test]
    async fn ignore_and_observe_only_events_do_not_invoke_the_planner() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(CountingModel {
                calls: calls.clone(),
            }),
        )
        .expect("valid runtime");
        for background in [
            event(EventPriority::Normal),
            WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::Normal,
                WorldEventKind::MaintenanceTick,
            ),
        ] {
            let output = runtime
                .process_event_with_planner(background)
                .await
                .expect("background observation should remain local");
            assert!(matches!(
                output,
                PlannedProcessingOutcome::Planned {
                    plan: DecisionPlan {
                        disposition: DecisionDisposition::Silent,
                        intents,
                        ..
                    },
                    ..
                } if intents.is_empty()
            ));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let planned_event = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::High,
            WorldEventKind::HostStarted,
        );
        let planned_event_id = planned_event.id();
        runtime
            .process_event_with_planner(planned_event)
            .await
            .expect("attended event should plan");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.state().global_version(), 3);
        let records = runtime.executive().snapshot().recent_decisions;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event_id, planned_event_id);
        assert_eq!(records[0].disposition, DecisionDisposition::Silent);
        assert_eq!(records[0].selected_action, None);
        assert_eq!(records[0].selected_action_id, None);
    }

    /// 强档失败、本体接手的那一轮，账本必须记**实际答了的**那一档。
    ///
    /// 归因以前是从 `input` 里调用前的 `current_tier` 推的：那条路径会把这一轮
    /// 写成 `Standard / fallback_used=false / version=None`，于是一次降级被记成
    /// "强档答了"，后续的模型评估与训练样本归因跟着错。
    #[tokio::test]
    async fn the_decision_ledger_records_the_model_that_actually_answered() {
        let version =
            IntrinsicModelVersion::new("mini", "v1", "manifest-hash").expect("valid version");
        let stack = CognitiveModelStack::new(
            Arc::new(AnsweringModel) as Arc<dyn ModelBackend>,
            Some(Arc::new(UnavailableStrongModel) as Arc<dyn ModelBackend>),
            ModelFallbackPolicy::default(),
        )
        .expect("fallback policy should validate");
        let (_handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        runtime = runtime.with_planner(Planner::new(Arc::new(stack)));
        runtime
            .executive()
            .set_capability(CognitiveCapabilitySnapshot {
                current_tier: CognitiveTier::Standard,
                preferred_tier: CognitiveTier::Standard,
                intrinsic_health: ModelHealth::Healthy,
                strong_available: true,
                text_available: true,
                vision_available: true,
                intrinsic_version: Some(version.clone()),
            })
            .expect("capability should validate");

        runtime
            .process_event_with_planner(WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::High,
                WorldEventKind::HostStarted,
            ))
            .await
            .expect("attended event should plan");

        let records = runtime.executive().snapshot().recent_decisions;
        let last = records.last().expect("a decision must be recorded");
        assert_eq!(
            last.selected_cognitive_tier,
            Some(CognitiveTier::Intrinsic),
            "本体接手的这一轮被记成了别的档位"
        );
        assert!(last.fallback_used, "强档先失败过，账本必须记下降级");
        assert_eq!(last.intrinsic_model_version.as_ref(), Some(&version));
    }

    /// 后端说不出执行来源时，账本记"不知道"，而不是挑一个档位顶上。
    #[tokio::test]
    async fn an_unattributed_backend_leaves_the_ledger_tier_empty() {
        let (_handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        runtime = runtime.with_planner(Planner::from_model(AnsweringModel));
        runtime
            .process_event_with_planner(WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::High,
                WorldEventKind::HostStarted,
            ))
            .await
            .expect("attended event should plan");

        let records = runtime.executive().snapshot().recent_decisions;
        let last = records.last().expect("a decision must be recorded");
        assert_eq!(last.selected_cognitive_tier, None);
        assert!(!last.fallback_used);
        assert_eq!(last.intrinsic_model_version, None);
    }

    struct UnavailableStrongModel;

    impl ModelBackend for UnavailableStrongModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async { Err(crate::ModelBackendError::Unavailable) })
        }
    }

    struct AnsweringModel;

    impl ModelBackend for AnsweringModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async { Ok(DecisionPlan::silent()) })
        }
    }

    #[test]
    fn planner_action_phase_has_one_bounded_deadline() {
        assert_eq!(
            action_dispatch_timeout_for_elapsed(std::time::Duration::ZERO),
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            action_dispatch_timeout_for_elapsed(std::time::Duration::from_secs(40)),
            std::time::Duration::from_secs(25)
        );
        assert_eq!(
            action_dispatch_timeout_for_elapsed(std::time::Duration::from_secs(65)),
            std::time::Duration::from_millis(1)
        );
    }

    #[tokio::test]
    async fn runtime_dispatches_planned_actions_and_observes_feedback_events() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ActionModel { conversation_id }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let event = direct_message(conversation_id, PersonId::new());
        let output = runtime
            .process_event_with_planner_and_actions(event, &arbiter, &FakeActionPort)
            .await
            .expect("planner and action dispatch should succeed");
        let PlannedProcessingOutcome::Planned {
            observation,
            feedback,
            ..
        } = &output
        else {
            panic!("expected a planned outcome");
        };
        for stage in [
            RuntimeStage::Ingress,
            RuntimeStage::Perception,
            RuntimeStage::Attention,
            RuntimeStage::StateTransition,
            RuntimeStage::ExpressionGate,
            RuntimeStage::Planning,
            RuntimeStage::Arbitration,
            RuntimeStage::ActionDispatch,
            RuntimeStage::Feedback,
        ] {
            assert!(
                observation.stages.contains(stage),
                "missing stage: {}",
                stage.as_str()
            );
        }
        assert_eq!(observation.trace_id, observation.root_event_id);
        assert_eq!(feedback.len(), 1);
        assert!(feedback[0].stages.contains(RuntimeStage::Feedback));
        assert_eq!(feedback[0].trace_id, observation.trace_id);
        assert_eq!(feedback[0].root_event_id, observation.root_event_id);
        let action_id = match &output {
            PlannedProcessingOutcome::Planned { actions, .. } => match actions.first() {
                Some(ActionResult::Executed { receipt, .. }) => receipt.action_id,
                _ => None,
            },
            _ => None,
        };
        assert!(matches!(
            output,
            PlannedProcessingOutcome::Planned {
                actions,
                feedback,
                ..
            } if actions.len() == 1 && feedback.len() == 1
        ));
        assert_eq!(runtime.state().global_version(), 2);
        let records = runtime.executive().snapshot().recent_decisions;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].disposition, DecisionDisposition::Reply);
        assert_eq!(records[0].selected_action, Some(DecisionActionKind::Speak));
        assert_eq!(records[0].selected_action_id, action_id);
    }

    #[tokio::test]
    async fn runtime_stamps_message_sender_on_model_tool_actions() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ToolModel { conversation_id }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let actor = Arc::new(Mutex::new(None));
        let port = ActorRecordingPort {
            actor: Arc::clone(&actor),
        };
        let output = runtime
            .process_event_with_planner_and_actions(
                direct_message(conversation_id, sender),
                &arbiter,
                &port,
            )
            .await
            .expect("tool action should be dispatched");
        assert!(
            matches!(output, PlannedProcessingOutcome::Planned { actions, .. } if actions.len() == 1)
        );
        assert_eq!(*actor.lock().expect("actor recording lock"), Some(sender));
    }

    #[tokio::test]
    async fn tool_output_gets_one_causal_follow_up_turn_and_visible_delivery() {
        let conversation_id = ConversationId::new();
        let model_calls = Arc::new(AtomicUsize::new(0));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ToolFollowUpModel {
                conversation_id,
                calls: Arc::clone(&model_calls),
                recurse_on_result: false,
            }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port_calls = Arc::new(AtomicUsize::new(0));
        let port = ToolThenDeliveryPort {
            calls: Arc::clone(&port_calls),
        };

        let first = runtime
            .process_event_with_planner_and_actions(
                direct_message(conversation_id, PersonId::new()),
                &arbiter,
                &port,
            )
            .await
            .expect("tool request should execute");
        assert!(matches!(
            first,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Act(ActOutcome::ToolCompleted { output, .. }),
                        ..
                    }] if output == "2"
                )
        ));
        assert_eq!(runtime.pending_tool_follow_ups.len(), 1);

        let second = runtime
            .process_next_with_planner_and_actions(&arbiter, &port)
            .await
            .expect("tool result should be queued")
            .expect("tool follow-up planning should succeed");
        assert!(matches!(
            second,
            PlannedProcessingOutcome::Planned {
                observation,
                actions,
                ..
            } if observation.event_type == crate::EventType::ToolCompleted
                && matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                        ..
                    }]
                )
        ));
        assert!(runtime.pending_tool_follow_ups.is_empty());
        assert_eq!(model_calls.load(Ordering::SeqCst), 2);
        assert_eq!(port_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn one_core_turn_dispatches_multiple_tool_intents() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let model_calls = Arc::new(AtomicUsize::new(0));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(MultiToolModel {
                conversation_id,
                calls: Arc::clone(&model_calls),
            }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port_calls = Arc::new(AtomicUsize::new(0));
        let port = ToolThenDeliveryPort {
            calls: Arc::clone(&port_calls),
        };

        let outcome = runtime
            .process_event_with_planner_and_actions(
                direct_message(conversation_id, sender),
                &arbiter,
                &port,
            )
            .await
            .expect("multiple tool intents should dispatch");
        let keys = match &outcome {
            PlannedProcessingOutcome::Planned { actions, .. } => actions
                .iter()
                .filter_map(|action| match action {
                    ActionResult::Executed { receipt, .. } => receipt.idempotency_key.clone(),
                    ActionResult::Rejected(_)
                    | ActionResult::Failed { .. }
                    | ActionResult::Noop => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { actions, .. } if actions.len() == 2
        ));
        assert_eq!(keys.len(), 2);
        assert_ne!(keys[0], keys[1]);
        assert_eq!(runtime.pending_tool_follow_ups.len(), 1);
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);
        assert_eq!(port_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            runtime
                .pending_tool_follow_ups
                .front()
                .and_then(WorldEvent::actor),
            Some(sender)
        );
        let follow_up = runtime
            .process_next_with_planner_and_actions(&arbiter, &port)
            .await
            .expect("aggregated tool result should be queued")
            .expect("aggregated follow-up planning should succeed");
        assert!(matches!(
            follow_up,
            PlannedProcessingOutcome::Planned {
                actions,
                ..
            } if matches!(
                actions.as_slice(),
                [ActionResult::Executed {
                    outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                    ..
                }]
            )
        ));
        assert!(runtime.pending_tool_follow_ups.is_empty());
        assert_eq!(model_calls.load(Ordering::SeqCst), 2);
        // Two tool executions and exactly one final visible delivery.
        assert_eq!(port_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn tool_follow_up_overflow_releases_the_dropped_roots_budget() {
        // 溢出分支是唯一一条"消费掉 follow-up 却不归还预算"的路：别的消费路径都会
        // 调 release_tool_budget_root_if_terminal，而它是唯一会 remove 台账条目的
        // 地方。漏掉它的后果是孤儿条目只增不减——攒满 MAX_TOOL_TRACE_BUDGET_ENTRIES
        // 之后每个新根都被当成"额度已用尽"，工具能力被永久关闭直到重启。
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(CountingModel {
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        )
        .expect("valid runtime");
        // 一个占着台账的根：它是队列里最老的那条 follow-up。
        let root_event = event(EventPriority::Normal);
        let root = root_event.trace().root_event_id();
        runtime
            .reserve_tool_actions(&root_event, 1)
            .expect("budget");
        assert!(runtime.tool_action_budget_by_trace.contains_key(&root));
        let mut feedback = Vec::new();
        while runtime.pending_tool_follow_ups.len() < super::MAX_PENDING_TOOL_FOLLOW_UPS {
            runtime
                .pending_tool_follow_ups
                .push_back(event(EventPriority::Normal));
        }
        runtime.pending_tool_follow_ups.push_front(root_event);

        runtime.enqueue_tool_follow_up(event(EventPriority::Normal), &mut feedback);

        assert!(
            !runtime.tool_action_budget_by_trace.contains_key(&root),
            "被挤掉的根必须归还工具预算，否则孤儿条目会攒满上限"
        );
        assert!(
            !runtime.root_has_pending_tool_follow_up(root),
            "它的 follow-up 已经被丢掉了，不该还留着待办"
        );
    }

    #[tokio::test]
    async fn tool_follow_up_overflow_drops_oldest_and_keeps_newest() {
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(CountingModel {
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        )
        .expect("valid runtime");
        let mut feedback = Vec::new();
        let first = event(EventPriority::Normal);
        let first_id = first.id();
        runtime.pending_tool_follow_ups.push_back(first);
        while runtime.pending_tool_follow_ups.len() < super::MAX_PENDING_TOOL_FOLLOW_UPS {
            runtime
                .pending_tool_follow_ups
                .push_back(event(EventPriority::Normal));
        }
        assert_eq!(
            runtime.pending_tool_follow_ups.len(),
            super::MAX_PENDING_TOOL_FOLLOW_UPS
        );
        // Overflow: the newest must be kept, the oldest observed then dropped,
        // so the newest tool result still gets its required planner turn.
        let newest = event(EventPriority::Normal);
        let newest_id = newest.id();
        runtime.enqueue_tool_follow_up(newest, &mut feedback);
        assert_eq!(
            runtime.pending_tool_follow_ups.len(),
            super::MAX_PENDING_TOOL_FOLLOW_UPS
        );
        assert_ne!(
            runtime.pending_tool_follow_ups.front().unwrap().id(),
            first_id
        );
        assert_eq!(
            runtime.pending_tool_follow_ups.back().unwrap().id(),
            newest_id
        );
    }

    #[tokio::test]
    async fn tool_notification_policy_controls_follow_up_message_cadence() {
        for (policy, expected_operations) in [
            (
                ToolNotificationPolicy::Each,
                vec!["weather.current", "web.search"],
            ),
            (
                ToolNotificationPolicy::EachAndFinal,
                vec!["weather.current", "web.search", "core.tool_batch"],
            ),
        ] {
            let conversation_id = ConversationId::new();
            let model_calls = Arc::new(AtomicUsize::new(0));
            let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
                RuntimeConfig::default(),
                CoreServices::with_model(NotificationPolicyModel {
                    conversation_id,
                    policy,
                    calls: Arc::clone(&model_calls),
                }),
            )
            .expect("valid runtime");
            let arbiter = ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(all_capabilities())
                    .with_execution_timer(ExecutionTimer::Declared),
            );
            let port_calls = Arc::new(AtomicUsize::new(0));
            let port = ToolThenDeliveryPort {
                calls: Arc::clone(&port_calls),
            };

            runtime
                .process_event_with_planner_and_actions(
                    direct_message(conversation_id, PersonId::new()),
                    &arbiter,
                    &port,
                )
                .await
                .expect("tool request should execute");

            let queued_operations = runtime
                .pending_tool_follow_ups
                .iter()
                .map(|event| match event.kind() {
                    WorldEventKind::ToolCompleted(tool) => tool.operation.as_str(),
                    WorldEventKind::ToolFailed(tool) => tool.operation.as_str(),
                    _ => panic!("only tool follow-ups should be queued"),
                })
                .collect::<Vec<_>>();
            assert_eq!(queued_operations, expected_operations);
            assert!(
                runtime
                    .pending_tool_follow_ups
                    .iter()
                    .all(|event| { event.tool_notification_policy() == Some(policy) })
            );

            let expected_replies = expected_operations.len();
            for _ in 0..expected_replies {
                let outcome = runtime
                    .process_next_with_planner_and_actions(&arbiter, &port)
                    .await
                    .expect("tool follow-up should be queued")
                    .expect("tool follow-up should plan");
                assert!(matches!(
                    outcome,
                    PlannedProcessingOutcome::Planned { actions, .. }
                        if matches!(
                            actions.as_slice(),
                            [ActionResult::Executed {
                                outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                                ..
                            }]
                        )
                ));
            }
            assert!(runtime.pending_tool_follow_ups.is_empty());
            assert_eq!(model_calls.load(Ordering::SeqCst), expected_replies + 1);
            assert_eq!(port_calls.load(Ordering::SeqCst), expected_replies + 2);
        }
    }

    #[tokio::test]
    async fn mixed_tool_success_and_deferred_results_share_one_follow_up() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let model_calls = Arc::new(AtomicUsize::new(0));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(MixedOutcomeToolModel {
                conversation_id,
                expected_statuses: vec!["completed", "failed"],
                calls: Arc::clone(&model_calls),
            }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port_calls = Arc::new(AtomicUsize::new(0));
        let port = MixedToolPort {
            calls: Arc::clone(&port_calls),
        };

        let first = runtime
            .process_event_with_planner_and_actions(
                direct_message(conversation_id, sender),
                &arbiter,
                &port,
            )
            .await
            .expect("mixed tool turn should execute");
        assert!(matches!(
            first,
            PlannedProcessingOutcome::Planned { actions, .. }
                if actions.len() == 2
                    && matches!(
                        actions[0],
                        ActionResult::Executed {
                            outcome: ActionOutcome::Act(ActOutcome::ToolCompleted { .. }),
                            ..
                        }
                    )
                    && matches!(
                        actions[1],
                        ActionResult::Executed {
                            outcome: ActionOutcome::Deferred { .. },
                            ..
                        }
                    )
        ));
        assert_eq!(runtime.pending_tool_follow_ups.len(), 1);

        let second = runtime
            .process_next_with_planner_and_actions(&arbiter, &port)
            .await
            .expect("mixed result should be queued")
            .expect("mixed follow-up should plan");
        assert!(matches!(
            second,
            PlannedProcessingOutcome::Planned {
                actions,
                observation,
                ..
            } if observation.event_type == crate::EventType::ToolCompleted
                && matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                        ..
                    }]
                )
        ));
        assert!(runtime.pending_tool_follow_ups.is_empty());
        assert_eq!(model_calls.load(Ordering::SeqCst), 2);
        assert_eq!(port_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn all_failed_tool_results_still_share_one_follow_up() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let model_calls = Arc::new(AtomicUsize::new(0));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(MixedOutcomeToolModel {
                conversation_id,
                expected_statuses: vec!["failed", "failed"],
                calls: Arc::clone(&model_calls),
            }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port_calls = Arc::new(AtomicUsize::new(0));
        let port = AllFailedToolPort {
            calls: Arc::clone(&port_calls),
        };

        let first = runtime
            .process_event_with_planner_and_actions(
                direct_message(conversation_id, sender),
                &arbiter,
                &port,
            )
            .await
            .expect("all-failed tool turn should return actions");
        assert!(matches!(
            first,
            PlannedProcessingOutcome::Planned { actions, .. }
                if actions.len() == 2
                    && actions
                        .iter()
                        .all(|action| matches!(action, ActionResult::Failed { .. }))
        ));
        assert_eq!(runtime.pending_tool_follow_ups.len(), 1);

        let second = runtime
            .process_next_with_planner_and_actions(&arbiter, &port)
            .await
            .expect("all-failed result should be queued")
            .expect("all-failed follow-up should plan");
        assert!(matches!(
            second,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                        ..
                    }]
                )
        ));
        assert!(runtime.pending_tool_follow_ups.is_empty());
        assert_eq!(model_calls.load(Ordering::SeqCst), 2);
        assert_eq!(port_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn aggregated_tool_follow_up_is_structured_and_bounded() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let parent = direct_message(conversation_id, sender);
        let completed = WorldEvent::derived_from(
            &parent,
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                operation: "weather.current".to_owned(),
                output: "晴".repeat(crate::MAX_TOOL_RESULT_CHARS),
                requires_follow_up: true,
            }),
            8,
        )
        .expect("completed event");
        let failed = WorldEvent::derived_from(
            &parent,
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::ToolFailed(crate::ToolFailedEvent {
                operation: "web.search".to_owned(),
                error_category: "upstream_timeout".to_owned(),
                detail: "e".repeat(crate::MAX_TOOL_ERROR_DETAIL_CHARS),
                requires_follow_up: true,
            }),
            8,
        )
        .expect("failed event");
        let aggregate = aggregate_tool_follow_up_events(
            &parent,
            vec![completed.with_actor(sender), failed.with_actor(sender)],
            8,
        )
        .expect("aggregate event");
        assert_eq!(aggregate.actor(), Some(sender));
        assert!(aggregate.validate(8).is_ok());
        let WorldEventKind::ToolCompleted(tool) = aggregate.kind() else {
            panic!("aggregate must be a completed tool event");
        };
        assert_eq!(tool.operation, "core.tool_batch");
        assert!(tool.output.len() <= crate::MAX_TOOL_RESULT_BYTES);
        assert!(tool.output.chars().count() <= crate::MAX_TOOL_RESULT_CHARS);
        let payload: serde_json::Value =
            serde_json::from_str(&tool.output).expect("aggregate output JSON");
        let results = payload
            .get("results")
            .and_then(serde_json::Value::as_array)
            .expect("aggregate results");
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0]
                .get("operation")
                .and_then(serde_json::Value::as_str),
            Some("weather.current")
        );
        assert_eq!(
            results[0].get("status").and_then(serde_json::Value::as_str),
            Some("completed")
        );
        assert!(results[0].get("output").is_some());
        assert!(results[0].get("error").is_some());
        assert_eq!(
            results[1]
                .get("operation")
                .and_then(serde_json::Value::as_str),
            Some("web.search")
        );
        assert_eq!(
            results[1].get("status").and_then(serde_json::Value::as_str),
            Some("failed")
        );
        assert!(results[1].get("output").is_some());
        assert!(results[1].get("error").is_some());
    }

    #[test]
    fn single_tool_follow_up_is_normalized_to_utf8_byte_limits() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let parent = direct_message(conversation_id, sender);
        let valid = WorldEvent::derived_from(
            &parent,
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                operation: "weather.current".to_owned(),
                output: "晴".to_owned(),
                requires_follow_up: true,
            }),
            8,
        )
        .expect("valid tool event")
        .with_actor(sender);
        let valid_id = valid.id();
        let preserved = aggregate_tool_follow_up_events(&parent, vec![valid], 8)
            .expect("valid single completion should be preserved");
        assert_eq!(preserved.id(), valid_id);

        let oversized_completed = WorldEvent::derived_from(
            &parent,
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                operation: "x".repeat(2_000),
                output: "🌟".repeat(crate::MAX_TOOL_RESULT_CHARS + 1),
                requires_follow_up: true,
            }),
            8,
        )
        .expect("trace should derive even before payload normalization")
        .with_actor(sender);
        assert!(oversized_completed.validate(8).is_err());

        let completed = aggregate_tool_follow_up_events(&parent, vec![oversized_completed], 8)
            .expect("single completion should be normalized");
        assert_eq!(completed.actor(), Some(sender));
        completed
            .validate(8)
            .expect("normalized completion must validate");
        let WorldEventKind::ToolCompleted(tool) = completed.kind() else {
            panic!("completion kind must be preserved");
        };
        assert!(tool.operation.len() <= super::MAX_TOOL_OPERATION_BYTES);
        assert!(tool.output.len() <= crate::MAX_TOOL_RESULT_BYTES);
        assert!(tool.output.chars().count() <= crate::MAX_TOOL_RESULT_CHARS);

        let oversized_failed = WorldEvent::derived_from(
            &parent,
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::ToolFailed(crate::ToolFailedEvent {
                operation: "web.search".to_owned(),
                error_category: "🔥".repeat(128),
                detail: "🌟".repeat(crate::MAX_TOOL_ERROR_DETAIL_CHARS + 1),
                requires_follow_up: true,
            }),
            8,
        )
        .expect("trace should derive even before payload normalization");
        assert!(oversized_failed.validate(8).is_err());

        let failed = aggregate_tool_follow_up_events(&parent, vec![oversized_failed], 8)
            .expect("single failure should be normalized");
        failed
            .validate(8)
            .expect("normalized failure must validate");
        let WorldEventKind::ToolFailed(tool) = failed.kind() else {
            panic!("failure kind must be preserved");
        };
        assert!(tool.error_category.len() <= super::MAX_TOOL_ERROR_CATEGORY_BYTES);
        assert!(tool.detail.len() <= crate::MAX_TOOL_ERROR_DETAIL_BYTES);
        assert!(tool.detail.chars().count() <= crate::MAX_TOOL_ERROR_DETAIL_CHARS);
    }

    #[test]
    fn successful_duplicate_tool_action_does_not_become_a_false_failure() {
        let result = ActionResult::Rejected(ActionRejection::Duplicate {
            action_id: None,
            idempotency_key: "duplicate-tool".to_owned(),
            original_action_id: crate::ActionId::new(),
        });
        assert!(duplicate_action_already_succeeded(
            &result,
            Some(crate::executive::arbiter::AdmittedTerminal::Succeeded)
        ));
        assert!(!duplicate_action_already_succeeded(
            &result,
            Some(crate::executive::arbiter::AdmittedTerminal::Failed)
        ));
    }

    #[tokio::test]
    async fn tool_budget_is_exposed_and_enforced_per_root_trace() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let saw_tool_capability = Arc::new(Mutex::new(None));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(BudgetProbeModel {
                conversation_id,
                saw_tool_capability: Arc::clone(&saw_tool_capability),
            }),
        )
        .expect("valid runtime");
        let event = direct_message(conversation_id, sender);
        runtime
            .reserve_tool_actions(&event, super::MAX_TOOL_ACTIONS_PER_TRACE)
            .expect("preload the root trace budget");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port_calls = Arc::new(AtomicUsize::new(0));
        let port = CountingPort {
            calls: Arc::clone(&port_calls),
        };

        let result = runtime
            .process_event_with_planner_and_actions(event.clone(), &arbiter, &port)
            .await;
        assert!(matches!(
            result,
            Err(PlannerError::InvalidOutput(
                crate::PlannerOutputValidationError::ToolActionBudgetExceeded {
                    used,
                    requested: 1,
                    maximum,
                }
            )) if used == super::MAX_TOOL_ACTIONS_PER_TRACE
                && maximum == super::MAX_TOOL_ACTIONS_PER_TRACE
        ));
        assert_eq!(
            *saw_tool_capability.lock().expect("budget probe lock"),
            Some(false)
        );
        assert_eq!(port_calls.load(Ordering::SeqCst), 0);

        assert_eq!(
            runtime.tool_actions_used(&event),
            super::MAX_TOOL_ACTIONS_PER_TRACE
        );
    }

    /// 预检拒绝时**一次都不该碰端口**。
    ///
    /// 这条曾经还断言"Core 会通知端口释放它投机领走的票"。那套通知已经不在了（台账 §17）：
    /// 票由宿主自己领、自己带租期、过期自愈，Core 不再负责逐条路径通知——所以这里只钉
    /// 真正属于 Core 的那一半：状态更新失败时端口从未被调用。
    #[tokio::test]
    async fn rejected_preflight_never_dispatches_the_tool() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let event = direct_message(conversation_id, sender);
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ToolWithInvalidStateModel {
                conversation_id,
                foreign_conversation_id: ConversationId::new(),
            }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let port = ReleaseRecordingPort {
            calls: Arc::clone(&calls),
        };

        let result = runtime
            .process_event_with_planner_and_actions(event, &arbiter, &port)
            .await;

        assert!(matches!(
            result,
            Err(PlannerError::StateUpdate {
                kind: "set_topic",
                applied_before_failure: 0,
                ..
            })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "预检失败不该调度端口");
    }

    /// 端口失败仍然是**结构化结果**，而不是把整轮炸掉。
    #[tokio::test]
    async fn a_failed_port_action_stays_a_structured_result() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let event = direct_message(conversation_id, sender);
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionWithoutResolutionModel { conversation_id }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let outcome = runtime
            .process_event_with_planner_and_actions(event, &arbiter, &FailingReleaseRecordingPort)
            .await
            .expect("port failure should remain a structured action result");

        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(actions.as_slice(), [ActionResult::Failed { .. }])
        ));
    }

    /// 端口说"这次先不发"也是结构化结果：它既不冒充成功，也不冒充失败。
    #[tokio::test]
    async fn a_deferred_port_answer_stays_a_structured_result() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let event = direct_message(conversation_id, sender);
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionWithoutResolutionModel { conversation_id }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let outcome = runtime
            .process_event_with_planner_and_actions(event, &arbiter, &DeferredReleaseRecordingPort)
            .await
            .expect("deferred outcome should remain a structured action result");

        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Deferred { .. },
                        ..
                    }]
                )
        ));
    }

    #[test]
    fn every_noncompletion_tool_result_becomes_a_failed_batch_record() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let parent = direct_message(conversation_id, sender);
        let action = crate::ProposedAction::use_tool(
            "web.search",
            r#"{"query":"猫眼星云"}"#,
            crate::ActionScope::Conversation(conversation_id),
        )
        .expect("valid tool action")
        .with_actor(sender);
        let receipt = ActionReceipt {
            action_id: action.action_id(),
            idempotency_key: action.idempotency_key().map(ToOwned::to_owned),
            admitted_at: Utc::now(),
        };
        let results = [
            ActionResult::Executed {
                receipt: receipt.clone(),
                outcome: ActionOutcome::Deferred {
                    reason: "tool_turn_capability_missing".to_owned(),
                },
            },
            ActionResult::Failed {
                receipt,
                error: crate::ActionPortError::new("upstream_unavailable", true),
            },
            ActionResult::Rejected(ActionRejection::CapabilityUnavailable {
                action_id: action.action_id(),
                capability: crate::ActionCapability::Act,
            }),
            ActionResult::Noop,
        ];
        let failure_events = results
            .iter()
            .map(|result| {
                let event = tool_follow_up_event(&parent, &action, result, 8)
                    .expect("tool result should become a follow-up event");
                event.validate(8).expect("failure event must be valid");
                assert_eq!(event.actor(), Some(sender));
                let WorldEventKind::ToolFailed(tool) = event.kind() else {
                    panic!("noncompletion tool result must become ToolFailed");
                };
                assert_eq!(tool.operation, "web.search");
                assert!(tool.requires_follow_up);
                event
            })
            .collect::<Vec<_>>();

        let batch = aggregate_tool_follow_up_events(&parent, failure_events, 8)
            .expect("failed tool outcomes should aggregate");
        let WorldEventKind::ToolCompleted(tool) = batch.kind() else {
            panic!("a failed tool batch must use a completed envelope");
        };
        let payload: serde_json::Value =
            serde_json::from_str(&tool.output).expect("batch output must be JSON");
        let results = payload
            .get("results")
            .and_then(serde_json::Value::as_array)
            .expect("batch results");
        assert_eq!(results.len(), 4);
        assert!(results.iter().all(|result| result["status"] == "failed"));
        assert!(
            results
                .iter()
                .all(|result| result["operation"] == "web.search")
        );
    }

    #[test]
    fn full_budget_ledger_never_resets_an_existing_trace() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let mut runtime = CognitiveRuntime::new(RuntimeConfig::default())
            .expect("valid runtime")
            .1;
        let retained_root = direct_message(conversation_id, sender);
        runtime
            .reserve_tool_actions(&retained_root, 1)
            .expect("root budget should reserve");
        let pending = WorldEvent::derived_from(
            &retained_root,
            Utc::now(),
            retained_root.scope(),
            EventPriority::High,
            WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                operation: "web.search".to_owned(),
                output: "结果".to_owned(),
                requires_follow_up: true,
            }),
            8,
        )
        .expect("pending event should be valid");
        runtime.pending_tool_follow_ups.push_back(pending);

        for _ in 0..super::MAX_TOOL_TRACE_BUDGET_ENTRIES.saturating_sub(1) {
            let root = direct_message(conversation_id, sender);
            runtime
                .reserve_tool_actions(&root, 1)
                .expect("fresh root budget should reserve");
        }
        assert_eq!(
            runtime.tool_action_budget_by_trace.len(),
            super::MAX_TOOL_TRACE_BUDGET_ENTRIES
        );
        for _ in 0..8 {
            let new_root = direct_message(conversation_id, sender);
            assert_eq!(runtime.tool_actions_remaining(&new_root), 0);
            assert!(matches!(
                runtime.reserve_tool_actions(&new_root, 1),
                Err(PlannerError::InvalidOutput(
                    crate::PlannerOutputValidationError::ToolActionBudgetExceeded {
                        used,
                        requested: 1,
                        maximum,
                    }
                )) if used == super::MAX_TOOL_ACTIONS_PER_TRACE
                    && maximum == super::MAX_TOOL_ACTIONS_PER_TRACE
            ));
        }

        // Overflow attempts neither evict nor reset the retained root. It can
        // still consume exactly the remainder of its original allowance.
        assert_eq!(runtime.tool_actions_used(&retained_root), 1);
        runtime
            .reserve_tool_actions(
                &retained_root,
                super::MAX_TOOL_ACTIONS_PER_TRACE.saturating_sub(1),
            )
            .expect("tracked root should retain its remaining budget");
        assert_eq!(
            runtime.tool_actions_used(&retained_root),
            super::MAX_TOOL_ACTIONS_PER_TRACE
        );
        assert!(
            runtime
                .tool_action_budget_by_trace
                .contains_key(&retained_root.trace().root_event_id())
        );
        assert_eq!(
            runtime.tool_action_budget_by_trace.len(),
            super::MAX_TOOL_TRACE_BUDGET_ENTRIES
        );
        assert_eq!(
            runtime.tool_action_budget_by_trace.len(),
            runtime.tool_action_budget_order.len()
        );
    }

    #[test]
    fn completed_roots_release_budget_capacity_without_resetting_late_children() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let mut runtime = CognitiveRuntime::new(RuntimeConfig::default())
            .expect("valid runtime")
            .1;

        // Sequentially completed traces can reuse the bounded ledger instead
        // of permanently exhausting it after 1024 independent requests.
        for _ in 0..(super::MAX_TOOL_TRACE_BUDGET_ENTRIES + 32) {
            let root = direct_message(conversation_id, sender);
            runtime
                .reserve_tool_actions(&root, 1)
                .expect("fresh root should reserve");
            runtime.release_tool_budget_root_if_terminal(root.trace().root_event_id());
            assert!(runtime.tool_action_budget_by_trace.is_empty());
            assert!(runtime.tool_action_budget_order.is_empty());
        }

        // A queued descendant pins the root until it is consumed.
        let active_root = direct_message(conversation_id, sender);
        runtime
            .reserve_tool_actions(&active_root, 1)
            .expect("active root should reserve");
        let late_child = WorldEvent::derived_from(
            &active_root,
            Utc::now(),
            active_root.scope(),
            EventPriority::High,
            WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                operation: "calculator".to_owned(),
                output: "2".to_owned(),
                requires_follow_up: true,
            }),
            8,
        )
        .expect("child event should be valid");
        runtime
            .pending_tool_follow_ups
            .push_back(late_child.clone());
        runtime.release_tool_budget_root_if_terminal(active_root.trace().root_event_id());
        assert!(
            runtime
                .tool_action_budget_by_trace
                .contains_key(&active_root.trace().root_event_id())
        );

        runtime.pending_tool_follow_ups.pop_front();
        runtime.release_tool_budget_root_if_terminal(active_root.trace().root_event_id());
        assert!(
            !runtime
                .tool_action_budget_by_trace
                .contains_key(&active_root.trace().root_event_id())
        );

        // Neither a root replay nor a delayed child can recreate the released
        // cumulative budget.
        assert_eq!(runtime.tool_actions_remaining(&active_root), 0);
        assert!(matches!(
            runtime.reserve_tool_actions(&active_root, 1),
            Err(PlannerError::InvalidOutput(
                crate::PlannerOutputValidationError::ToolActionBudgetExceeded { .. }
            ))
        ));
        assert_eq!(runtime.tool_actions_remaining(&late_child), 0);
        assert!(matches!(
            runtime.reserve_tool_actions(&late_child, 1),
            Err(PlannerError::InvalidOutput(
                crate::PlannerOutputValidationError::ToolActionBudgetExceeded { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn tool_follow_up_can_invoke_another_tool_with_actor_context() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let model_calls = Arc::new(AtomicUsize::new(0));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ToolFollowUpModel {
                conversation_id,
                calls: Arc::clone(&model_calls),
                recurse_on_result: true,
            }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port_calls = Arc::new(AtomicUsize::new(0));
        let port = ToolThenDeliveryPort {
            calls: Arc::clone(&port_calls),
        };

        runtime
            .process_event_with_planner_and_actions(
                direct_message(conversation_id, sender),
                &arbiter,
                &port,
            )
            .await
            .expect("first tool request should execute");
        assert!(matches!(
            runtime
                .pending_tool_follow_ups
                .front()
                .map(WorldEvent::kind),
            Some(WorldEventKind::ToolCompleted(_))
        ));
        assert_eq!(
            runtime
                .pending_tool_follow_ups
                .front()
                .and_then(WorldEvent::actor),
            Some(sender)
        );
        let follow_up = runtime
            .process_next_with_planner_and_actions(&arbiter, &port)
            .await
            .expect("tool result should be queued");
        assert!(matches!(
            follow_up,
            Ok(PlannedProcessingOutcome::Planned {
                actions,
                ..
            }) if matches!(
                actions.as_slice(),
                [ActionResult::Executed {
                    outcome: ActionOutcome::Act(ActOutcome::ToolCompleted { .. }),
                    ..
                }]
            )
        ));
        let final_follow_up = runtime
            .process_next_with_planner_and_actions(&arbiter, &port)
            .await
            .expect("second tool result should be queued")
            .expect("final reply planning should succeed");
        assert!(matches!(
            final_follow_up,
            PlannedProcessingOutcome::Planned {
                actions,
                ..
            } if matches!(
                actions.as_slice(),
                [ActionResult::Executed {
                    outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                    ..
                }]
            )
        ));
        assert!(runtime.pending_tool_follow_ups.is_empty());
        assert_eq!(model_calls.load(Ordering::SeqCst), 3);
        assert_eq!(port_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn planning_only_does_not_resolve_a_due_open_loop_before_delivery() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");

        let outcome = runtime
            .process_event_with_planner(due_event(conversation_id, open_loop_id))
            .await
            .expect("planning should succeed");

        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { plan, .. }
                if plan.intents.len() == 1 && plan.state_updates.len() == 1
        ));
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty(),
            "planning without delivery must leave the due item open"
        );
    }

    #[tokio::test]
    async fn due_open_loop_owner_is_verified_before_planning_or_delivery() {
        let event_person = PersonId::new();
        let foreign_person = PersonId::new();
        let open_loop_id = OpenLoopId::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Person(foreign_person),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(CountingModel {
                calls: calls.clone(),
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Person {
                person_id: event_person,
            },
            EventPriority::High,
            WorldEventKind::ProspectiveMemoryDue(crate::ProspectiveMemoryEvent { open_loop_id }),
        );

        assert!(matches!(
            runtime.process_event_with_planner(event).await,
            Err(PlannerError::StateUpdate {
                kind: "resolve_open_loop",
                applied_before_failure: 0,
                ..
            })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn due_open_loop_resolves_only_after_a_delivered_action() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let failed = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &FailingActionPort,
            )
            .await
            .expect("a port failure is represented as an action result");
        assert!(matches!(
            failed,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(actions.as_slice(), [ActionResult::Failed { .. }])
        ));
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty(),
            "failed delivery must not resolve the due item"
        );

        runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &FakeActionPort,
            )
            .await
            .expect("delivered action should close the due item");
        assert_eq!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[open_loop_id]
        );
    }

    #[tokio::test]
    async fn indeterminate_due_delivery_is_unscheduled_without_claiming_success() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let port = IndeterminateActionPort {
            calls: calls.clone(),
        };

        let first = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("indeterminate delivery should remain a structured terminal outcome");
        assert!(matches!(
            first,
            PlannedProcessingOutcome::Planned {
                ref actions,
                ref feedback,
                ..
            } if matches!(
                actions.as_slice(),
                [ActionResult::Executed {
                    outcome: ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate { .. }),
                    ..
                }]
            ) && feedback.iter().all(|item| {
                item.event_type != crate::EventType::ActionSucceeded
                    && item.event_type != crate::EventType::MessageSent
            }) && feedback
                .iter()
                .any(|item| item.event_type == crate::EventType::ActionFailed)
        ));
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty()
        );
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .as_slice(),
            &[(open_loop_id, None)]
        );

        let replay = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("an indeterminate duplicate should retry only the unschedule transition");
        assert!(matches!(
            replay,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Rejected(ActionRejection::Duplicate { .. })]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .as_slice(),
            &[(open_loop_id, None), (open_loop_id, None)]
        );
    }

    #[tokio::test]
    async fn indeterminate_due_delivery_is_unscheduled_without_a_resolve_proposal() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionWithoutResolutionModel { conversation_id })
                .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));

        let outcome = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &IndeterminateActionPort {
                    calls: calls.clone(),
                },
            )
            .await
            .expect("terminal delivery must close the scheduler lease independently of the plan");
        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate { .. }),
                        ..
                    }]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .as_slice(),
            &[(open_loop_id, None)]
        );
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn non_retryable_due_port_failure_is_unscheduled_and_not_dispatched_again() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let port = TerminalFailingActionPort {
            calls: calls.clone(),
        };

        let first = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("non-retryable adapter failure should remain structured");
        assert!(matches!(
            first,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Failed {
                        error: crate::ActionPortError {
                            retryable: false,
                            ..
                        },
                        ..
                    }]
                )
        ));

        let replay = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("terminal duplicate should only repeat the unschedule transition");
        assert!(matches!(
            replay,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Rejected(ActionRejection::Duplicate { .. })]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .as_slice(),
            &[(open_loop_id, None), (open_loop_id, None)]
        );
    }

    #[tokio::test]
    async fn due_reach_out_route_rejections_are_terminal_and_unscheduled() {
        for resolution_failed in [false, true] {
            let person_id = PersonId::new();
            let open_loop_id = OpenLoopId::new();
            let open_loops = Arc::new(TestOpenLoopStore::with_visible(
                open_loop_id,
                Owner::Person(person_id),
            ));
            let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
                RuntimeConfig::default(),
                CoreServices::with_model(DueReachOutModel {
                    person_id,
                    open_loop_id,
                })
                .with_open_loops(open_loops.clone()),
            )
            .expect("valid runtime");
            let arbiter = ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(all_capabilities())
                    .with_execution_timer(ExecutionTimer::Declared),
            )
            .with_delivery_resolver(Arc::new(RejectingDeliveryResolver { resolution_failed }));
            let calls = Arc::new(AtomicUsize::new(0));
            let event = WorldEvent::new(
                Utc::now(),
                EventScope::Person { person_id },
                EventPriority::High,
                WorldEventKind::ProspectiveMemoryDue(crate::ProspectiveMemoryEvent {
                    open_loop_id,
                }),
            );

            let outcome = runtime
                .process_event_with_planner_and_actions(
                    event,
                    &arbiter,
                    &CountingDeliveredActionPort {
                        calls: calls.clone(),
                    },
                )
                .await
                .expect("route rejection should remain a structured terminal outcome");

            assert!(matches!(
                outcome,
                PlannedProcessingOutcome::Planned { actions, .. }
                    if if resolution_failed {
                        matches!(
                            actions.as_slice(),
                            [ActionResult::Rejected(
                                ActionRejection::DeliveryResolutionFailed { .. }
                            )]
                        )
                    } else {
                        matches!(
                            actions.as_slice(),
                            [ActionResult::Rejected(ActionRejection::TargetUnavailable { .. })]
                        )
                    }
            ));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                open_loops
                    .deferred
                    .lock()
                    .expect("open-loop defer recorder lock")
                    .as_slice(),
                &[(open_loop_id, None)]
            );
            assert!(
                open_loops
                    .resolved
                    .lock()
                    .expect("open-loop recorder lock")
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn due_tool_failure_is_unscheduled_and_not_dispatched_again() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let port = ToolFailedActionPort {
            calls: calls.clone(),
        };

        let first = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("tool failure should remain a structured terminal outcome");
        assert!(matches!(
            first,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Act(ActOutcome::ToolFailed { .. }),
                        ..
                    }]
                )
        ));

        let replay = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("terminal tool duplicate should only repeat the unschedule transition");
        assert!(matches!(
            replay,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Rejected(ActionRejection::Duplicate { .. })]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .as_slice(),
            &[(open_loop_id, None), (open_loop_id, None)]
        );
    }

    #[tokio::test]
    async fn a_successful_tool_never_closes_a_due_open_loop_before_anything_is_sent() {
        // 失败那一侧早有测试（工具失败 → 不排期），成功这一侧一直没有。工具成功
        // **不是**投递成功：它之后还有一轮可见回复，提醒要等那一轮真的发出去才算
        // 办完；把工具成功当成办完，会在什么都没发出去的时候就结掉线索。
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let port = CountingPort {
            calls: calls.clone(),
        };

        let outcome = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("a successful tool turn is a structured outcome");
        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Act(ActOutcome::ToolCompleted { .. }),
                        ..
                    }]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop resolve recorder lock")
                .is_empty(),
            "工具成功不得结掉这条到期线索：这一轮还什么都没发出去"
        );
        // 与"投递失败"同一条恢复路径：线索保持打开、但不再自动排期。
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .as_slice(),
            &[(open_loop_id, None)]
        );
    }

    #[tokio::test]
    async fn a_mid_turn_cancellation_keeps_the_actions_that_already_went_out() {
        // 回合中途被顶替（自主续聊的租约失效）时，前面那几条可能已经真的发出去了。
        // 此前这条路返回全空的 plan + actions，宿主于是把一条已经在网上的消息记成
        // "她没说话"（record_silent_turn），投递登记与撤回联动一起丢。
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueMultiActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port = FakeActionPort;
        // 守卫一共问三次就轮到第一条气泡：观察后一次、计划后一次、每条动作前一次。
        // 放行前三次（含第一条），在第二条之前失效。
        let checks = Arc::new(AtomicUsize::new(0));
        let guard = {
            let checks = Arc::clone(&checks);
            move || checks.fetch_add(1, Ordering::SeqCst) < 3
        };

        let outcome = runtime
            .process_event_with_planner_and_actions_guarded(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
                &guard,
            )
            .await
            .expect("cancellation stays a structured outcome");
        let PlannedProcessingOutcome::Planned { plan, actions, .. } = outcome else {
            panic!("expected a planned outcome");
        };
        assert_eq!(
            actions.len(),
            1,
            "已经执行过的那一条必须留在结果里，不能被丢掉"
        );
        assert_eq!(
            plan.intents.len(),
            actions.len(),
            "返回的意图前缀与已执行的动作必须一一对应（宿主按 zip 消费）"
        );
        assert!(
            plan.state_updates.is_empty(),
            "被顶替的回合不再写状态：未执行部分连同状态更新一起丢掉"
        );
    }

    /// 被顶掉的回合：**没发出去的工具预期必须撤回**。
    ///
    /// 计划在派发之前就登记了"我叫了工具、它应该回话"。这一轮随后被守卫顶掉、
    /// 那个工具一次都没被调用——预期若留在账上，到点会以 `Expired` 收场，被
    /// `CalibrationOutcome` 记成"这个工具不准"，于是**一次取消弄坏了她的工具
    /// 名声，尽管工具从没被调用过**。这正是"不要让一次工具失败直接降低自信"
    /// 要防的事，而这里连失败都算不上。
    /// 一次状态迁移可以被观察：运行时留下最近几次的一行摘要，而且它**说得出**
    /// 这一条事件把注意力判成了什么、把工作状态推到了第几版。
    #[tokio::test]
    async fn a_state_transition_is_observable_through_the_runtime() {
        let (_handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        let conversation_id = ConversationId::new();
        let event = message(conversation_id, PersonId::new(), ConversationKind::Direct);
        let event_id = event.id();
        let attention = runtime.attention.evaluate(&event);

        assert!(runtime.recent_transitions().is_empty(), "还没跑过任何事件");
        let ProcessingOutcome::Observed(observation) = runtime.process_event(event) else {
            panic!("a well-formed event must be observed");
        };
        assert_eq!(observation.event_id, event_id);

        let log = runtime.recent_transitions();
        assert_eq!(log.len(), 1, "一条事件留下一条迁移摘要：{log:?}");
        let summary = &log[0];
        assert!(
            summary.contains("attention") && summary.contains("working"),
            "摘要要说清改了哪两样：{summary}"
        );
        assert!(
            summary.contains(&format!("{:?}", attention.disposition)),
            "摘要要写出知觉给的那一档：{summary}"
        );
        assert_eq!(
            runtime.cognitive_state().last_attention(),
            Some(attention.disposition),
            "聚合里的最近一次判定必须与知觉一致"
        );
        assert_eq!(
            runtime.cognitive_state().working().global_version(),
            observation.state.global_version,
            "交给宿主的那份更新与聚合里的版本必须是同一个"
        );
        assert_eq!(runtime.cognitive_state().load().transitions(), 1);
    }

    #[tokio::test]
    async fn a_cancelled_turn_withdraws_the_tool_expectations_it_never_dispatched() {
        let turn = cancelled_turn_with_two_tools(2).await;
        assert_eq!(turn.checks, 3, "守卫问三次就该停在这里");
        assert_eq!(turn.actions, 0, "这一轮一条动作都没发出去");
        assert!(
            turn.pending_tools.is_empty(),
            "没发出去的工具预期必须被撤回，不能留着等它到点变成'工具不准'：{:?}",
            turn.pending_tools
        );
    }

    /// 中途被顶掉：**已经派发过的那条也不留**。
    ///
    /// 与上一条合起来是两条时刻（一条都没派发 / 派发了一条之后），结论同一条：
    /// 被顶掉的回合不留悬空预期。已派发那几步的结果事件此时还压在
    /// `tool_follow_up_events` 里、随早退一起丢掉，所以那条预期同样永远等不到
    /// 答案——留着它只是让账上多一条谁也满足不了的条目。
    #[tokio::test]
    async fn a_mid_turn_cancellation_leaves_no_dangling_expectation() {
        let turn = cancelled_turn_with_two_tools(3).await;
        assert_eq!(turn.checks, 4, "守卫问四次就该停在第二条");
        assert_eq!(turn.actions, 1, "第一条已经发出去了");
        assert!(
            turn.pending_tools.is_empty(),
            "这一轮作废，预期整轮收回：{:?}",
            turn.pending_tools
        );
    }

    /// 中途被顶掉时，**返回给宿主的计划必须带上"已经派发出去的那一段前缀"**。
    ///
    /// 这是上面那条测试的盲区：它只数了 `actions`，而 `actions` 与 `plan.intents`
    /// 是两份数据。生产代码里这两行是配套的（`intents: plan.intents[..intent_index]`
    /// 与 `actions` 取同一条前缀），但宿主判"她这一轮说过话没有"看的是 **plan**
    /// （`record_silent_turn` 读的是计划的处置与意图），不是 actions。
    ///
    /// 把 `intents` 那行改回 `Vec::new()`，上面那条测试**照样全绿**——这一格就是
    /// 评审说的"中途取消的回归网只盯工具预期"。所以这里把三件事一起钉住：
    /// 前缀还在、处置是沉默（这一轮结束）、没执行的部分连同状态更新一起丢干净。
    #[tokio::test]
    async fn a_mid_turn_cancellation_returns_the_prefix_it_already_delivered() {
        let turn = cancelled_turn_with_two_tools(3).await;
        assert_eq!(turn.actions, 1, "前提：第一条已经发出去了");
        assert_eq!(
            turn.plan_intents, 1,
            "已经发出去的那条意图必须留在返回的计划里：宿主靠它认出这一轮不是沉默，\
             否则一条已经在网上的消息会被记成「她没说话」（`record_silent_turn`）"
        );
        assert_eq!(
            turn.plan_disposition,
            crate::DecisionDisposition::Silent,
            "这一轮到此为止，剩下的不再执行"
        );
    }

    /// 计划里**每一条**工具调用都要有自己的预期，不能只有第一条。
    ///
    /// 控制器的契约是"一个动作最多预测一件事"（`register_expectation_for_scope`
    /// 按 `(source_action_id, scope)` 去重）。整份计划共用一个 id 时，第二条及其
    /// 之后的工具调用会被静默拒收：没有预期，于是它们**失败得再离谱也不产生预测
    /// 误差、不进校准、不进情绪**——而多动作计划里最该被盯住的恰恰是后面那几条。
    ///
    /// 判据直接看**账上挂着谁**：这一轮的工具结果还在队列里没被消费，所以两条
    /// 预期都该还挂着。只有第一条挂着，就说明第二条根本没被预测过。
    #[tokio::test]
    async fn every_tool_call_in_a_plan_gets_its_own_prediction() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueTwoToolModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );

        runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &EchoingActPort,
            )
            .await
            .expect("a full turn should complete");

        let mut predicted = runtime
            .executive()
            .snapshot()
            .pending_expectations
            .iter()
            .filter_map(|expectation| match &expectation.expected_event {
                crate::executive::ExpectedEventPattern::ToolCompleted { operation } => {
                    Some(operation.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        predicted.sort();
        assert_eq!(
            predicted,
            vec!["step.one".to_owned(), "step.two".to_owned()],
            "计划里每一条工具调用都要有自己的预期，不能只有第一条"
        );
    }

    /// 一轮"两个工具动作 + 守卫在第 `allow` 次询问后失效"的回合跑完之后，
    /// 这一轮真正发生了什么。
    struct CancelledTurn {
        /// 守卫被问了几次。
        checks: usize,
        /// 真正派发出去的动作数。
        actions: usize,
        /// 结算之后还挂在账上的工具预期（按工具名排序）。
        pending_tools: Vec<String>,
        /// 返回给宿主的计划里**还留着**的意图数——也就是"已经派发出去的那一段前缀"。
        /// 宿主靠它决定这一轮算"她说过话"还是"她沉默"（`record_silent_turn`）。
        plan_intents: usize,
        /// 返回给宿主的计划处置。
        plan_disposition: crate::DecisionDisposition,
    }

    /// 跑这样一轮。守卫的询问次序是固定的：观察后一次、计划后一次、每条动作前
    /// 一次。所以 `allow = 2` 是"计划完就失效"（第一条动作之前），`allow = 3`
    /// 是"放行第一条、在第二条之前失效"。
    async fn cancelled_turn_with_two_tools(allow: usize) -> CancelledTurn {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueTwoToolModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port = FakeActionPort;
        let checks = Arc::new(AtomicUsize::new(0));
        let guard = {
            let checks = Arc::clone(&checks);
            move || checks.fetch_add(1, Ordering::SeqCst) < allow
        };
        let outcome = runtime
            .process_event_with_planner_and_actions_guarded(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
                &guard,
            )
            .await
            .expect("cancellation stays a structured outcome");
        let PlannedProcessingOutcome::Planned { plan, actions, .. } = &outcome else {
            panic!("expected a planned outcome");
        };
        // 撤回与到期都会把条目从待办里摘掉，所以"还挂着哪些工具"就是
        // "哪几条被留下了"。必须在 runtime 还活着的时候读。
        let mut pending_tools = runtime
            .executive()
            .snapshot()
            .pending_expectations
            .iter()
            .filter_map(|expectation| match &expectation.expected_event {
                crate::executive::ExpectedEventPattern::ToolCompleted { operation } => {
                    Some(operation.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        pending_tools.sort();
        CancelledTurn {
            checks: checks.load(Ordering::SeqCst),
            actions: actions.len(),
            pending_tools,
            plan_intents: plan.intents.len(),
            plan_disposition: plan.disposition,
        }
    }

    #[tokio::test]
    async fn one_indeterminate_action_unschedules_a_multi_action_due_loop() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueMultiActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));

        let outcome = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &DeliverThenIndeterminatePort {
                    calls: calls.clone(),
                },
            )
            .await
            .expect("mixed terminal delivery outcomes should be represented");
        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [
                        ActionResult::Executed {
                            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                            ..
                        },
                        ActionResult::Executed {
                            outcome: ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate { .. }),
                            ..
                        }
                    ]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty()
        );
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .as_slice(),
            &[(open_loop_id, None)]
        );
    }

    #[tokio::test]
    async fn delivered_due_replay_retries_resolution_without_redelivery() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_resolve_failures(
            open_loop_id,
            Owner::Conversation(conversation_id),
            1,
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let port = CountingDeliveredActionPort {
            calls: calls.clone(),
        };

        assert!(matches!(
            runtime
                .process_event_with_planner_and_actions(
                    due_event(conversation_id, open_loop_id),
                    &arbiter,
                    &port,
                )
                .await,
            Err(PlannerError::StateUpdate {
                kind: "resolve_open_loop",
                ..
            })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let replay = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("a duplicate delivered action should retry resolution");
        assert!(matches!(
            replay,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Rejected(ActionRejection::Duplicate { .. })]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[open_loop_id, open_loop_id]
        );
    }

    #[tokio::test]
    async fn failed_due_delivery_releases_the_key_for_a_real_retry() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let port = FailOnceActionPort {
            calls: calls.clone(),
        };

        let first = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("port failures remain structured action results");
        assert!(matches!(
            first,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(actions.as_slice(), [ActionResult::Failed { .. }])
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let second = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("a failed delivery must be dispatched again");
        assert!(matches!(
            second,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [ActionResult::Executed {
                        outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                        ..
                    }]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[open_loop_id]
        );
    }

    #[tokio::test]
    async fn due_open_loop_waits_for_every_required_delivery() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueMultiActionModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let port = FailSecondActionOncePort {
            calls: calls.clone(),
        };

        let first = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("delivery failures remain structured action results");
        assert!(matches!(
            first,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [
                        ActionResult::Executed {
                            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                            ..
                        },
                        ActionResult::Failed { .. }
                    ]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty(),
            "one successful intent must not hide a later failed delivery"
        );

        let replay = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &port,
            )
            .await
            .expect("only the failed intent should be dispatched again");
        assert!(matches!(
            replay,
            PlannedProcessingOutcome::Planned { actions, .. }
                if matches!(
                    actions.as_slice(),
                    [
                        ActionResult::Rejected(ActionRejection::Duplicate { .. }),
                        ActionResult::Executed {
                            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                            ..
                        }
                    ]
                )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[open_loop_id]
        );
    }

    #[tokio::test]
    async fn due_delivery_does_not_resolve_without_a_planner_state_update() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DueActionWithoutResolutionModel { conversation_id })
                .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );

        runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &FakeActionPort,
            )
            .await
            .expect("the action can be delivered while the loop stays open");
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty()
        );
    }

    /// 一轮里"投递成功 + 工具失败"同时发生时，**只看投递那一条**。
    ///
    /// 这一格以前没有测试守：`due_terminal_non_success` 在判"这个动作是不是送到人
    /// 面前"**之前**就被置位，于是一个失败的工具会把一条**已经送到人面前**的提醒
    /// 判成"这轮没办成"——线索不结案、租约被关掉，而人其实已经收到提醒了。
    /// 工具结果不是投递结果，两个轴必须分开判。
    #[tokio::test]
    async fn a_failed_tool_does_not_undo_a_delivered_reminder() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(DeliveredReplyThenFailedToolModel {
                conversation_id,
                open_loop_id,
            })
            .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let calls = Arc::new(AtomicUsize::new(0));

        let outcome = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &DeliveredExpressionThenFailedToolPort {
                    calls: calls.clone(),
                },
            )
            .await
            .expect("a mixed round is still a structured outcome");

        // 两个动作都真的派发过：投递成功，工具失败。
        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { actions, .. }
                if actions.len() == 2
                    && matches!(
                        actions.first(),
                        Some(ActionResult::Executed {
                            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                            ..
                        })
                    )
                    && matches!(
                        actions.get(1),
                        Some(ActionResult::Executed {
                            outcome: ActionOutcome::Act(ActOutcome::ToolFailed { .. }),
                            ..
                        })
                    )
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // 提醒**已经送到人面前**了 ⇒ 结案。工具的失败是另一条轴上的事。
        assert_eq!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[open_loop_id],
            "投递成功就该结案：工具失败不能把已送达的提醒判成没办成"
        );
        assert!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .is_empty(),
            "已经送达的提醒不该被重排或关掉租约"
        );
    }

    /// 模型这一轮决定沉默、却顺手提了 `ResolveOpenLoop`：**不许当场结案**。
    ///
    /// 计划里一个实际动作都没有，就意味着这一轮**一个字都没送到人面前**。以前
    /// 只有"计划里还有非 Noop 意图"时才把结案推迟到投递结果，于是这条路径当场把
    /// 线索 `resolve` 掉：人从没收到提醒，线索却被标成办完了。
    #[tokio::test]
    async fn a_silent_round_never_resolves_a_due_reminder_it_did_not_deliver() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(SilentResolveDueModel { open_loop_id })
                .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let outcome = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &arbiter,
                &FakeActionPort,
            )
            .await
            .expect("a silent round is still a structured outcome");

        // 这一轮**什么也没真的做**：没有一个动作被派发出去。
        assert!(matches!(
            outcome,
            PlannedProcessingOutcome::Planned { ref actions, .. }
                if !actions
                    .iter()
                    .any(|result| matches!(result, ActionResult::Executed { .. }))
        ));
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty(),
            "什么都没送出去的一轮不能把提醒标成办完"
        );
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop defer recorder lock")
                .as_slice(),
            &[(open_loop_id, None)],
            "没送达就该按既定政策关掉调度租约、把线索留在打开状态"
        );
    }

    #[test]
    fn due_idempotency_keys_are_stable_and_distinguish_intent_positions() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();
        let event = due_event(conversation_id, open_loop_id);
        let mut first =
            crate::ProposedAction::send_message(conversation_id, MessageContent::text("first"))
                .expect("valid action");
        let mut second =
            crate::ProposedAction::send_message(conversation_id, MessageContent::text("second"))
                .expect("valid action");

        // 走**生产那条派生**（`planned_action_idempotency_key`），不在这里手搓一份：
        // 这条测试以前自带一个 `format!("open-loop:...")` 的副本，副本与生产漂开
        // 之后测试仍然全绿。
        apply_planned_action_idempotency(&mut first, &event, 0).expect("valid metadata");
        apply_planned_action_idempotency(&mut second, &event, 1).expect("valid metadata");

        assert_eq!(
            first.idempotency_key(),
            Some(format!("open-loop:{open_loop_id}:delivery:0").as_str())
        );
        assert_eq!(
            second.idempotency_key(),
            Some(format!("open-loop:{open_loop_id}:delivery:1").as_str())
        );
        assert_ne!(first.idempotency_key(), second.idempotency_key());
    }

    /// **同一条线索的键在两次触发之间是稳定的。**
    ///
    /// 宿主每次轮询都会 `WorldEvent::new` 现造一条到期事件；如果键里带上
    /// `event.id()`，"容量丢弃后重试"与"租约过期后被 reopen"就会各自再送一遍，
    /// 变成对方收到重复提醒。这条测试钉住"键不随时间/事件变化"。
    #[test]
    fn a_due_key_stays_stable_across_two_firings_of_the_same_open_loop() {
        let conversation_id = ConversationId::new();
        let open_loop_id = OpenLoopId::new();

        let key = |event: &WorldEvent| {
            let mut action =
                crate::ProposedAction::send_message(conversation_id, MessageContent::text("x"))
                    .expect("valid action");
            apply_planned_action_idempotency(&mut action, event, 0).expect("valid metadata");
            action
                .idempotency_key()
                .expect("key was applied")
                .to_owned()
        };

        assert_eq!(
            key(&due_event(conversation_id, open_loop_id)),
            key(&due_event(conversation_id, open_loop_id)),
            "键必须只跟着 (线索, 意图序号) 走，否则重放会变成第二次可见投递"
        );
    }

    #[test]
    fn ordinary_action_key_matches_the_public_planner_helper() {
        let conversation_id = ConversationId::new();
        let event_id = EventId::new();
        let mut action =
            crate::ProposedAction::send_message(conversation_id, MessageContent::text("reply"))
                .expect("valid action");

        apply_event_action_idempotency(&mut action, event_id, 0).expect("valid metadata");

        assert_eq!(
            action.idempotency_key(),
            Some(crate::event_action_idempotency_key(event_id, 0).as_str())
        );
    }

    #[tokio::test]
    async fn planner_context_thoughts_use_the_loaded_person_affect() {
        let person_id = PersonId::new();
        let affects = Arc::new(RoundTripAffectStore::default());
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel)
                .with_affect(affects.clone())
                .with_memory(Arc::new(TestMemoryStore::default())),
        )
        .expect("valid runtime");
        let intense = AffectState {
            valence: 0.9,
            ..AffectState::default()
        };
        for (stored, stale, expected) in [
            (intense, AffectState::default(), true),
            (AffectState::default(), intense, false),
        ] {
            affects.set(person_id, stored);
            runtime.cognitive.hydrate_affect(stale);
            let input = runtime
                .planner_input_with_context(direct_message(ConversationId::new(), person_id))
                .await;
            assert_eq!(input.affect, stored);
            assert_eq!(
                input
                    .thoughts
                    .iter()
                    .any(|thought| thought.source() == crate::ThoughtSource::Affect),
                expected,
                "thoughts must use this person's snapshot, not the preceding turn's affect"
            );
        }
    }

    #[tokio::test]
    async fn planner_turns_hydrate_person_state_before_readers() {
        for with_actions in [false, true] {
            let known_person = PersonId::new();
            let affects = Arc::new(RoundTripAffectStore::default());
            let relations = Arc::new(RoundTripRelationStore::default());
            let affect = AffectState {
                valence: 0.9,
                ..AffectState::default()
            };
            let relation = RelationState {
                familiarity: 0.7,
                ..RelationState::new(known_person)
            };
            affects.set(known_person, affect);
            relations.set(relation);
            let (model, _, seen) = RecordingModel::new();
            let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
                RuntimeConfig::default(),
                CoreServices::with_model(model)
                    .with_affect(affects.clone())
                    .with_relations(relations.clone()),
            )
            .expect("valid runtime");
            let arbiter = ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(all_capabilities())
                    .with_execution_timer(ExecutionTimer::Declared),
            );
            for person in [known_person, PersonId::new(), known_person] {
                let event = direct_message(ConversationId::new(), person);
                let WorldEventKind::MessageReceived(message) = event.kind() else {
                    unreachable!("message fixture");
                };
                let expected = crate::evolve_interaction_state(
                    message,
                    relations.get(person),
                    affects.get(person).unwrap_or_default(),
                );
                let result = if with_actions {
                    runtime
                        .process_event_with_planner_and_actions(
                            event,
                            &arbiter,
                            &ImmediateActionPort,
                        )
                        .await
                } else {
                    runtime.process_event_with_planner(event).await
                };
                assert!(matches!(
                    result,
                    Ok(PlannedProcessingOutcome::Planned { .. })
                ));
                let inputs = seen.lock().expect("recorded inputs");
                let input = inputs.last().expect("planner was called");
                assert_eq!(input.affect, expected.affect);
                assert_eq!(input.relation, Some(expected.relation));
                assert_eq!(runtime.cognitive.affect(), input.affect);
                assert_eq!(runtime.cognitive.relation(), input.relation);
                assert_eq!(
                    runtime.cognitive.person_owner(),
                    Some(crate::state::cognitive::PersonStateOwner {
                        person_id: person,
                        conversation_id: input.event.scope().conversation_id(),
                    }),
                );
            }
        }
    }

    #[tokio::test]
    async fn direct_messages_load_both_conversation_and_person_context() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let memory = Arc::new(TestMemoryStore::default());
        let open_loops = Arc::new(TestOpenLoopStore::default());
        let conversation_goal = TestGoalStore::goal(
            GoalId::new(),
            Owner::Conversation(conversation_id),
            "conversation goal",
        );
        let person_goal =
            TestGoalStore::goal(GoalId::new(), Owner::Person(person_id), "person goal");
        let goals = Arc::new(TestGoalStore::with_goals(vec![
            conversation_goal.clone(),
            person_goal.clone(),
        ]));
        let (_handle, runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel)
                .with_memory(memory.clone())
                .with_open_loops(open_loops.clone())
                .with_goals(goals.clone()),
        )
        .expect("valid runtime");

        let input = runtime
            .planner_input_with_context(direct_message(conversation_id, person_id))
            .await;

        assert_eq!(
            memory
                .recalled_scopes
                .lock()
                .expect("memory recorder lock")
                .as_slice(),
            &[
                MemoryScope::Conversation(conversation_id),
                MemoryScope::Person(person_id),
                // 紧跟其后的是**档案**那一路：同一个 person 作用域，按类别取、不看文本。
                MemoryScope::Person(person_id),
            ]
        );
        assert_eq!(
            open_loops
                .listed_owners
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[
                Owner::Conversation(conversation_id),
                Owner::Person(person_id),
            ]
        );
        assert_eq!(input.memories.len(), 2);
        // 档案是**另一条路**的结果，不混进 memories：它的类别是 profile，来源是那一次
        // 不看文本的查询。
        assert_eq!(
            input
                .person_profile
                .iter()
                .map(|memory| memory.kind())
                .collect::<Vec<_>>(),
            vec![MemoryKind::Profile]
        );
        assert_eq!(
            memory
                .recalled_kinds
                .lock()
                .expect("memory kind recorder lock")
                .as_slice(),
            &[Vec::new(), Vec::new(), vec![MemoryKind::Profile]],
            "只有最后一次查询该带类别过滤，普通回忆不受影响"
        );
        assert!(
            input
                .memories
                .iter()
                .any(|memory| memory.scope() == MemoryScope::Conversation(conversation_id))
        );
        assert!(
            input
                .memories
                .iter()
                .any(|memory| memory.scope() == MemoryScope::Person(person_id))
        );
        assert_eq!(input.open_loops.len(), 2);
        assert!(
            input
                .open_loops
                .iter()
                .any(|open_loop| open_loop.owner() == Owner::Conversation(conversation_id))
        );
        assert!(
            input
                .open_loops
                .iter()
                .any(|open_loop| open_loop.owner() == Owner::Person(person_id))
        );
        assert_eq!(input.goals, vec![conversation_goal, person_goal]);
        assert_eq!(
            goals
                .listed_owners
                .lock()
                .expect("goal list recorder lock")
                .as_slice(),
            &[
                (
                    Owner::Conversation(conversation_id),
                    MAX_GOALS_PER_CONTEXT_OWNER,
                ),
                (Owner::Person(person_id), MAX_GOALS_PER_CONTEXT_OWNER),
            ]
        );
    }

    struct AttributionMemoryStore {
        rows: Vec<Memory>,
    }

    impl AttributionMemoryStore {
        fn memory(scope: MemoryScope, content: &str, tags: &[&str]) -> Memory {
            let draft = MemoryDraft::new(scope, MemoryKind::Conversation, content, Utc::now())
                .expect("draft")
                .with_tags(tags.iter().copied())
                .expect("tags");
            Memory::from_draft(MemoryId::new(), &draft, Utc::now()).expect("memory")
        }
    }

    impl MemoryStore for AttributionMemoryStore {
        fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> MemoryStoreFuture<'a, Memory> {
            Box::pin(async move {
                Memory::from_draft(MemoryId::new(), draft, Utc::now()).map_err(|error| {
                    crate::MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })
            })
        }

        fn recall<'a>(&'a self, query: &'a MemoryQuery) -> MemoryStoreFuture<'a, Vec<Memory>> {
            Box::pin(async move {
                Ok(self
                    .rows
                    .iter()
                    .filter(|memory| memory.scope() == query.scope())
                    .filter(|memory| {
                        query.kinds().is_empty() || query.kinds().contains(&memory.kind())
                    })
                    .cloned()
                    .collect())
            })
        }

        fn forget(&self, _scope: MemoryScope, _id: MemoryId) -> MemoryStoreFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
    }

    #[tokio::test]
    async fn group_hydrate_keeps_each_members_line_on_its_own_speaker() {
        let conversation_id = ConversationId::new();
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(31));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(32));
        let group = MemoryScope::Conversation(conversation_id);
        let store = Arc::new(AttributionMemoryStore {
            rows: vec![
                AttributionMemoryStore::memory(
                    group,
                    "我喜欢爵士",
                    &[&speaker_tag(alice), CONTEXT_GROUP_TAG],
                ),
                AttributionMemoryStore::memory(
                    group,
                    "我明天考试",
                    &[&speaker_tag(bob), CONTEXT_GROUP_TAG],
                ),
            ],
        });
        let (_handle, runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_memory(store),
        )
        .expect("valid runtime");

        let input = runtime
            .planner_input_with_context(group_message(conversation_id, bob))
            .await;
        assert_eq!(input.memories.len(), 2);
        let rendered: Vec<_> = input
            .memories
            .iter()
            .map(|memory| format_memory_for_recall(memory, memory.content()))
            .collect();
        assert!(
            rendered.iter().any(|line| {
                line.contains(&format!("speaker_id={alice}")) && line.contains("我喜欢爵士")
            }),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| {
                line.contains(&format!("speaker_id={bob}")) && line.contains("我明天考试")
            }),
            "{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| {
                line.contains("我喜欢爵士") && line.contains(&format!("speaker_id={bob}"))
            }),
            "Alice's jazz must not be attributed to Bob: {rendered:?}"
        );
        let thought_subjects: Vec<_> = input
            .thoughts
            .iter()
            .filter(|thought| thought.source() == crate::ThoughtSource::MemoryRecall)
            .map(crate::Thought::subject)
            .collect();
        assert!(
            thought_subjects.iter().any(|subject| {
                subject.contains(&format!("speaker_id={alice}")) && subject.contains("我喜欢爵士")
            }),
            "{thought_subjects:?}"
        );
        assert!(
            thought_subjects.iter().any(|subject| {
                subject.contains(&format!("speaker_id={bob}")) && subject.contains("我明天考试")
            }),
            "{thought_subjects:?}"
        );
        assert!(
            !thought_subjects.iter().any(|subject| {
                subject.contains("我喜欢爵士") && subject.contains(&format!("speaker_id={bob}"))
            }),
            "thoughts must keep Alice's jazz off Bob: {thought_subjects:?}"
        );
    }

    #[tokio::test]
    async fn direct_hydrate_does_not_bleed_another_person_or_group_as_this_peer() {
        let conversation_id = ConversationId::new();
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(21));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(22));
        let alice_dm = AttributionMemoryStore::memory(
            MemoryScope::Person(alice),
            "私聊里只有我说过这句话",
            &[&speaker_tag(alice), CONTEXT_DIRECT_TAG],
        );
        let store = Arc::new(AttributionMemoryStore {
            rows: vec![
                alice_dm.clone(),
                AttributionMemoryStore::memory(
                    MemoryScope::Person(alice),
                    "这是乙在自己私聊里说的",
                    &[&speaker_tag(bob), CONTEXT_DIRECT_TAG],
                ),
                AttributionMemoryStore::memory(
                    MemoryScope::Person(alice),
                    "这是群里别人说的",
                    &[&speaker_tag(bob), CONTEXT_GROUP_TAG],
                ),
                AttributionMemoryStore::memory(
                    MemoryScope::Conversation(conversation_id),
                    "群会话里别人的话被写进了这个私聊会话",
                    &[&speaker_tag(bob), CONTEXT_GROUP_TAG],
                ),
            ],
        });
        let (_handle, runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_memory(store),
        )
        .expect("valid runtime");

        let input = runtime
            .planner_input_with_context(direct_message(conversation_id, alice))
            .await;
        assert_eq!(
            input.memories.len(),
            1,
            "only Alice's DM row should survive: {:?}",
            input
                .memories
                .iter()
                .map(|memory| memory.content())
                .collect::<Vec<_>>()
        );
        assert_eq!(input.memories[0].id(), alice_dm.id());
        let rendered = format_memory_for_recall(&input.memories[0], input.memories[0].content());
        assert!(rendered.contains("私聊"), "{rendered}");
        assert!(
            rendered.contains(&format!("speaker_id={alice}")),
            "{rendered}"
        );
        assert!(!rendered.contains("乙在自己私聊"));
        assert!(!rendered.contains("群里别人"));
        assert!(!rendered.contains("群会话里别人"));
        let thought_subjects: Vec<_> = input
            .thoughts
            .iter()
            .filter(|thought| thought.source() == crate::ThoughtSource::MemoryRecall)
            .map(crate::Thought::subject)
            .collect();
        assert_eq!(thought_subjects.len(), 1, "{thought_subjects:?}");
        assert!(
            thought_subjects[0].contains(&format!("speaker_id={alice}")),
            "{thought_subjects:?}"
        );
        assert!(
            thought_subjects[0].contains("私聊里只有我说过这句话"),
            "{thought_subjects:?}"
        );
        assert!(
            thought_subjects
                .iter()
                .all(|subject| !subject.contains("乙在自己私聊") && !subject.contains("群里别人")),
            "{thought_subjects:?}"
        );
    }

    #[tokio::test]
    async fn hydrate_keeps_untagged_legacy_dms_and_drops_foreign_person_bodies() {
        let conversation_id = ConversationId::new();
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(41));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(42));
        let legacy_dm = AttributionMemoryStore::memory(
            MemoryScope::Conversation(conversation_id),
            "QQ=1 旧私聊还在",
            &[],
        );
        let store = Arc::new(AttributionMemoryStore {
            rows: vec![
                legacy_dm.clone(),
                AttributionMemoryStore::memory(
                    MemoryScope::Person(alice),
                    "这是别人写进 Alice 名下的旧正文",
                    &[],
                ),
                AttributionMemoryStore::memory(MemoryScope::Person(bob), "乙名下的旧正文", &[]),
            ],
        });
        let (_handle, runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_memory(store),
        )
        .expect("valid runtime");

        let input = runtime
            .planner_input_with_context(direct_message(conversation_id, alice))
            .await;
        assert!(
            input
                .memories
                .iter()
                .any(|memory| memory.id() == legacy_dm.id()),
            "untagged DM conversation rows stay: {:?}",
            input
                .memories
                .iter()
                .map(|memory| memory.content())
                .collect::<Vec<_>>()
        );
        assert!(
            input
                .memories
                .iter()
                .any(|memory| memory.content() == "这是别人写进 Alice 名下的旧正文"),
            "untagged Person(alice) stays for Alice"
        );
        assert!(
            input
                .memories
                .iter()
                .all(|memory| memory.content() != "乙名下的旧正文"),
            "untagged foreign Person(bob) must not enter Alice's DM"
        );
        assert!(
            input.thoughts.iter().any(|thought| {
                thought.source() == crate::ThoughtSource::MemoryRecall
                    && thought.subject().contains("QQ=1 旧私聊还在")
                    && thought.subject().contains(crate::UNKNOWN_CONTEXT_LABEL)
                    && thought.subject().contains(crate::UNLABELED_SPEAKER)
            }),
            "thoughts must keep the unknown envelope: {:?}",
            input
                .thoughts
                .iter()
                .map(crate::Thought::subject)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn group_turns_load_the_speakers_own_memories_but_not_his_loops_or_goals() {
        // 2026-09-16 用户定的口径：群里提问的那个人，允许她记起**他自己**跟她说过的话
        // （"我刚跟她通过电话，在群里问她得记得"）。作用域按发言人取，所以放进去的
        // 永远只是他自己的记忆，别人的一条也进不来。
        //
        // 仍未放开的是他名下的**未完结线索与目标**：那是她的行为状态，不是"他记起自己
        // 说过什么"，在公开场合展开会改变她在群里的行为。
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let memory = Arc::new(TestMemoryStore::default());
        let open_loops = Arc::new(TestOpenLoopStore::default());
        let relations = Arc::new(TestRelationStore::default());
        let goals = Arc::new(TestGoalStore::with_goals(vec![
            TestGoalStore::goal(
                GoalId::new(),
                Owner::Conversation(conversation_id),
                "conversation goal",
            ),
            TestGoalStore::goal(GoalId::new(), Owner::Person(person_id), "person goal"),
        ]));
        let (_handle, runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel)
                .with_memory(memory.clone())
                .with_open_loops(open_loops.clone())
                .with_goals(goals.clone())
                .with_relations(relations.clone()),
        )
        .expect("valid runtime");

        let input = runtime
            .planner_input_with_context(group_message(conversation_id, person_id))
            .await;

        // 群里的共同上下文 + **提问者本人**的 person 作用域：两个都取，且只有这两个。
        assert_eq!(
            memory
                .recalled_scopes
                .lock()
                .expect("memory recorder lock")
                .as_slice(),
            &[
                MemoryScope::Conversation(conversation_id),
                MemoryScope::Person(person_id),
                // 紧跟其后的是**档案**那一路：同一个 person 作用域，按类别取、不看文本。
                MemoryScope::Person(person_id),
            ]
        );
        assert_eq!(
            open_loops
                .listed_owners
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[Owner::Conversation(conversation_id)]
        );
        assert!(
            input
                .memories
                .iter()
                .any(|memory| memory.scope() == MemoryScope::Person(person_id)),
            "群聊回合要带上提问者本人的记忆（他刚通过的那通电话就在里面）"
        );
        assert!(
            !input
                .open_loops
                .iter()
                .any(|open_loop| matches!(open_loop.owner(), Owner::Person(_))),
            "群聊回合不得带上这个人名下的未完结线索"
        );
        assert!(
            !input
                .goals
                .iter()
                .any(|goal| matches!(goal.owner(), Owner::Person(_))),
            "群聊回合不得带上这个人名下的目标"
        );
        // 关系与情绪仍然要读：那是她自己的状态，群聊的语气档与静默门控靠它工作。
        assert_eq!(
            relations
                .reads
                .lock()
                .expect("relation recorder lock")
                .as_slice(),
            &[person_id],
            "群聊回合仍然要读关系（语气档与静默门控都用它）"
        );
    }

    /// **未结之事也会把"关于这件事"的记忆捞上来。**
    ///
    /// 主召回用的查询词是**这一轮说了什么**（这里是 `hello`），它答不了"关于这件
    /// 还没做完的事，她记得什么"。这条钉的是 Phase 5 补的那一次召回：查询词换成
    /// 那件未结之事的摘要，作用域仍是**本会话**——和别人说话时不会因此看到她
    /// 别处的记忆。
    #[tokio::test]
    async fn unfinished_business_also_pulls_up_its_own_memories() {
        let conversation_id = ConversationId::new();
        let summary = "辞职那件事后来怎么样了";
        let memory = Arc::new(TestMemoryStore::default());
        let open_loops = Arc::new(TestOpenLoopStore::with_loops(vec![
            OpenLoop::new(
                OpenLoopId::new(),
                Owner::Conversation(conversation_id),
                OpenLoopKind::FollowUp,
                summary,
                Utc::now() - chrono::Duration::hours(20),
            )
            .expect("valid open loop"),
        ]));
        let (_handle, runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel)
                .with_memory(memory.clone())
                .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");

        let _input = runtime
            .planner_input_with_context(group_message(conversation_id, PersonId::new()))
            .await;

        let queries = memory
            .recalled_queries
            .lock()
            .expect("memory query recorder lock")
            .clone();
        assert!(
            queries.iter().any(|query| query == "hello"),
            "按本轮正文召回的那一次不该消失：{queries:?}"
        );
        assert!(
            queries.iter().any(|query| query == summary),
            "那件旧事该把自己那一路的记忆也捞上来：{queries:?}"
        );
        // 作用域没有被放宽：多出来的那一次读的仍是本会话。
        assert!(
            memory
                .recalled_scopes
                .lock()
                .expect("memory recorder lock")
                .iter()
                .all(|scope| *scope == MemoryScope::Conversation(conversation_id)
                    || matches!(scope, MemoryScope::Person(_))),
            "补召回不许把作用域扩到本会话与发言人之外"
        );

        // 没有任何未结之事时，一次都不多花：查询词只有按本轮正文的那一条。
        let bare_memory = Arc::new(TestMemoryStore::default());
        let (_handle, bare) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_memory(bare_memory.clone()),
        )
        .expect("valid runtime");
        let _input = bare
            .planner_input_with_context(group_message(conversation_id, PersonId::new()))
            .await;
        let bare_queries = bare_memory
            .recalled_queries
            .lock()
            .expect("memory query recorder lock")
            .clone();
        assert!(
            !bare_queries.iter().any(|query| query == summary),
            "没有未结之事就不该有那一次补召回：{bare_queries:?}"
        );
    }

    #[tokio::test]
    async fn goal_events_load_the_exact_goal_and_its_owner_context() {
        let person_id = PersonId::new();
        let owner = Owner::Person(person_id);
        let goal_id = GoalId::new();
        let goal = TestGoalStore::goal(goal_id, owner, "changed goal");
        let sibling = TestGoalStore::goal(GoalId::new(), owner, "related goal");
        let goals = Arc::new(TestGoalStore::with_goals(vec![
            goal.clone(),
            sibling.clone(),
        ]));
        let (_handle, runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_goals(goals.clone()),
        )
        .expect("valid runtime");

        let input = runtime
            .planner_input_with_context(WorldEvent::new(
                Utc::now(),
                EventScope::Goal { goal_id },
                EventPriority::High,
                WorldEventKind::GoalUpdated(GoalUpdatedEvent { goal_id }),
            ))
            .await;

        assert_eq!(
            goals
                .fetched_ids
                .lock()
                .expect("goal fetch recorder lock")
                .as_slice(),
            &[goal_id]
        );
        assert_eq!(
            goals
                .listed_owners
                .lock()
                .expect("goal list recorder lock")
                .as_slice(),
            &[(owner, MAX_GOALS_PER_CONTEXT_OWNER)]
        );
        assert_eq!(input.goals, vec![goal, sibling]);
    }

    #[tokio::test]
    async fn goal_hydration_enforces_the_per_owner_bound_locally() {
        let visible = (0..MAX_GOALS_PER_CONTEXT_OWNER + 5)
            .map(|index| {
                TestGoalStore::goal(GoalId::new(), Owner::Global, format!("global goal {index}"))
            })
            .collect();
        let goals = Arc::new(TestGoalStore::with_goals(visible));
        let (_handle, runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_goals(goals.clone()),
        )
        .expect("valid runtime");

        let input = runtime
            .planner_input_with_context(event(EventPriority::High))
            .await;

        assert_eq!(input.goals.len(), MAX_GOALS_PER_CONTEXT_OWNER);
        assert_eq!(
            goals
                .listed_owners
                .lock()
                .expect("goal list recorder lock")
                .as_slice(),
            &[(Owner::Global, MAX_GOALS_PER_CONTEXT_OWNER)]
        );
        input.validate(8).expect("hydrated input remains bounded");
    }

    #[test]
    fn planner_intents_cannot_cross_the_event_scope() {
        let source_conversation = ConversationId::new();
        let foreign_conversation = ConversationId::new();
        let sender = PersonId::new();
        let conversation_event = direct_message(source_conversation, sender);
        let valid_send = DecisionPlan::new(DecisionDisposition::Reply).with_intent(
            crate::CognitiveIntent::reply(
                source_conversation,
                MessageContent::text("same conversation"),
            ),
        );
        assert!(validate_intent_targets(&conversation_event, &valid_send).is_ok());

        let foreign_send = DecisionPlan::new(DecisionDisposition::Reply).with_intent(
            crate::CognitiveIntent::reply(
                foreign_conversation,
                MessageContent::text("wrong conversation"),
            ),
        );
        assert!(matches!(
            validate_intent_targets(&conversation_event, &foreign_send),
            Err(PlannerError::InvalidOutput(
                crate::PlannerOutputValidationError::IntentOutsideEventScope { .. }
            ))
        ));

        let source_person = PersonId::new();
        let foreign_person = PersonId::new();
        let person_event = WorldEvent::new(
            Utc::now(),
            EventScope::Person {
                person_id: source_person,
            },
            EventPriority::High,
            WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                operation: "background.task".to_owned(),
                output: String::new(),
                requires_follow_up: false,
            }),
        );
        let reach_out = |person_id, text| {
            crate::CognitiveIntent::proactive(
                person_id,
                MessageContent::text(text),
                crate::ProactiveMotive::FollowUp,
                crate::SpeakMedium::Message,
            )
        };
        let valid_reach_out = DecisionPlan::new(DecisionDisposition::Reply)
            .with_intent(reach_out(source_person, "same person"));
        assert!(validate_intent_targets(&person_event, &valid_reach_out).is_ok());

        let foreign_reach_out = DecisionPlan::new(DecisionDisposition::Reply)
            .with_intent(reach_out(foreign_person, "wrong person"));
        assert!(matches!(
            validate_intent_targets(&person_event, &foreign_reach_out),
            Err(PlannerError::InvalidOutput(
                crate::PlannerOutputValidationError::IntentOutsideEventScope { .. }
            ))
        ));

        let cross_kind = DecisionPlan::new(DecisionDisposition::Reply)
            .with_intent(reach_out(sender, "conversation to person"));
        assert!(matches!(
            validate_intent_targets(&conversation_event, &cross_kind),
            Err(PlannerError::InvalidOutput(
                crate::PlannerOutputValidationError::IntentOutsideEventScope { .. }
            ))
        ));
        assert!(validate_intent_targets(&person_event, &DecisionPlan::silent()).is_ok());
    }

    #[tokio::test]
    async fn messages_evolve_once_even_when_reply_is_prohibited() {
        for with_actions in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let affects = Arc::new(TestAffectStore::default());
            let relations = Arc::new(TestRelationStore::default());
            let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
                RuntimeConfig::default(),
                CoreServices::with_model(CountingModel {
                    calls: calls.clone(),
                })
                .with_affect(affects.clone())
                .with_relations(relations.clone()),
            )
            .expect("valid runtime");
            let mut message = match direct_message(ConversationId::new(), PersonId::new()).kind() {
                WorldEventKind::MessageReceived(message) => message.clone(),
                _ => unreachable!("message fixture"),
            };
            message.visible_reply_allowed = false;
            let expected = crate::evolve_interaction_state(&message, None, AffectState::default());
            let event = WorldEvent::message_received(EventPriority::Normal, message);
            let arbiter = ActionArbiter::new(ActionArbiterConfig::default());
            let result = if with_actions {
                runtime
                    .process_event_with_planner_and_actions(event, &arbiter, &ImmediateActionPort)
                    .await
            } else {
                runtime.process_event_with_planner(event).await
            };
            assert!(result.is_ok());
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                affects.updates.lock().expect("affect writes").as_slice(),
                &[(expected.relation.person_id, expected.affect)]
            );
            assert_eq!(
                relations
                    .updates
                    .lock()
                    .expect("relation writes")
                    .as_slice(),
                &[expected.relation]
            );
            assert_eq!(runtime.cognitive.affect(), expected.affect);
            assert_eq!(runtime.cognitive.relation(), Some(expected.relation));
            let changes = runtime.take_turn_transitions().join(" ");
            assert!(changes.contains("affect[message]"), "{changes}");
            assert!(changes.contains("relation[message]"), "{changes}");
        }
    }

    struct CueProposalModel {
        affects: Arc<RoundTripAffectStore>,
        latest: AffectState,
        cues: InteractionCues,
    }

    impl ModelBackend for CueProposalModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let WorldEventKind::MessageReceived(message) = input.event.kind() else {
                    unreachable!("message fixture");
                };
                let structural =
                    crate::evolve_interaction_state(message, None, AffectState::default());
                assert_eq!(
                    input.affect, structural.affect,
                    "evolution precedes planning"
                );
                assert_eq!(input.relation, Some(structural.relation));
                self.affects.set(message.sender, self.latest);
                Ok(
                    DecisionPlan::silent().with_state_update(
                        StateUpdateProposal::InteractionCues {
                            person_id: message.sender,
                            cues: self.cues,
                        },
                    ),
                )
            })
        }
    }

    #[tokio::test]
    async fn model_cues_use_latest_affect_without_repeating_structural_evolution() {
        let person_id = PersonId::new();
        let affects = Arc::new(RoundTripAffectStore::default());
        let relations = Arc::new(TestRelationStore::default());
        let latest = AffectState {
            valence: -0.8,
            arousal: 0.6,
            social_energy: 0.4,
            curiosity: 0.7,
        };
        let cues = InteractionCues {
            sentiment_valence: 0.6,
            sentiment_confidence: 0.9,
            ..InteractionCues::default()
        };
        let expected = crate::apply_interaction_cues(person_id, None, latest, cues)
            .expect("valid cues")
            .affect;
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(CueProposalModel {
                affects: affects.clone(),
                latest,
                cues,
            })
            .with_affect(affects.clone())
            .with_relations(relations.clone()),
        )
        .expect("valid runtime");
        runtime
            .process_event_with_planner(direct_message(ConversationId::new(), person_id))
            .await
            .expect("turn");
        assert_eq!(affects.get(person_id), Some(expected));
        assert_eq!(runtime.cognitive.affect(), expected);
        assert_eq!(relations.updates.lock().expect("relation writes").len(), 1);
        assert!(
            runtime
                .take_turn_transitions()
                .iter()
                .any(|line| line.contains("affect[cues]"))
        );
    }

    #[tokio::test]
    async fn intrinsic_interaction_respects_independent_store_read_failures() {
        for (affect_unavailable, relation_unavailable) in
            [(true, false), (false, true), (true, true)]
        {
            let affects = Arc::new(TestAffectStore::default());
            let relations = Arc::new(TestRelationStore::default());
            affects
                .fail_reads
                .store(affect_unavailable, Ordering::SeqCst);
            relations
                .fail_reads
                .store(relation_unavailable, Ordering::SeqCst);
            let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
                RuntimeConfig::default(),
                CoreServices::with_model(FakeModel)
                    .with_affect(affects.clone())
                    .with_relations(relations.clone()),
            )
            .expect("valid runtime");
            runtime
                .process_event_with_planner(direct_message(ConversationId::new(), PersonId::new()))
                .await
                .expect("available channels still work");
            assert_eq!(
                affects.updates.lock().expect("affect writes").len(),
                usize::from(!affect_unavailable)
            );
            assert_eq!(
                relations.updates.lock().expect("relation writes").len(),
                usize::from(!relation_unavailable)
            );
        }
    }

    #[tokio::test]
    async fn intrinsic_partial_commit_retains_changes_without_running_the_model() {
        let calls = Arc::new(AtomicUsize::new(0));
        let affects = Arc::new(TestAffectStore::default());
        let relations = Arc::new(TestRelationStore::default());
        relations.fail_writes.store(true, Ordering::SeqCst);
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(CountingModel {
                calls: calls.clone(),
            })
            .with_affect(affects.clone())
            .with_relations(relations),
        )
        .expect("valid runtime");
        let event = direct_message(ConversationId::new(), PersonId::new());
        assert!(matches!(
            runtime.process_event_with_planner(event).await,
            Err(PlannerError::StateUpdate {
                kind: "relation",
                applied_before_failure: 1,
                ..
            })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let writes = affects.updates.lock().expect("affect writes");
        assert_eq!(writes.len(), 1);
        assert_eq!(runtime.cognitive.affect(), writes[0].1);
        assert_eq!(runtime.cognitive.relation(), None);
        let changes = runtime.take_turn_transitions().join(" ");
        assert!(changes.contains("affect[message]"), "{changes}");
        assert!(!changes.contains("relation[message]"), "{changes}");
    }

    #[tokio::test]
    async fn planner_state_updates_are_applied_to_ports_and_working_state() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let open_loop_id = OpenLoopId::new();
        let affect = AffectState {
            valence: 0.4,
            arousal: 0.3,
            social_energy: 0.8,
            curiosity: 0.9,
        };
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let affects = Arc::new(TestAffectStore::default());
        let relations = Arc::new(TestRelationStore::default());
        let relation = RelationState {
            person_id,
            familiarity: 0.2,
            affinity: 0.4,
            trust: 0.3,
            comfort: 0.5,
            tension: -0.1,
        };
        let services = CoreServices::with_model(StateUpdatingModel {
            conversation_id,
            open_loop_id,
            affect,
            relation,
        })
        .with_open_loops(open_loops.clone())
        .with_affect(affects.clone())
        .with_relations(relations.clone());
        let (_handle, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("valid runtime");

        let due = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::Normal,
            WorldEventKind::ProspectiveMemoryDue(crate::ProspectiveMemoryEvent { open_loop_id }),
        );
        assert!(matches!(
            runtime.process_event(due),
            ProcessingOutcome::Observed(_)
        ));
        let event = direct_message(conversation_id, person_id);
        let WorldEventKind::MessageReceived(message) = event.kind() else {
            unreachable!("message fixture");
        };
        let structural = crate::evolve_interaction_state(message, None, AffectState::default());
        runtime
            .process_event_with_planner(event)
            .await
            .expect("state updates should apply");

        let snapshot = runtime
            .state()
            .conversation(conversation_id)
            .expect("conversation state");
        assert_eq!(snapshot.current_topic.as_deref(), Some("runtime closure"));
        assert!(!snapshot.open_loops.contains(&open_loop_id));
        // **模型提的是意图，不是"把情绪设成这个值"。** 它走统一的演化入口、
        // 按 `deliberate_rate` 靠拢（`TestAffectStore::get` 回默认状态，
        // 所以起点是中性的）。整行覆盖会让这一轮刚发生的那一记落空被抹掉。
        let written = affects
            .updates
            .lock()
            .expect("affect recorder lock")
            .clone();
        assert_eq!(
            written.len(),
            2,
            "one intrinsic write and one deliberate proposal"
        );
        assert_eq!(written[0], (person_id, structural.affect));
        let written = &written[1..];
        assert_eq!(written[0].0, person_id);
        let rate = crate::AffectTransition::default().deliberate_rate;
        let start = AffectState::default();
        assert!(
            (written[0].1.valence - start.valence - (affect.valence - start.valence) * rate).abs()
                < 1e-5
        );
        assert!(
            (written[0].1.arousal - start.arousal - (affect.arousal - start.arousal) * rate).abs()
                < 1e-5
        );
        assert!(written[0].1.social_energy < start.social_energy);
        assert_eq!(
            relations
                .updates
                .lock()
                .expect("relation recorder lock")
                .as_slice(),
            &[structural.relation, relation]
        );
        assert_eq!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[open_loop_id]
        );
    }

    /// 只提交"这个人此刻"的两条状态更新，用来单独观察写回策略。
    struct PersonStateOnlyModel {
        affect: AffectState,
        relation: RelationState,
    }

    impl ModelBackend for PersonStateOnlyModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let affect = self.affect;
            let relation = self.relation;
            Box::pin(async move {
                Ok(DecisionPlan::silent()
                    .with_state_update(StateUpdateProposal::Affect(affect))
                    .with_state_update(StateUpdateProposal::Relation(relation)))
            })
        }
    }

    #[tokio::test]
    async fn an_unreadable_person_state_is_never_written_back_as_a_default() {
        // 存储读失败与"这个人还没有状态"在值上长得一样（都是 None / 默认值），
        // 但对写的决定正好相反：前者回写会把她真实的关系抹成"刚认识"。
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let affects = Arc::new(TestAffectStore::default());
        let relations = Arc::new(TestRelationStore::default());
        relations.fail_reads.store(true, Ordering::SeqCst);
        let services = CoreServices::with_model(PersonStateOnlyModel {
            affect: AffectState::default(),
            relation: RelationState {
                person_id,
                familiarity: 0.9,
                affinity: 0.8,
                trust: 0.7,
                comfort: 0.6,
                tension: 0.0,
            },
        })
        .with_affect(affects.clone())
        .with_relations(relations.clone());
        let (_handle, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("valid runtime");

        runtime
            .process_event_with_planner(direct_message(conversation_id, person_id))
            .await
            .expect("the turn itself still runs");

        assert!(
            relations
                .updates
                .lock()
                .expect("relation recorder lock")
                .is_empty(),
            "关系读失败时不得把任何关系写回库里"
        );
        assert_eq!(
            affects.updates.lock().expect("affect recorder lock").len(),
            2,
            "affect remains writable for both observation and deliberate proposal"
        );
    }

    /// 晚到的解释结果是**观察型**事件：它补齐上下文与诊断面，**不买一轮模型**。
    ///
    /// 这条判据是"同一份理解不重复花钱"的落点：解释与 cues 同出宿主那一次分类调用，
    /// 两者都必须是 0 次模型调用——否则每个非 Core 接管的回合都会多花一轮。
    #[tokio::test]
    async fn late_interpretation_events_are_observed_without_buying_a_model_turn() {
        for with_actions in [false, true] {
            let person_id = PersonId::new();
            let interpretation = InterpretedMessage::new(
                SpeechAct::Correction,
                InterpretationTarget::Unspecified,
                InterpretationEvidence::HostModel,
                0.9,
            );
            let calls = Arc::new(AtomicUsize::new(0));
            let services = CoreServices::with_model(CountingModel {
                calls: calls.clone(),
            });
            let (_handle, mut runtime) =
                CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                    .expect("valid runtime");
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

            let arbiter = ActionArbiter::new(ActionArbiterConfig::default());
            let outcome = if with_actions {
                runtime
                    .process_event_with_planner_and_actions(event, &arbiter, &ImmediateActionPort)
                    .await
            } else {
                runtime.process_event_with_planner(event).await
            }
            .expect("a late interpretation is observed, not rejected");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "晚到的解释结果不许买一轮模型"
            );
            assert!(matches!(
                outcome,
                PlannedProcessingOutcome::Planned { plan, .. }
                    if plan.intents.is_empty() && plan.state_updates.is_empty()
            ));
        }
    }

    /// **"不买模型轮"不等于"可以没有归属"**：解释结果要落进它说的那个会话。
    ///
    /// 此前这个事件只带 `person_id`、作用域固定是 `Person`，于是它只进全局工作状态：
    /// 模型认出来的"纠正/承诺"在**原会话**的下一轮里读不到——名额花了，话没带到。
    /// 这一条钉住两件事：事件按 `conversation_id` 定作用域，以及那一行在会话历史里
    /// **有内容**（不是一个光秃秃的事件类型名）。
    #[tokio::test]
    async fn a_late_interpretation_lands_in_the_conversation_its_causal_id_names() {
        let conversation_id = ConversationId::new();
        let message_id = MessageId::new();
        let person_id = PersonId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        let interpretation = InterpretedMessage::new(
            SpeechAct::Correction,
            InterpretationTarget::Agent,
            InterpretationEvidence::HostModel,
            0.9,
        );
        let observed = MessageInterpretedEvent::new(
            person_id,
            Some(message_id),
            Some(conversation_id),
            interpretation,
        );
        assert_eq!(
            observed.scope(),
            EventScope::Conversation { conversation_id },
            "知道会话就该按会话走，否则它进不了那个会话的工作状态"
        );
        let event = WorldEvent::new(
            Utc::now(),
            observed.scope(),
            EventPriority::Normal,
            WorldEventKind::MessageInterpreted(observed),
        );
        let outcome = runtime.process_event(event);
        assert!(
            matches!(outcome, ProcessingOutcome::Observed(_)),
            "晚到的解释结果该被观察到，而不是被拒：{outcome:?}"
        );

        let conversation = runtime
            .state()
            .conversation(conversation_id)
            .expect("解释结果该在那个会话的工作状态里");
        let line = conversation
            .recent_events
            .iter()
            .find(|event| event.event_type == crate::EventType::MessageInterpreted)
            .expect("会话历史里该有这条解释");
        let text = line.text.as_deref().unwrap_or_default();
        assert!(
            text.contains(SpeechAct::Correction.as_str()),
            "历史里那行必须有内容（否则模型读到的只是一个事件类型名）：{text:?}"
        );

        // 旧宿主（两个因果字段都没给）仍然可读，退化成按人归属——不是整条事件被拒。
        let legacy = MessageInterpretedEvent::new(
            person_id,
            None,
            None,
            InterpretedMessage::new(
                SpeechAct::Promise,
                InterpretationTarget::Agent,
                InterpretationEvidence::HostModel,
                0.8,
            ),
        );
        assert_eq!(legacy.scope(), EventScope::Person { person_id });
    }

    #[tokio::test]
    async fn interaction_cue_events_hydrate_and_persist_their_person_state() {
        for with_actions in [false, true] {
            let person_id = PersonId::new();
            let cues = InteractionCues {
                sentiment_valence: 0.65,
                sentiment_arousal: 0.35,
                sentiment_confidence: 0.9,
                gratitude_strength: 0.8,
            };
            let observed =
                InteractionCuesObservedEvent::new(person_id, cues).expect("bounded cues");
            let expected = crate::apply_interaction_cues(
                person_id,
                None,
                AffectState::default(),
                observed.cues(),
            )
            .expect("fixed-point cues stay bounded");
            let affects = Arc::new(TestAffectStore::default());
            let relations = Arc::new(TestRelationStore::default());
            let calls = Arc::new(AtomicUsize::new(0));
            let services = CoreServices::with_model(CountingModel {
                calls: calls.clone(),
            })
            .with_affect(affects.clone())
            .with_relations(relations.clone());
            let (_handle, mut runtime) =
                CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                    .expect("valid runtime");
            let event = WorldEvent::new(
                Utc::now(),
                EventScope::Person { person_id },
                EventPriority::Normal,
                WorldEventKind::InteractionCuesObserved(observed),
            );

            let arbiter = ActionArbiter::new(ActionArbiterConfig::default());
            let outcome = if with_actions {
                runtime
                    .process_event_with_planner_and_actions(event, &arbiter, &ImmediateActionPort)
                    .await
            } else {
                runtime.process_event_with_planner(event).await
            }
            .expect("cue state should persist");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "cue events are handled entirely by Core"
            );
            assert!(matches!(
                outcome,
                PlannedProcessingOutcome::Planned { plan, .. }
                    if plan.intents.is_empty() && plan.state_updates.is_empty()
            ));
            assert_eq!(
                affects
                    .reads
                    .lock()
                    .expect("affect recorder lock")
                    .as_slice(),
                &[person_id, person_id]
            );
            assert_eq!(
                relations
                    .reads
                    .lock()
                    .expect("relation recorder lock")
                    .as_slice(),
                &[person_id]
            );
            let written = affects
                .updates
                .lock()
                .expect("affect recorder lock")
                .clone();
            assert_eq!(written.len(), 1, "语义理解只该写一次情绪");
            assert_eq!(written[0].0, person_id);
            assert_eq!(
                written[0].1, expected.affect,
                "natural evolution is not a deliberate model proposal"
            );
            assert_eq!(runtime.cognitive.affect(), expected.affect);
            assert!(
                relations
                    .updates
                    .lock()
                    .expect("relation recorder lock")
                    .is_empty(),
                "cues must not write or create a relation"
            );
        }
    }

    #[tokio::test]
    async fn state_update_targets_are_preflighted_before_any_store_mutation() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let affects = Arc::new(TestAffectStore::default());
        let open_loops = Arc::new(TestOpenLoopStore::default());
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel)
                .with_affect(affects.clone())
                .with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let input = runtime.planner_input(direct_message(conversation_id, person_id));
        let plan = DecisionPlan::silent()
            .with_state_update(StateUpdateProposal::Affect(AffectState::default()))
            .with_state_update(StateUpdateProposal::SetTopic {
                conversation_id: ConversationId::new(),
                topic: "foreign conversation".to_owned(),
            });

        assert!(matches!(
            runtime.apply_state_updates(&input, &plan, None).await,
            Err(PlannerError::StateUpdate {
                kind: "set_topic",
                ..
            })
        ));
        assert!(
            affects
                .updates
                .lock()
                .expect("affect recorder lock")
                .is_empty(),
            "preflight must reject all targets before persisting the earlier affect update"
        );

        let unseen_open_loop = OpenLoopId::new();
        let plan = DecisionPlan::silent().with_state_update(StateUpdateProposal::ResolveOpenLoop {
            open_loop_id: unseen_open_loop,
        });
        assert!(matches!(
            runtime.apply_state_updates(&input, &plan, None).await,
            Err(PlannerError::StateUpdate {
                kind: "resolve_open_loop",
                ..
            })
        ));
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty()
        );

        let stale_reference = OpenLoopId::new();
        assert!(matches!(
            runtime.process_event(due_event(conversation_id, stale_reference)),
            ProcessingOutcome::Observed(_)
        ));
        let input_with_stale_reference =
            runtime.planner_input(direct_message(conversation_id, person_id));
        let plan = DecisionPlan::silent().with_state_update(StateUpdateProposal::ResolveOpenLoop {
            open_loop_id: stale_reference,
        });
        assert!(matches!(
            runtime
                .apply_state_updates(&input_with_stale_reference, &plan, None)
                .await,
            Err(PlannerError::StateUpdate {
                kind: "resolve_open_loop",
                applied_before_failure: 0,
                ..
            })
        ));

        let foreign_open_loop_id = OpenLoopId::new();
        let foreign_person = PersonId::new();
        let foreign_open_loop =
            TestOpenLoopStore::open_loop(foreign_open_loop_id, Owner::Person(foreign_person));
        let foreign_input = runtime
            .planner_input(direct_message(conversation_id, person_id))
            .with_open_loops(vec![foreign_open_loop]);
        let plan = DecisionPlan::silent().with_state_update(StateUpdateProposal::ResolveOpenLoop {
            open_loop_id: foreign_open_loop_id,
        });
        assert!(matches!(
            runtime
                .apply_state_updates(&foreign_input, &plan, None)
                .await,
            Err(PlannerError::StateUpdate {
                kind: "resolve_open_loop",
                applied_before_failure: 0,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn defer_open_loop_update_reopens_the_visible_item_without_resolving_it() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let open_loop_id = OpenLoopId::new();
        let owner = Owner::Conversation(conversation_id);
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(open_loop_id, owner));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_open_loops(open_loops.clone()),
        )
        .expect("valid runtime");
        let input = runtime
            .planner_input(direct_message(conversation_id, person_id))
            .with_open_loops(vec![TestOpenLoopStore::open_loop(open_loop_id, owner)]);
        let plan = DecisionPlan::silent().with_state_update(StateUpdateProposal::DeferOpenLoop {
            open_loop_id,
            due_at: None,
        });

        assert_eq!(
            runtime
                .apply_state_updates(&input, &plan, None)
                .await
                .expect("visible open loop should be deferred"),
            1
        );
        assert_eq!(
            open_loops
                .deferred
                .lock()
                .expect("open-loop recorder lock")
                .as_slice(),
            &[(open_loop_id, None)]
        );
        assert!(
            open_loops
                .resolved
                .lock()
                .expect("open-loop recorder lock")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn person_state_commits_use_store_receipts_and_record_changes() {
        let person_id = PersonId::new();
        let affects = Arc::new(TestAffectStore::default());
        let relations = Arc::new(TestRelationStore::default());
        let confirmed_affect = AffectState {
            valence: 0.6,
            ..AffectState::default()
        };
        let proposed_relation = RelationState {
            familiarity: 0.8,
            trust: 0.9,
            ..RelationState::new(person_id)
        };
        let confirmed_relation = RelationState {
            trust: 0.3,
            ..proposed_relation
        };
        *affects.receipt.lock().expect("affect receipt") = Some(confirmed_affect);
        *relations.receipt.lock().expect("relation receipt") = Some(confirmed_relation);
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel)
                .with_affect(affects)
                .with_relations(relations),
        )
        .expect("valid runtime");
        let input = runtime.planner_input(direct_message(ConversationId::new(), person_id));
        let plan = DecisionPlan::silent()
            .with_state_update(StateUpdateProposal::Affect(AffectState {
                valence: 1.0,
                ..AffectState::default()
            }))
            .with_state_update(StateUpdateProposal::Relation(proposed_relation));

        assert_eq!(
            runtime
                .apply_state_updates(&input, &plan, None)
                .await
                .expect("committed"),
            2
        );
        assert_eq!(runtime.cognitive.affect(), confirmed_affect);
        assert_eq!(runtime.cognitive.relation(), Some(confirmed_relation));
        let changes = runtime.take_turn_transitions().join(" ");
        assert!(changes.contains("affect[proposal]"), "{changes}");
        assert!(changes.contains("relation[proposal]"), "{changes}");
    }

    #[tokio::test]
    async fn a_failed_person_state_write_does_not_change_the_working_copy() {
        let affects = Arc::new(TestAffectStore::default());
        affects.fail_writes.store(true, Ordering::SeqCst);
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_affect(affects),
        )
        .expect("valid runtime");
        let before = runtime.cognitive.affect();
        let input = runtime.planner_input(direct_message(ConversationId::new(), PersonId::new()));
        let plan =
            DecisionPlan::silent().with_state_update(StateUpdateProposal::Affect(AffectState {
                valence: 0.9,
                ..before
            }));

        assert!(matches!(
            runtime.apply_state_updates(&input, &plan, None).await,
            Err(PlannerError::StateUpdate {
                kind: "affect",
                applied_before_failure: 0,
                ..
            })
        ));
        assert_eq!(runtime.cognitive.affect(), before);
        assert!(runtime.take_turn_transitions().is_empty());
    }

    #[tokio::test]
    async fn state_update_failure_reports_prior_independent_commits() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let affects = Arc::new(TestAffectStore::default());
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_affect(affects.clone()),
        )
        .expect("valid runtime");
        let affect = AffectState {
            valence: 0.25,
            arousal: 0.5,
            social_energy: 0.75,
            curiosity: 1.0,
        };
        let relation = RelationState::new(person_id);
        let input = runtime.planner_input(direct_message(conversation_id, person_id));
        let plan = DecisionPlan::silent()
            .with_state_update(StateUpdateProposal::Affect(affect))
            .with_state_update(StateUpdateProposal::Relation(relation));

        assert!(matches!(
            runtime.apply_state_updates(&input, &plan, None).await,
            Err(PlannerError::StateUpdate {
                kind: "relation",
                applied_before_failure: 1,
                ..
            })
        ));
        let written = affects
            .updates
            .lock()
            .expect("affect recorder lock")
            .clone();
        assert_eq!(
            written.len(),
            1,
            "fail-fast batches report, but cannot roll back, prior port commits"
        );
        assert_eq!(written[0].0, person_id);
        assert!(
            written[0].1.valence.abs() < affect.valence.abs(),
            "靠拢而不是覆盖：写下去的是朝模型那个值走了一步的状态"
        );
        assert_eq!(runtime.cognitive.affect(), written[0].1);
        assert_eq!(runtime.cognitive.relation(), None);
        let changes = runtime.take_turn_transitions().join(" ");
        assert!(changes.contains("affect[proposal]"), "{changes}");
        assert!(!changes.contains("relation[proposal]"), "{changes}");
    }

    #[tokio::test]
    async fn delivered_message_feedback_is_valid_and_updates_working_state() {
        let conversation_id = ConversationId::new();
        let delivered_message_id = MessageId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(ActionModel { conversation_id }),
        )
        .expect("valid runtime");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let output = runtime
            .process_event_with_planner_and_actions(
                direct_message(conversation_id, PersonId::new()),
                &arbiter,
                &MappedActionPort {
                    message_id: delivered_message_id,
                },
            )
            .await
            .expect("mapped delivery should produce valid feedback");
        assert!(matches!(
            output,
            PlannedProcessingOutcome::Planned { feedback, .. }
                if feedback.len() == 2
                    && feedback.iter().any(|item| item.event_type == crate::EventType::MessageSent)
        ));
        let snapshot = runtime
            .state()
            .conversation(conversation_id)
            .expect("conversation state");
        assert_eq!(snapshot.last_message_id, Some(delivered_message_id));
        assert!(snapshot.last_bot_action_at.is_some());
    }

    #[test]
    fn message_sent_feedback_uses_one_timestamp_and_a_derived_trace() {
        let conversation_id = ConversationId::new();
        let parent = direct_message(conversation_id, PersonId::new());
        let message_id = MessageId::new();
        let action =
            crate::ProposedAction::send_message(conversation_id, MessageContent::text("delivered"))
                .expect("valid action");
        let result = ActionResult::Executed {
            receipt: ActionReceipt {
                action_id: action.action_id(),
                idempotency_key: action.idempotency_key().map(ToOwned::to_owned),
                admitted_at: Utc::now(),
            },
            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered {
                external_reference: Some("qq-message:42".to_owned()),
                message_id: Some(message_id),
                conversation_id: Some(conversation_id),
            }),
        };

        let feedback = message_sent_event(&parent, &action, &result, 8)
            .expect("mapped delivery should create feedback");
        feedback.validate(8).expect("feedback must be valid");
        assert_eq!(feedback.trace().parent_event_id(), Some(parent.id()));
        let WorldEventKind::MessageSent(sent) = feedback.kind() else {
            panic!("feedback must describe a sent message");
        };
        assert_eq!(sent.message_id, message_id);
        assert_eq!(sent.timestamp, feedback.occurred_at());
        assert_eq!(
            sent.content.as_ref().map(MessageContent::as_text),
            Some("delivered")
        );
    }

    #[test]
    fn delivered_reach_out_uses_the_outcome_conversation_for_message_sent() {
        let source_conversation_id = ConversationId::new();
        let delivered_conversation_id = ConversationId::new();
        let parent = direct_message(source_conversation_id, PersonId::new());
        let message_id = MessageId::new();
        let action = crate::ProposedAction::reach_out(
            PersonId::new(),
            MessageContent::text("checking in"),
            crate::ProactiveMotive::FollowUp,
        )
        .expect("valid reach-out action");
        let result = ActionResult::Executed {
            receipt: ActionReceipt {
                action_id: action.action_id(),
                idempotency_key: action.idempotency_key().map(ToOwned::to_owned),
                admitted_at: Utc::now(),
            },
            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered {
                external_reference: Some("qq-message:43".to_owned()),
                message_id: Some(message_id),
                conversation_id: Some(delivered_conversation_id),
            }),
        };

        let feedback = message_sent_event(&parent, &action, &result, 8)
            .expect("mapped reach-out should create feedback");
        feedback.validate(8).expect("feedback must be valid");
        assert_eq!(
            feedback.scope(),
            EventScope::Conversation {
                conversation_id: delivered_conversation_id
            }
        );
        let WorldEventKind::MessageSent(sent) = feedback.kind() else {
            panic!("feedback must describe a sent message");
        };
        assert_eq!(sent.message_id, message_id);
        assert_eq!(sent.conversation_id, delivered_conversation_id);
        assert_eq!(
            sent.content.as_ref().map(MessageContent::as_text),
            Some("checking in")
        );
    }

    #[test]
    fn data_erasure_conversation_limit_counts_unique_ids() {
        let repeated = ConversationId::new();
        let deduplicated = bounded_conversation_ids(std::iter::repeat_n(
            repeated,
            MAX_DATA_ERASURE_CONVERSATIONS + 1,
        ))
        .expect("duplicates must not consume the unique-id budget");
        assert_eq!(deduplicated, vec![repeated]);

        let too_many = (0..=MAX_DATA_ERASURE_CONVERSATIONS)
            .map(|_| ConversationId::new())
            .collect::<Vec<_>>();
        assert_eq!(
            bounded_conversation_ids(too_many),
            Err(DataErasureError::TooManyConversations {
                maximum: MAX_DATA_ERASURE_CONVERSATIONS,
            })
        );
    }

    #[tokio::test]
    async fn data_erasure_forgets_the_prediction_errors_of_the_erased_scope() {
        let erased_person = PersonId::new();
        let erased_conversation = ConversationId::new();
        let kept_conversation = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");

        // 两个作用域各留一条已经过期的预期：一条属于要被擦掉的那个人，一条不属于他。
        for conversation_id in [erased_conversation, kept_conversation] {
            let promised = spoken_message(
                conversation_id,
                PersonId::new(),
                ConversationKind::Direct,
                "我晚上再跟你说",
            );
            assert!(
                runtime
                    .register_conversation_expectation(
                        &promised,
                        crate::Expectation::new(
                            crate::ActionId::new(),
                            crate::executive::ExpectedEventPattern::MessageContains(
                                "我回来了".to_owned(),
                            ),
                            0.8,
                            Some(Utc::now() - chrono::Duration::minutes(5)),
                        ),
                    )
                    .expect("registering the expectation")
            );
        }

        // 任何一个事件路过，都会顺手结算已经过期的预期——她这里没有别的时钟。
        handle
            .submit(WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::Normal,
                WorldEventKind::IdleTick,
            ))
            .await
            .expect("submitting an idle tick");
        let _ = runtime.process_next().await.expect("the tick is observed");
        assert_eq!(
            runtime.predictions().tracked_scopes(),
            2,
            "两条落空的预期各留下一个作用域"
        );

        // 擦除命令要靠运行时自己的循环消化（它处理完命令会继续等下一条，不返回），
        // 所以把循环交给一个驱动器，回执由它送到。
        let driver = tokio::spawn(async move {
            while runtime.process_next().await.is_some() {}
            runtime
        });
        let erasure = handle
            .begin_data_erasure(erased_person, [erased_conversation])
            .await;
        assert!(erasure.is_ok(), "begin erasure: {erasure:?}");
        drop(handle);
        let runtime = driver.await.expect("runtime driver should join");

        let now = Utc::now();
        assert_eq!(
            runtime.predictions().pressure_for(
                &ExecutiveScope::Conversation {
                    conversation_id: erased_conversation,
                },
                now,
            ),
            0.0,
            "擦掉的那个作用域不该还有误差压力"
        );
        assert!(
            runtime.predictions().pressure_for(
                &ExecutiveScope::Conversation {
                    conversation_id: kept_conversation,
                },
                now,
            ) > 0.0,
            "擦除不能顺手清掉别人的误差"
        );
        assert_eq!(runtime.predictions().tracked_scopes(), 1);
    }

    /// 往 `runtime` 的离线念头里塞一条**指定归属**的念头（测试夹具）。
    ///
    /// 走的是生产同一入口 `OfflineThoughts::insert`：念头本身按 `think_offline`
    /// 那条路造（`ThoughtSource::MemoryRecall` 的正文就是记忆的原文），只是绕开了
    /// "先让复盘那一拍真的想出来"这一段与本题无关的准备。
    fn seed_offline_thought(runtime: &mut CognitiveRuntime, owner: Owner, subject: &str) {
        let now = Utc::now();
        let thought = crate::Thought::new(
            crate::ThoughtSource::MemoryRecall,
            subject,
            0.9,
            1.0,
            now,
            Some(runtime.thought_tuning.half_life),
        )
        .expect("valid thought");
        let tuning = runtime.thought_tuning;
        runtime.offline_thoughts.insert(owner, thought, now, tuning);
    }

    /// **擦除一个人，连他折成的念头一起带走。**
    ///
    /// 念头正文是被召回记忆的原文，所以"擦除只清认知状态与预测账本"留下的是一条
    /// 跨会话的隐私泄漏：他删掉的那段话会以一条念头的形式出现在**另一个会话**的
    /// 提示词里，而且念头寿命默认三个小时，不是一眨眼就过去。
    ///
    /// 判据三侧一起给，才排除"压根什么都没清"这种巧合：被点名的两档归属（他本人、
    /// 他的直接会话）一条不剩，**别人的那条必须还在**。
    #[tokio::test]
    async fn erasure_takes_the_offline_thoughts_of_the_erased_scope_with_it() {
        let erased_person = PersonId::new();
        let erased_conversation = ConversationId::new();
        let kept_conversation = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");

        seed_offline_thought(
            &mut runtime,
            Owner::Person(erased_person),
            "他私下跟我说的那件事",
        );
        seed_offline_thought(
            &mut runtime,
            Owner::Conversation(erased_conversation),
            "他要删掉的那段话",
        );
        seed_offline_thought(
            &mut runtime,
            Owner::Conversation(kept_conversation),
            "别人跟我说的事",
        );

        let driver = tokio::spawn(async move {
            while runtime.process_next().await.is_some() {}
            runtime
        });
        let erasure = handle
            .begin_data_erasure(erased_person, [erased_conversation])
            .await;
        assert!(erasure.is_ok(), "begin erasure: {erasure:?}");
        drop(handle);
        let runtime = driver.await.expect("runtime driver should join");

        let subjects = runtime.offline_thoughts().map(crate::Thought::subject);
        let subjects = subjects.collect::<Vec<_>>();
        assert!(
            !subjects.contains(&"他私下跟我说的那件事"),
            "擦掉的那个人本人名下的念头还在：{subjects:?}"
        );
        assert!(
            !subjects.contains(&"他要删掉的那段话"),
            "被擦会话的念头还在：{subjects:?}"
        );
        assert!(
            subjects.contains(&"别人跟我说的事"),
            "擦除不能顺手清掉别人的念头：{subjects:?}"
        );
    }

    /// **一个会话的念头不会进另一个会话的回合。**
    ///
    /// 擦除清的是"已经被删的人"，这一条管的是更前面那道门：装配时必须按归属取，
    /// 否则 A 的关系里的心事会出现在 B 的回合里——同一个人删不掉的那部分也一样。
    #[tokio::test]
    async fn a_turn_only_carries_the_offline_thoughts_of_its_own_scope() {
        let conversation_id = ConversationId::new();
        let other_conversation = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");

        seed_offline_thought(
            &mut runtime,
            Owner::Conversation(conversation_id),
            "这一段关系里的心事",
        );
        seed_offline_thought(
            &mut runtime,
            Owner::Conversation(other_conversation),
            "另一段关系里的心事",
        );

        // 走生产上同一段装配：路由那一段 + 上下文水合那一段（离线念头是在后一段里
        // 按归属并进来的）。
        let input = runtime
            .prepare_turn_input(direct_message(conversation_id, PersonId::new()), true)
            .await
            .expect("turn input");
        let input = runtime.hydrate_planner_context(input).await;
        let subjects = input
            .thoughts
            .iter()
            .map(crate::Thought::subject)
            .collect::<Vec<_>>();
        assert!(
            subjects.contains(&"这一段关系里的心事"),
            "本会话的离线念头必须进这一轮：{subjects:?}"
        );
        assert!(
            !subjects.contains(&"另一段关系里的心事"),
            "另一个会话的念头不该进这一轮：{subjects:?}"
        );
    }

    #[tokio::test]
    async fn data_erasure_commands_form_a_fifo_blocking_barrier() {
        let person_id = PersonId::new();
        let other_person = PersonId::new();
        let direct_conversation = ConversationId::new();
        let shared_conversation = ConversationId::new();
        let prior_direct = direct_message(direct_conversation, person_id);
        let prior_shared = group_message(shared_conversation, person_id);
        let prior_ids = [prior_direct.id(), prior_shared.id()];
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        let (observed_sender, mut observed_receiver) = tokio::sync::mpsc::unbounded_channel();
        let driver = tokio::spawn(async move {
            while let Some(outcome) = runtime.process_next().await {
                if let ProcessingOutcome::Observed(observation) = outcome {
                    observed_sender
                        .send(observation.event_id)
                        .expect("observation receiver should remain open");
                }
            }
            runtime
        });

        handle.submit(prior_direct).await.expect("enqueue direct");
        handle.submit(prior_shared).await.expect("enqueue shared");
        assert_eq!(
            handle
                .begin_data_erasure(person_id, [direct_conversation])
                .await
                .expect("begin barrier"),
            1
        );
        for expected in prior_ids {
            assert_eq!(observed_receiver.recv().await, Some(expected));
        }

        handle
            .submit(direct_message(direct_conversation, person_id))
            .await
            .expect("enqueue blocked direct message");
        handle
            .submit(group_message(shared_conversation, person_id))
            .await
            .expect("enqueue blocked sender message");
        handle
            .submit(due_event(direct_conversation, OpenLoopId::new()))
            .await
            .expect("enqueue blocked direct due event");
        let unrelated = group_message(shared_conversation, other_person);
        let unrelated_id = unrelated.id();
        handle
            .submit(unrelated)
            .await
            .expect("enqueue unrelated event");
        assert!(
            handle
                .end_data_erasure(person_id)
                .await
                .expect("end barrier")
        );
        assert_eq!(observed_receiver.recv().await, Some(unrelated_id));
        assert!(observed_receiver.try_recv().is_err());

        let resumed = direct_message(direct_conversation, person_id);
        let resumed_id = resumed.id();
        handle.submit(resumed).await.expect("enqueue resumed event");
        assert_eq!(observed_receiver.recv().await, Some(resumed_id));

        drop(handle);
        let runtime = driver.await.expect("runtime driver should join");
        let direct = runtime
            .state()
            .conversation(direct_conversation)
            .expect("post-erasure direct state should be recreated");
        assert_eq!(direct.active_people, vec![person_id]);
        let shared = runtime
            .state()
            .conversation(shared_conversation)
            .expect("shared state should remain");
        assert_eq!(shared.active_people, vec![other_person]);
    }

    #[test]
    fn erasure_barrier_blocks_derived_events_by_trusted_actor() {
        let person_id = PersonId::new();
        let other_person = PersonId::new();
        let conversation_id = ConversationId::new();
        let erasure = super::DataErasureState {
            conversations_by_person: std::collections::HashMap::from([(
                person_id,
                vec![conversation_id],
            )]),
            standalone_conversations: std::collections::HashSet::new(),
            blocked_conversations: std::collections::HashSet::from([conversation_id]),
        };
        // A derived, Global-scoped event carrying the erased actor must be
        // blocked even though its scope alone would not match the barrier.
        let derived = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Low,
            WorldEventKind::IdleTick,
        )
        .with_actor(person_id);
        assert!(erasure.blocks(&derived));
        // A Global event whose actor is a different (non-erased) person, or has
        // no actor at all, is not blocked by the actor rule.
        let unrelated = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Low,
            WorldEventKind::IdleTick,
        )
        .with_actor(other_person);
        assert!(!erasure.blocks(&unrelated));
        let bare = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Low,
            WorldEventKind::IdleTick,
        );
        assert!(!erasure.blocks(&bare));
    }

    #[tokio::test]
    async fn conversation_data_erasure_purges_state_and_discards_late_feedback_in_fifo() {
        let conversation_id = ConversationId::new();
        let unrelated_conversation = ConversationId::new();
        let person_id = PersonId::new();
        let prior = group_message(conversation_id, person_id);
        let prior_id = prior.id();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        let (observed_sender, mut observed_receiver) = tokio::sync::mpsc::unbounded_channel();
        let driver = tokio::spawn(async move {
            while let Some(outcome) = runtime.process_next().await {
                if let ProcessingOutcome::Observed(observation) = outcome {
                    observed_sender
                        .send(observation.event_id)
                        .expect("observation receiver should remain open");
                }
            }
            runtime
        });

        handle.submit(prior).await.expect("enqueue prior event");
        assert!(
            handle
                .begin_conversation_data_erasure(conversation_id)
                .await
                .expect("begin conversation barrier")
        );
        assert_eq!(observed_receiver.recv().await, Some(prior_id));

        let sent_at = Utc::now();
        handle
            .submit(WorldEvent::new(
                sent_at,
                EventScope::Conversation { conversation_id },
                EventPriority::High,
                WorldEventKind::ActionSucceeded(crate::ActionSucceededEvent {
                    idempotency_key: "late-action".to_string(),
                }),
            ))
            .await
            .expect("enqueue late action receipt");
        let message_sent_at = Utc::now();
        handle
            .submit(WorldEvent::new(
                message_sent_at,
                EventScope::Conversation { conversation_id },
                EventPriority::High,
                WorldEventKind::MessageSent(crate::MessageSentEvent {
                    message_id: MessageId::new(),
                    conversation_id,
                    timestamp: message_sent_at,
                    content: None,
                }),
            ))
            .await
            .expect("enqueue late message receipt");
        let unrelated = group_message(unrelated_conversation, person_id);
        let unrelated_id = unrelated.id();
        handle
            .submit(unrelated)
            .await
            .expect("enqueue unrelated event");
        assert!(
            handle
                .end_conversation_data_erasure(conversation_id)
                .await
                .expect("end conversation barrier")
        );
        assert_eq!(observed_receiver.recv().await, Some(unrelated_id));
        assert!(observed_receiver.try_recv().is_err());

        drop(handle);
        let runtime = driver.await.expect("runtime driver should join");
        assert!(runtime.state().conversation(conversation_id).is_none());
        assert!(
            runtime
                .state()
                .conversation(unrelated_conversation)
                .is_some()
        );
    }

    #[tokio::test]
    async fn conversation_data_erasure_batch_covers_every_stale_canonical_id_atomically() {
        let first_conversation = ConversationId::new();
        let stale_remap = ConversationId::new();
        let person_id = PersonId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        let driver = tokio::spawn(async move {
            while runtime.process_next().await.is_some() {}
            runtime
        });

        handle
            .submit(group_message(first_conversation, person_id))
            .await
            .expect("enqueue first conversation");
        handle
            .submit(group_message(stale_remap, person_id))
            .await
            .expect("enqueue stale remap");
        assert_eq!(
            handle
                .begin_conversation_data_erasures([first_conversation, stale_remap])
                .await
                .expect("begin conversation barriers"),
            2
        );

        handle
            .submit(group_message(first_conversation, person_id))
            .await
            .expect("enqueue blocked first conversation");
        handle
            .submit(group_message(stale_remap, person_id))
            .await
            .expect("enqueue blocked stale remap");
        assert_eq!(
            handle
                .end_conversation_data_erasures([first_conversation, stale_remap])
                .await
                .expect("end conversation barriers"),
            2
        );

        drop(handle);
        let runtime = driver.await.expect("runtime driver should join");
        assert!(runtime.state().conversation(first_conversation).is_none());
        assert!(runtime.state().conversation(stale_remap).is_none());
    }

    #[tokio::test]
    async fn data_erasure_commands_fail_cleanly_after_runtime_closes() {
        let (handle, runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        drop(runtime);
        assert_eq!(
            handle
                .begin_data_erasure(PersonId::new(), std::iter::empty())
                .await,
            Err(DataErasureError::RuntimeClosed)
        );
        assert_eq!(
            handle.end_data_erasure(PersonId::new()).await,
            Err(DataErasureError::RuntimeClosed)
        );
        assert_eq!(
            handle
                .begin_conversation_data_erasure(ConversationId::new())
                .await,
            Err(DataErasureError::RuntimeClosed)
        );
        assert_eq!(
            handle
                .end_conversation_data_erasure(ConversationId::new())
                .await,
            Err(DataErasureError::RuntimeClosed)
        );
    }

    #[tokio::test]
    async fn low_priority_events_drop_when_the_bounded_queue_is_full() {
        let (handle, mut runtime) = CognitiveRuntime::new(RuntimeConfig {
            event_queue_capacity: 1,
            ..RuntimeConfig::default()
        })
        .expect("valid runtime");

        assert_eq!(
            handle.submit(event(EventPriority::Low)).await,
            Ok(Admission::Accepted)
        );
        assert_eq!(
            handle.submit(event(EventPriority::Low)).await,
            Ok(Admission::DroppedAtCapacity)
        );
        assert!(matches!(
            runtime.process_next().await,
            Some(ProcessingOutcome::Observed(_))
        ));
    }

    #[tokio::test]
    async fn critical_events_wait_for_capacity_instead_of_dropping() {
        let (handle, mut runtime) = CognitiveRuntime::new(RuntimeConfig {
            event_queue_capacity: 1,
            ..RuntimeConfig::default()
        })
        .expect("valid runtime");
        handle
            .submit(event(EventPriority::Low))
            .await
            .expect("first event should fit");

        let submitter = tokio::spawn({
            let handle = handle.clone();
            async move { handle.submit(event(EventPriority::Critical)).await }
        });
        tokio::task::yield_now().await;
        assert!(!submitter.is_finished());

        runtime.process_next().await.expect("first event");
        assert_eq!(
            submitter.await.expect("submission task should join"),
            Ok(Admission::Accepted)
        );
        runtime.process_next().await.expect("critical event");
        assert_eq!(runtime.state().global_version(), 2);
    }

    #[tokio::test]
    async fn admission_rejects_events_beyond_the_runtime_trace_limit() {
        let (handle, runtime) = CognitiveRuntime::new(RuntimeConfig {
            max_trace_depth: 1,
            ..RuntimeConfig::default()
        })
        .expect("valid runtime");
        let root = event(EventPriority::Normal);
        let child = WorldEvent::derived_from(
            &root,
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::IdleTick,
            2,
        )
        .expect("first child");
        let grandchild = WorldEvent::derived_from(
            &child,
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::IdleTick,
            2,
        )
        .expect("second child");
        let event_id = grandchild.id();

        assert!(matches!(
            handle.submit(grandchild).await,
            Err(SubmitError::InvalidEvent {
                event,
                error: EventValidationError::TraceDepthExceeded {
                    depth: 2,
                    maximum: 1,
                },
            }) if event.id() == event_id
        ));
        assert_eq!(runtime.state().global_version(), 0);
    }

    #[tokio::test]
    async fn closed_runtime_returns_the_reliable_event_to_the_host() {
        let (handle, runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        drop(runtime);
        let reliable = event(EventPriority::Critical);
        let event_id = reliable.id();

        assert!(matches!(
            handle.submit(reliable).await,
            Err(SubmitError::RuntimeClosed(event)) if event.id() == event_id
        ));
    }

    #[tokio::test]
    async fn accepted_reliable_event_is_returned_when_state_rejects_it() {
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        let conversation_id = ConversationId::new();
        let message = |conversation_kind| {
            WorldEvent::message_received(
                EventPriority::Critical,
                MessageReceivedEvent {
                    message_id: MessageId::new(),
                    conversation_id,
                    sender: PersonId::new(),
                    content: MessageContent::text("hello"),
                    reply_to: None,
                    timestamp: Utc::now(),
                    conversation_kind,
                    addressed_to_agent: false,
                    replies_to_agent: false,
                    continuation_to_agent: false,
                    stop_requested: false,
                    explicit_request: false,
                    visible_reply_allowed: true,
                },
            )
        };
        handle
            .submit(message(ConversationKind::Group))
            .await
            .expect("first event should be accepted");
        assert!(matches!(
            runtime.process_next().await,
            Some(ProcessingOutcome::Observed(_))
        ));
        let conflicting = message(ConversationKind::Direct);
        let event_id = conflicting.id();
        handle
            .submit(conflicting)
            .await
            .expect("validated event should be admitted");

        assert!(matches!(
            runtime.process_next().await,
            Some(ProcessingOutcome::RejectedState {
                event,
                error: crate::state::working::WorkingStateError::ConversationKindMismatch,
            }) if event.id() == event_id
        ));
    }

    #[tokio::test]
    async fn optional_mind_provider_hydrates_replayable_planner_input() {
        let timestamp = Utc::now();
        let self_model = SelfModel::seed_yunxi(timestamp);
        let snapshot = MindSnapshot::new(
            Some(SelfModelSnapshot::from_model(&self_model).expect("self snapshot")),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            MindInfluenceMode::Shadow,
            7,
            timestamp,
        )
        .expect("valid mind snapshot");
        let (_, runtime) = CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        let runtime =
            runtime.with_mind_snapshot_provider(Arc::new(StaticMindProvider { snapshot }));
        let input = runtime
            .planner_input_with_context(direct_message(ConversationId::new(), PersonId::new()))
            .await;

        assert_eq!(input.mind.version(), 7);
        assert_eq!(input.mind.influence_mode(), MindInfluenceMode::Shadow);
        assert_eq!(
            input
                .mind
                .self_model()
                .expect("self model")
                .identity()
                .name(),
            "芸汐"
        );
    }

    #[tokio::test]
    async fn services_container_installs_mind_provider_for_any_host() {
        let timestamp = Utc::now();
        let snapshot = MindSnapshot::new(
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            MindInfluenceMode::Shadow,
            11,
            timestamp,
        )
        .expect("valid mind snapshot");
        let services = CoreServices::with_model(FakeModel)
            .with_mind_snapshot_provider(Arc::new(StaticMindProvider { snapshot }));
        let (_, runtime) = CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
            .expect("runtime with shared services");
        let input = runtime
            .planner_input_with_context(direct_message(ConversationId::new(), PersonId::new()))
            .await;

        assert_eq!(input.mind.version(), 11);
        assert_eq!(input.mind.influence_mode(), MindInfluenceMode::Shadow);
    }

    #[tokio::test]
    async fn mind_timeout_fails_soft_to_v1_empty_snapshot() {
        let (_, mut runtime) = CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        runtime.install_mind_snapshot_provider(Arc::new(SlowMindProvider));
        runtime.set_mind_snapshot_timeout(std::time::Duration::from_millis(1));
        let started = std::time::Instant::now();
        let input = runtime
            .planner_input_with_context(direct_message(ConversationId::new(), PersonId::new()))
            .await;

        assert!(input.mind.is_empty());
        assert!(started.elapsed() < std::time::Duration::from_millis(25));
    }

    #[tokio::test]
    async fn runtime_without_mind_provider_preserves_v1_empty_snapshot() {
        let (_, runtime) = CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        let input = runtime
            .planner_input_with_context(direct_message(ConversationId::new(), PersonId::new()))
            .await;

        assert!(input.mind.is_empty());
        assert_eq!(input.mind.influence_mode(), MindInfluenceMode::Disabled);
    }

    #[test]
    fn runtime_rejects_zero_and_excessive_queue_capacities_without_panicking() {
        assert_eq!(
            CognitiveRuntime::new(RuntimeConfig {
                event_queue_capacity: 0,
                ..RuntimeConfig::default()
            })
            .expect_err("zero capacity must fail"),
            RuntimeConfigError::ZeroQueueCapacity
        );
        assert_eq!(
            CognitiveRuntime::new(RuntimeConfig {
                event_queue_capacity: 4_097,
                ..RuntimeConfig::default()
            })
            .expect_err("excessive capacity must fail"),
            RuntimeConfigError::QueueCapacityTooLarge { value: 4_097 }
        );
    }

    /// 第五步 + 收尾：**落盘词汇只有一个拼写，旧拼写读不出来是故意的**。
    ///
    /// `DecisionActionKind` 落在 `yunxi_decision_records.record` 与
    /// `yunxi_executive_snapshots.snapshot` 的 JSONB 里。第五步改名之后，先用一次数据
    /// 归一化把库里已有的旧拼写全部改写过来（生产库实测旧值归零），然后**删掉别名与
    /// 四个历史变体**：Core 这一侧不留读兼容。
    ///
    /// 旧拼写读不出来是有信息量的——它意味着"库里还有没归一化的值"，那是数据问题，
    /// 该在数据层修；让类型系统长期背着第二套词汇，只会让"这个概念现在叫什么"变得
    /// 没有唯一答案。这条测试同时挡住"顺手又把别名加回来"。
    #[test]
    fn decision_records_have_exactly_one_persisted_spelling_per_concept() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let reply = crate::CognitiveIntent::reply(conversation_id, MessageContent::text("我在"));
        assert_eq!(
            super::decision_action_kind_from_intent(&reply),
            Some(DecisionActionKind::Speak)
        );
        let reach_out = crate::CognitiveIntent::proactive(
            person_id,
            MessageContent::text("在吗"),
            crate::ProactiveMotive::CheckIn,
            crate::SpeakMedium::Message,
        );
        assert_eq!(
            super::decision_action_kind_from_intent(&reach_out),
            Some(DecisionActionKind::Speak)
        );
        // 动作那一侧走的是同一条判据。
        let reply_action = crate::ProposedAction::speak(
            crate::SpeakTarget::Conversation(conversation_id),
            crate::SpeakMedium::Message,
            MessageContent::text("我在"),
            true,
            None,
        )
        .expect("valid reply");
        assert_eq!(
            super::decision_action_kind_from_proposed_action(&reply_action),
            Some(DecisionActionKind::Speak)
        );
        let act_action =
            crate::ProposedAction::use_tool("time.now", "{}", crate::ActionScope::Global)
                .expect("valid act action");
        assert_eq!(
            super::decision_action_kind_from_proposed_action(&act_action),
            Some(DecisionActionKind::Act)
        );

        // 产出与读取都只有这一个拼写。
        for (kind, spelling) in [
            (DecisionActionKind::Speak, "speak"),
            (DecisionActionKind::Act, "act"),
        ] {
            assert_eq!(
                serde_json::to_value(kind).expect("serialize"),
                serde_json::json!(spelling)
            );
            assert_eq!(
                serde_json::from_value::<DecisionActionKind>(serde_json::json!(spelling))
                    .expect("当前拼写必须读得出来"),
                kind
            );
        }

        // 旧拼写——改过名的三个，以及第三步之后不再产出的四个——都必须**读不出来**。
        for legacy in [
            "send_message",
            "reach_out",
            "use_tool",
            "create_open_loop",
            "resolve_open_loop",
            "start_goal",
            "cancel_goal",
        ] {
            assert!(
                serde_json::from_value::<DecisionActionKind>(serde_json::json!(legacy)).is_err(),
                "旧拼写 {legacy} 不该还能读出来：Core 不留读兼容"
            );
        }
    }

    /// 台账 §6.4：两套契约的失败语义**不能混**。
    ///
    /// 同一件"结果未知"的事，表达侧说的是"话可能说出去了"，作为侧说的是"动作可能
    /// 跑了"。模型看到的类别名必须分开，否则"工具没跑出结果"会被当成"消息没送到"，
    /// 她下一轮的话就会基于一个错误的前提。
    #[test]
    fn the_two_contracts_report_indeterminacy_differently() {
        let conversation_id = ConversationId::new();
        let parent = direct_message(conversation_id, PersonId::new());
        let receipt = |key: &str| ActionReceipt {
            action_id: None,
            idempotency_key: Some(key.to_owned()),
            admitted_at: Utc::now(),
        };

        // 表达的不确定 → 投递的说法。
        let speak =
            crate::ProposedAction::send_message(conversation_id, MessageContent::text("在吗"))
                .expect("valid reply");
        let expression = super::action_result_event(
            &parent,
            &speak,
            &ActionResult::Executed {
                receipt: receipt("expression"),
                outcome: crate::ActionOutcome::Expression(
                    ExpressionOutcome::DeliveryIndeterminate {
                        reason: "channel cancelled".to_owned(),
                        conversation_id: Some(conversation_id),
                    },
                ),
            },
            8,
        )
        .expect("an indeterminate expression still produces feedback");
        assert!(
            matches!(expression.kind(), WorldEventKind::ActionFailed(failed)
                if failed.error_category.starts_with("delivery_indeterminate")),
            "表达的未知必须说'投递不确定': {:?}",
            expression.kind()
        );

        // 作为的不确定 → 动作的说法，**而且换一条跟进路径**（工具那条）。
        let tool = crate::ProposedAction::use_tool(
            "time.now",
            "{}",
            crate::ActionScope::Conversation(conversation_id),
        )
        .expect("valid tool action");
        let act = ActionResult::Executed {
            receipt: receipt("act"),
            outcome: crate::ActionOutcome::Act(ActOutcome::Indeterminate {
                operation: "time.now".to_owned(),
                reason: "adapter timed out".to_owned(),
            }),
        };
        let tool_event = super::tool_failure_follow_up_event(&parent, &tool, &act, 8)
            .expect("an indeterminate tool must produce a follow-up for the model");
        assert!(
            matches!(tool_event.kind(), WorldEventKind::ToolFailed(failed)
                if failed.error_category == "tool_indeterminate"
                    && failed.operation == "time.now"),
            "作为的未知必须说'工具不确定': {:?}",
            tool_event.kind()
        );
        // 同一件事在"事件之类"上也说得出自己的名字。
        assert!(
            matches!(
                super::action_result_event(&parent, &tool, &act, 8)
                    .map(|event| event.kind().clone()),
                Some(WorldEventKind::ActionFailed(failed))
                    if failed.error_category.starts_with("tool_indeterminate")
            ),
            "动作层面的类别名也要分开"
        );
    }

    // ======================================================================
    // 人格连续性场景
    //
    // 上面那些测试问的是"某个机制对不对"；这一组问的是另一件事：
    // **她是不是一直存在。** 每一条都同时断言"她决定了什么"和"她为此花了
    // 多少代价（模型调用次数）"，因为"该沉默时沉默"和"该说话时说话"一样是行为。
    // ======================================================================

    /// 记下它看到的每一次 `PlannerInput`，并复读它被要求说的话。
    struct RecordingModel {
        calls: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<PlannerInput>>>,
    }

    impl RecordingModel {
        fn new() -> (Self, Arc<AtomicUsize>, Arc<Mutex<Vec<PlannerInput>>>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    calls: calls.clone(),
                    seen: seen.clone(),
                },
                calls,
                seen,
            )
        }
    }

    impl ModelBackend for RecordingModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen
                .lock()
                .expect("planner input recorder lock")
                .push(input.clone());
            Box::pin(async {
                Ok(DecisionPlan::silent().with_intent(crate::CognitiveIntent::noop()))
            })
        }
    }

    /// 模型用完整上下文把 Core 的沉默候选改成一次可见回复。
    struct ReconsideringExpressionModel {
        conversation_id: ConversationId,
        seen: Arc<Mutex<Vec<PlannerInput>>>,
    }

    impl ModelBackend for ReconsideringExpressionModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            self.seen
                .lock()
                .expect("planner input recorder lock")
                .push(input.clone());
            let conversation_id = self.conversation_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::Reply).with_intent(
                    crate::CognitiveIntent::reply(
                        conversation_id,
                        MessageContent::text("我想补一句"),
                    ),
                ))
            })
        }
    }

    /// 一条**没点她名**的群消息：她注意到了，但这句话不是冲她说的。
    ///
    /// 用 `High` 优先级是刻意的——它让这条消息走到 `Attend`，于是**表达闸门
    /// 真的会被执行**；如果它只是 `Normal`，注意力那一关就已经把它挡在模型之外，
    /// 测到的就不是本模块的判定了。
    fn ambient_group_message(
        conversation_id: ConversationId,
        sender: PersonId,
        text: &str,
    ) -> WorldEvent {
        WorldEvent::message_received(
            EventPriority::High,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id,
                sender,
                content: MessageContent::text(text),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Group,
                addressed_to_agent: false,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        )
    }

    fn spoken_message(
        conversation_id: ConversationId,
        sender: PersonId,
        kind: ConversationKind,
        text: &str,
    ) -> WorldEvent {
        WorldEvent::message_received(
            EventPriority::Normal,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id,
                sender,
                content: MessageContent::text(text),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: kind,
                addressed_to_agent: kind == ConversationKind::Group,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        )
    }

    fn silent_plan(outcome: &PlannedProcessingOutcome) -> bool {
        matches!(
            outcome,
            PlannedProcessingOutcome::Planned { plan, actions, .. }
                if actions.is_empty()
                    && plan
                        .intents
                        .iter()
                        .all(|intent| matches!(intent, crate::CognitiveIntent::Noop))
        )
    }

    /// **场景 1：普通消息。**
    ///
    /// 群里一句"哈哈哈"，没点她名，她也没有任何非提不可的事。
    ///
    /// 期望：Core 给出 `SILENCE` 候选，模型接受后仍然没有动作；但完整上下文
    /// 获得恰好一次改判机会。
    #[tokio::test]
    async fn scenario_1_ambient_chatter_gets_one_bounded_model_review() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let services = CoreServices::new(Arc::new(FakeModel));
        let (_, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        let (model, calls, seen) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));

        let outcome = runtime
            .process_event_with_planner_and_actions(
                ambient_group_message(conversation_id, person_id, "哈哈哈"),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn itself must not fail");

        assert!(silent_plan(&outcome), "旁听闲聊不该产出动作：{outcome:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "普通沉默候选应当得到一次有界模型复核"
        );
        let seen = seen.lock().expect("lock");
        let proposal = seen
            .first()
            .and_then(|input| input.expression_proposal.as_ref())
            .expect("模型必须看到 Core 的沉默候选");
        assert!(matches!(
            proposal.decision(),
            crate::ExpressionDecision::Silence(silence)
                if silence.reason() == crate::ExpressionSilenceReason::NotForHer
        ));
        // Core 的候选不只是躺在 `PlannerInput` 里：本体模型的输入必须真的把它渲染
        // 出来，否则"模型可以基于完整上下文改判"这条承诺没有载体。
        let rendered = crate::IntrinsicTurnContext::from_planner_input(
            seen.last().expect("模型看过的那一份输入还在"),
        )
        .render();
        assert!(
            rendered.contains("Core 的候选") && rendered.contains("这句话不是冲她来的"),
            "表达候选必须进模型输入：{rendered}"
        );
        drop(seen);
        // 候选与模型接受结果都要留下痕迹，否则"她为什么没说话"仍不可见。
        let decisions = runtime.executive().snapshot().recent_decisions;
        let last = decisions.last().expect("一次判定必须留下记录");
        assert_eq!(last.disposition, DecisionDisposition::Silent);
        assert!(
            last.reason_tags
                .contains(&crate::ExecutiveReasonTag::NotAddressedToHer),
            "理由应当是「这话不是冲她来的」：{:?}",
            last.reason_tags
        );
    }

    /// 普通沉默候选不是不可逆终点：模型看完完整上下文后可请求一次改判，
    /// 但产出的表达仍必须穿过 Core 的目标校验、仲裁和投递边界。
    #[tokio::test]
    async fn a_silence_candidate_can_be_reconsidered_once_and_still_crosses_core_constraints() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let services = CoreServices::new(Arc::new(FakeModel));
        let (_, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        runtime = runtime.with_planner(Planner::from_model(ReconsideringExpressionModel {
            conversation_id,
            seen: seen.clone(),
        }));
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(all_capabilities())
                .with_execution_timer(ExecutionTimer::Declared),
        );

        let outcome = runtime
            .process_event_with_planner_and_actions(
                ambient_group_message(conversation_id, person_id, "哈哈哈"),
                &arbiter,
                &FakeActionPort,
            )
            .await
            .expect("the reconsidered turn must complete");

        let PlannedProcessingOutcome::Planned { plan, actions, .. } = outcome else {
            panic!("the event should produce a planned outcome");
        };
        assert!(plan.requests_expression_reconsideration());
        assert_eq!(actions.len(), 1, "改判后的表达必须真的穿过动作边界");
        assert!(
            matches!(
                &actions[0],
                ActionResult::Executed {
                    outcome: crate::ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                    ..
                }
            ),
            "改判后的表达未成功投递：{:?}",
            actions[0]
        );

        let seen = seen.lock().expect("lock");
        let proposal = seen
            .first()
            .and_then(|input| input.expression_proposal.as_ref())
            .expect("模型必须先看到 Core 的候选");
        assert!(matches!(
            proposal.decision(),
            crate::ExpressionDecision::Silence(silence)
                if silence.reason() == crate::ExpressionSilenceReason::NotForHer
        ));
        drop(seen);

        let decisions = runtime.executive().snapshot().recent_decisions;
        let last = decisions.last().expect("改判必须留下决策记录");
        assert!(
            last.reason_tags
                .contains(&crate::ExecutiveReasonTag::NotAddressedToHer),
            "原始候选理由不能丢：{:?}",
            last.reason_tags
        );
        assert!(
            last.reason_tags
                .contains(&crate::ExecutiveReasonTag::ExpressionReconsidered),
            "模型的反向反馈必须可审计：{:?}",
            last.reason_tags
        );
    }

    /// **"这一轮不该有输出"这条前置约束也要真的省下一次调用。**
    ///
    /// 对方要求她停下（`stop_requested`）时，这不是"她决定沉默"，是这一轮
    /// 根本不存在输出。它走的是表达闸门最前面那道硬前置，而不是任何一条判定，
    /// 所以单独钉一条：**私聊 + 要求她停，仍然是 0 次模型调用**。
    #[tokio::test]
    async fn a_stop_request_never_reaches_the_model() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let services = CoreServices::new(Arc::new(FakeModel));
        let (_, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        let (model, calls, _) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));

        let mut event = spoken_message(
            conversation_id,
            person_id,
            ConversationKind::Direct,
            "别说了",
        );
        let WorldEventKind::MessageReceived(message) = event.kind().clone() else {
            unreachable!("helper always creates a received message")
        };
        let mut message = message;
        message.stop_requested = true;
        event = WorldEvent::message_received(EventPriority::Normal, message);

        let outcome = runtime
            .process_event_with_planner_and_actions(
                event,
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn must not fail");
        assert!(
            silent_plan(&outcome),
            "被要求停下时不该产出动作：{outcome:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "这一轮不该有输出，模型就不该被叫醒"
        );
        let decisions = runtime.executive().snapshot().recent_decisions;
        let last = decisions.last().expect("一次判定必须留下记录");
        assert!(
            last.reason_tags
                .contains(&crate::ExecutiveReasonTag::ReplyNotAllowed),
            "理由应当是「这一轮不该有输出」：{:?}",
            last.reason_tags
        );
    }

    /// **场景 2：高相关消息。**
    ///
    /// 私聊里一句"我今天辞职了。"——注意、情绪、表达冲动都该动起来，
    /// 并且 Core 必须把**一份带候选的表达提案**交给模型，让它做一次有界复核。
    #[tokio::test]
    async fn scenario_2_a_direct_message_earns_a_brief_and_a_call() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let (model, calls, seen) = RecordingModel::new();
        let services = CoreServices::new(Arc::new(FakeModel));
        let (_, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        runtime = runtime.with_planner(Planner::from_model(model));

        let outcome = runtime
            .process_event_with_planner_and_actions(
                spoken_message(
                    conversation_id,
                    person_id,
                    ConversationKind::Direct,
                    "我今天辞职了。",
                ),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("a direct message must plan");

        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let seen = seen.lock().expect("lock");
        let input = seen.first().expect("模型必须看到一次输入");
        let proposal = input
            .expression_proposal
            .as_ref()
            .expect("Core 必须把表达候选与约束交出去");
        assert!(matches!(
            proposal.decision(),
            crate::ExpressionDecision::Speak
        ));
        let brief = proposal.brief();
        assert_eq!(brief.motive(), crate::ExpressionMotive::CheckIn);
        assert!(
            brief.impulse() > 0.0,
            "交给模型的表达提案必须带着她此刻有多想说"
        );
        // 记忆编码判据也一起交出去了：模型不必自己猜这件事值不值得记。
        assert!(
            input.encoding.is_none_or(|encoding| encoding.admits()),
            "`encoding` 只带通过的判据；被否决的经历是 `None`"
        );
        drop(seen);

        // 这一轮的模型只说了一句 `Noop`：Core 说"她要开口"，而计划里一个字都没有。
        // 那处矛盾必须**留下痕迹**——"谁决定要不要说话"不能重新变得看不清。
        let decisions = runtime.executive().snapshot().recent_decisions;
        let last = decisions.last().expect("一次判定必须留下记录");
        assert!(
            last.reason_tags
                .contains(&crate::ExecutiveReasonTag::ExpressionDropped),
            "Core 判了开口而计划里没有表达，必须记为可见的矛盾：{:?}",
            last.reason_tags
        );
    }

    /// **她是怎样的人，会真的改变"她有多想说"。**
    ///
    /// 同一句话、同一份情绪、同一段关系，只有自模型里的稳定倾向不同。
    /// 断言用的是交给模型的表达提案上那个 `impulse`（它本来就是公开字段），
    /// 所以这是一条**单调性**断言，不是卡在某个阈值上的脆断言。
    #[tokio::test]
    async fn her_traits_move_the_impulse_the_model_receives() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();

        /// 用给定的稳定倾向造一份自模型快照；`None` 表示没有自模型。
        fn snapshot_for(
            personality: Option<crate::PersonalityFactors>,
            now: chrono::DateTime<Utc>,
        ) -> Option<MindSnapshot> {
            let factors = personality?;
            let traits = [
                (crate::TraitName::Curiosity, factors.curiosity()),
                (crate::TraitName::Playfulness, factors.playfulness()),
                (crate::TraitName::Independence, factors.independence()),
                (crate::TraitName::Empathy, factors.empathy()),
                (crate::TraitName::Directness, factors.directness()),
                (crate::TraitName::Patience, factors.patience()),
            ]
            .into_iter()
            .map(|(name, strength)| {
                crate::SelfTrait::new(name, strength, 0.8).expect("bounded trait")
            })
            .collect();
            let seed = SelfModel::seed_yunxi(now);
            let self_model = SelfModel::new(
                seed.identity().clone(),
                traits,
                seed.values().clone(),
                seed.limitations().to_vec(),
                Vec::new(),
                crate::MindSource::Seed,
                now,
                1,
            )
            .expect("valid self model");
            Some(
                MindSnapshot::new(
                    Some(SelfModelSnapshot::from_model(&self_model).expect("self snapshot")),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    MindInfluenceMode::Shadow,
                    7,
                    now,
                )
                .expect("valid mind snapshot"),
            )
        }

        async fn impulse_for(
            conversation_id: ConversationId,
            person_id: PersonId,
            personality: Option<crate::PersonalityFactors>,
        ) -> Option<f32> {
            let (_, mut runtime) =
                CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime builds");
            if let Some(snapshot) = snapshot_for(personality, Utc::now()) {
                runtime =
                    runtime.with_mind_snapshot_provider(Arc::new(StaticMindProvider { snapshot }));
            }
            let (model, _, seen) = RecordingModel::new();
            runtime = runtime.with_planner(Planner::from_model(model));
            let _ = runtime
                .process_event_with_planner_and_actions(
                    spoken_message(conversation_id, person_id, ConversationKind::Direct, "在吗"),
                    &ActionArbiter::new(ActionArbiterConfig::default()),
                    &FakeActionPort,
                )
                .await
                .expect("a direct message must plan");
            let seen = seen.lock().expect("lock");
            seen.last()
                .and_then(|input| input.expression_proposal.as_ref())
                .map(crate::ExpressionProposal::brief)
                .map(crate::ExpressionBrief::impulse)
        }

        let without = impulse_for(conversation_id, person_id, None)
            .await
            .expect("必须开口");
        let bold = impulse_for(
            conversation_id,
            person_id,
            Some(crate::PersonalityFactors::new(1.0, 1.0, 0.2, 0.8, 1.0, 0.2, 1.0).expect("valid")),
        )
        .await
        .expect("必须开口");
        let shy = impulse_for(
            conversation_id,
            person_id,
            Some(crate::PersonalityFactors::new(0.1, 0.1, 0.9, 0.2, 0.5, 1.0, 0.5).expect("valid")),
        )
        .await
        .expect("必须开口");

        assert!(
            bold > without && without > shy,
            "自模型必须真的进到判定里：外向 {bold} / 无自模型 {without} / 含蓄 {shy}"
        );
    }

    /// **校准回路必须真的改变后续行为，而不只是活在日志里。**
    ///
    /// 一条工具预期反复落空之后：
    ///
    /// 1. 那个工具**不再被端到模型面前**（工具选择真的变了）；
    /// 2. 它的置信度掉到"不值得试"；
    /// 3. **她自己那一层一动不动**——一个工具坏掉不该动摇全局自信。
    #[tokio::test]
    async fn a_repeatedly_failing_tool_is_withdrawn_without_touching_her_self_image() {
        let conversation_id = ConversationId::new();
        let person = PersonId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime builds");

        // 把同一个工具预期的落空写进账本。走的是 `note_tool_calibration` 那条
        // 同一条路（每一次工具预期结算时由 runtime 自己调），不是绕过它另造一份
        // 状态——所以这里量的就是生产路径上的行为。
        let now = Utc::now();
        for _ in 0..6 {
            assert!(
                runtime
                    .observe_tool_outcome("web.search", crate::ExpectationStatus::Expired, now)
                    .is_some(),
                "一次工具结果必须留下校准记录"
            );
        }

        assert!(
            runtime.tool_is_unusable("web.search", now),
            "连着落空六次的工具该被收起来"
        );
        assert_eq!(
            runtime.self_assessment().confidence(),
            None,
            "只坏了一个工具，她自己那一层不该有任何判断"
        );
        assert_eq!(runtime.self_assessment().confidence_factor(), 1.0);

        // 端到模型面前的那张表里不再有这个工具。
        let mut capabilities = all_capabilities();
        capabilities.actions.push(
            crate::ActionDescriptor::tool("web.search", crate::EffectScope::read(), false)
                .with_domain("search"),
        );
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(capabilities)
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let (model, _, seen) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));
        handle
            .submit(spoken_message(
                conversation_id,
                person,
                ConversationKind::Direct,
                "帮我查一下",
            ))
            .await
            .expect("submitting a message");

        let outcome = runtime
            .process_next_with_planner_and_actions(&arbiter, &FakeActionPort)
            .await
            .expect("the turn is due")
            .expect("the turn plans");
        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));

        let seen = seen.lock().expect("lock");
        let input = seen.last().expect("模型必须看到一次输入");
        assert!(
            !input.declares_tool("web.search"),
            "反复不准的工具这一轮不该再出现在能力表里"
        );
        assert!(
            input
                .tool_reliability
                .iter()
                .any(|record| record.scope().name() == "web.search"),
            "她最近在哪个工具上不准，规划必须看得见"
        );
    }

    /// **`Wait` 会去接它正在等的那件未结之事，而不是照抄一条新的。**
    ///
    /// `ExpressionWait` 带着"我在等谁"——等一件已有的未结之事时，那个 id 就是落点。
    /// 以前 runtime 不看它，只按 summary 字符串去重（措辞一变就多记一条），而且
    /// **那件事本身从来没被往后排过**。现在它先 defer 那一条。
    #[tokio::test]
    async fn a_wait_re_arms_the_open_loop_it_waits_on() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let open_loop_id = OpenLoopId::new();
        let due_at = Utc::now() + chrono::Duration::hours(3);
        let draft = OpenLoopDraft::new(
            Owner::Conversation(conversation_id),
            OpenLoopKind::FollowUp,
            "面试结果",
        )
        .expect("valid draft")
        .with_salience(100)
        .expect("valid salience")
        .with_due_at(Some(due_at));
        let pending = OpenLoop::from_draft(
            open_loop_id,
            &draft,
            // 过了 age_floor，年龄信号才能把它装进 activations；话题词袋已撤。
            Utc::now() - chrono::Duration::hours(2),
        )
        .expect("valid open loop");
        let loops = Arc::new(TestOpenLoopStore::with_loops(vec![pending]));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig {
                // 门槛压低一点，好让这一轮落在"想说"这一侧——用例要测的是 Wait
                // 之后那一步，不是门槛本身（门槛有自己的用例）。
                cognitive: crate::CognitiveParameters {
                    expression_threshold: 0.05,
                    ..crate::CognitiveParameters::default()
                },
                ..RuntimeConfig::default()
            },
            CoreServices::with_model(FakeModel).with_open_loops(loops.clone()),
        )
        .expect("runtime builds");

        // 一条旁听群聊。词面话题已撤，不能靠正文把知觉抬到 Attend；High 优先级
        // 让表达闸门真的跑起来。那件未结之事还没到点，判定落在 Wait。
        let event = ambient_group_message(conversation_id, person_id, "面试结果怎么样");
        let outcome = runtime
            .process_event_with_planner_and_actions(
                event,
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("turn completes");
        assert!(
            matches!(outcome, crate::PlannedProcessingOutcome::Planned { .. }),
            "这一轮该正常走完：{outcome:?}"
        );

        let deferred = loops
            .deferred
            .lock()
            .expect("open-loop recorder lock")
            .clone();
        assert_eq!(
            deferred
                .iter()
                .map(|(id, at)| (*id, *at))
                .collect::<Vec<_>>(),
            vec![(open_loop_id, Some(due_at))],
            "等待该去把那件未结之事往后排，而不是另记一条"
        );
        assert!(
            loops
                .created_owners
                .lock()
                .expect("open-loop create recorder lock")
                .is_empty(),
            "没有新造第二条未结之事"
        );
    }

    /// 痕迹的假账本：只留一份内存里的拷贝，够断言"维护写回了什么"。
    #[derive(Default)]
    struct TestTraceStore {
        traces: Mutex<Vec<crate::MemoryTrace>>,
        writes: AtomicUsize,
    }

    impl TestTraceStore {
        fn stored(&self, key: &str) -> Option<crate::MemoryTrace> {
            self.traces
                .lock()
                .expect("traces lock")
                .iter()
                .find(|trace| trace.key() == key)
                .cloned()
        }
    }

    impl crate::MemoryTraceStore for TestTraceStore {
        fn list<'a>(
            &'a self,
            _scopes: &'a [crate::MemoryScope],
            _since: chrono::DateTime<Utc>,
            _limit: usize,
        ) -> crate::platform::ports::MemoryTraceStoreFuture<'a, Vec<crate::MemoryTrace>> {
            Box::pin(async move { Ok(self.traces.lock().expect("traces lock").clone()) })
        }

        fn upsert<'a>(
            &'a self,
            trace: &'a crate::MemoryTrace,
        ) -> crate::platform::ports::MemoryTraceStoreFuture<'a, crate::MemoryTrace> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let mut traces = self.traces.lock().expect("traces lock");
                traces.retain(|existing| existing.key() != trace.key());
                traces.push(trace.clone());
                Ok(trace.clone())
            })
        }

        fn delete(
            &self,
            _scope: crate::MemoryScope,
            key: &str,
        ) -> crate::platform::ports::MemoryTraceStoreFuture<'_, bool> {
            let key = key.to_owned();
            Box::pin(async move {
                let mut traces = self.traces.lock().expect("traces lock");
                let before = traces.len();
                traces.retain(|trace| trace.key() != key);
                Ok(traces.len() != before)
            })
        }

        fn delete_scopes<'a>(
            &'a self,
            scopes: &'a [crate::MemoryScope],
        ) -> crate::platform::ports::MemoryTraceStoreFuture<'a, usize> {
            Box::pin(async move {
                let mut traces = self.traces.lock().expect("traces lock");
                let before = traces.len();
                traces.retain(|trace| !scopes.contains(&trace.scope()));
                Ok(before - traces.len())
            })
        }
    }

    /// **维护那一拍把沉下去的痕迹写回库里——阈值因此真的会翻面。**
    ///
    /// 激活度是按时间读出来的（`activation_at`），但读出来的衰减不会自己回到库里：
    /// 不落盘的话，一条半年前攒到 0.8 的痕迹今天还是 0.8，于是"他最近又提了一次"
    /// 会从半年前那个高度继续累加，一次平常的提起就能把它推过升格门槛。这条用例
    /// 走的是完整的那条路：喂一条老痕迹 → 跑维护那一拍 → 断言库里那个数真的沉了，
    /// 而**没沉的那些一条都不写**。
    #[tokio::test]
    async fn maintenance_settles_decayed_memory_traces() {
        let conversation_id = ConversationId::new();
        let scope = crate::MemoryScope::Conversation(conversation_id);
        let tuning = crate::TraceTuning::default();
        let now = Utc::now();
        let six_months_ago = now - chrono::Duration::days(180);
        // 维护那一拍跑在 13 小时之后：那一刻没人动过的痕迹都该沉一点。
        let tick_at = now + chrono::Duration::hours(13);
        let stale = crate::MemoryTrace::restore(
            scope,
            "项目又延期了",
            "项目又延期了",
            crate::MemoryKind::Event,
            // 半年前攒到 0.8：早该沉下去了。
            0.8,
            crate::EncodingStrength::restore(0.6, 60, true),
            2,
            six_months_ago,
            six_months_ago,
            None,
            3,
        )
        .expect("valid trace");
        let fresh = crate::MemoryTrace::restore(
            scope,
            "刚刚说过的事",
            "刚刚说过的事",
            crate::MemoryKind::Event,
            0.4,
            crate::EncodingStrength::restore(0.5, 50, true),
            1,
            now,
            // 就在这一拍之前刚被提起过：它没有可沉的量，因此不该被写。
            tick_at,
            None,
            1,
        )
        .expect("valid trace");
        let store = Arc::new(TestTraceStore {
            traces: Mutex::new(vec![stale.clone(), fresh.clone()]),
            writes: AtomicUsize::new(0),
        });
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_memory_traces(store.clone()),
        )
        .expect("runtime builds");
        // 维护那一拍按"最近见过的归属"挑作用域：先让她见过这个会话。
        let _ = runtime.process_event(ambient_group_message(
            conversation_id,
            PersonId::new(),
            "在吗",
        ));

        let reports = runtime.run_due_ticks(tick_at).await;
        assert!(
            reports.iter().any(|report| report
                .lines()
                .iter()
                .any(|line| line.what.contains("memory decay"))),
            "维护那一拍该把痕迹落盘这件事记在账上：{reports:?}"
        );

        let settled = store.stored("项目又延期了").expect("trace survives");
        assert!(
            settled.stored_activation() < 0.01,
            "半年没动过的痕迹该沉到底：{}",
            settled.stored_activation()
        );
        assert!(settled.version() > stale.version(), "写回要推进版本");
        assert!(
            !settled.is_ripe(tick_at, tuning),
            "沉下去之后它不该还够升格门槛"
        );

        let untouched = store.stored("刚刚说过的事").expect("trace survives");
        assert_eq!(
            untouched.version(),
            fresh.version(),
            "没有沉的那些一条都不该被写"
        );
        assert_eq!(
            store.writes.load(Ordering::SeqCst),
            1,
            "一次维护只写真正变过的那一条"
        );
    }

    /// **同一件事连着发生，第二次是强化那条记忆，不是再写一条。**
    ///
    /// 这条测试走的是生产路径：一个会话里同一条消息来两次，第二次让痕迹那层
    /// 认出"同一件事又发生了"。它守的是 `memory_trace::absorb` 在运行时里的接线
    /// ——痕迹账本读得到、吸收落得下、强化打到那条已有的记忆上。
    #[tokio::test]
    async fn a_recurring_experience_reinforces_instead_of_duplicating() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct RecordingTraceStore {
            traces: Mutex<Vec<crate::MemoryTrace>>,
        }

        impl crate::MemoryTraceStore for RecordingTraceStore {
            fn list<'a>(
                &'a self,
                _scopes: &'a [crate::MemoryScope],
                _since: chrono::DateTime<Utc>,
                _limit: usize,
            ) -> crate::platform::ports::MemoryTraceStoreFuture<'a, Vec<crate::MemoryTrace>>
            {
                Box::pin(async move { Ok(self.traces.lock().expect("traces lock").clone()) })
            }

            fn upsert<'a>(
                &'a self,
                trace: &'a crate::MemoryTrace,
            ) -> crate::platform::ports::MemoryTraceStoreFuture<'a, crate::MemoryTrace>
            {
                Box::pin(async move {
                    let mut traces = self.traces.lock().expect("traces lock");
                    traces.retain(|existing| existing.key() != trace.key());
                    traces.push(trace.clone());
                    Ok(trace.clone())
                })
            }

            fn delete(
                &self,
                _scope: crate::MemoryScope,
                key: &str,
            ) -> crate::platform::ports::MemoryTraceStoreFuture<'_, bool> {
                let key = key.to_owned();
                Box::pin(async move {
                    let mut traces = self.traces.lock().expect("traces lock");
                    let before = traces.len();
                    traces.retain(|trace| trace.key() != key);
                    Ok(traces.len() != before)
                })
            }

            fn delete_scopes<'a>(
                &'a self,
                scopes: &'a [crate::MemoryScope],
            ) -> crate::platform::ports::MemoryTraceStoreFuture<'a, usize> {
                Box::pin(async move {
                    let mut traces = self.traces.lock().expect("traces lock");
                    let before = traces.len();
                    traces.retain(|trace| !scopes.contains(&trace.scope()));
                    Ok(before - traces.len())
                })
            }
        }

        /// 记下每一次强化请求。
        #[derive(Default)]
        struct RecordingReinforceStore {
            reinforcements: Mutex<Vec<(crate::MemoryId, u8)>>,
        }

        impl MemoryStore for RecordingReinforceStore {
            fn remember<'a>(
                &'a self,
                draft: &'a MemoryDraft,
            ) -> crate::platform::ports::MemoryStoreFuture<'a, Memory> {
                Box::pin(async move {
                    Memory::from_draft(crate::MemoryId::new(), draft, Utc::now()).map_err(|error| {
                        crate::MemoryStoreError::InvalidRequest {
                            reason: error.to_string(),
                        }
                    })
                })
            }

            fn recall<'a>(
                &'a self,
                _query: &'a MemoryQuery,
            ) -> crate::platform::ports::MemoryStoreFuture<'a, Vec<Memory>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn forget(
                &self,
                _scope: crate::MemoryScope,
                _id: crate::MemoryId,
            ) -> crate::platform::ports::MemoryStoreFuture<'_, bool> {
                Box::pin(async { Ok(false) })
            }

            fn reinforce(
                &self,
                _scope: crate::MemoryScope,
                id: crate::MemoryId,
                gain: u8,
            ) -> crate::platform::ports::MemoryStoreFuture<'_, bool> {
                Box::pin(async move {
                    self.reinforcements
                        .lock()
                        .expect("reinforcement lock")
                        .push((id, gain));
                    Ok(true)
                })
            }
        }

        let conversation_id = ConversationId::new();
        let person = PersonId::new();
        let traces = Arc::new(RecordingTraceStore::default());
        let memories = Arc::new(RecordingReinforceStore::default());
        let services = CoreServices::new(Arc::new(FakeModel))
            .with_memory(memories.clone())
            .with_memory_traces(traces.clone());
        let (_, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        let (model, _, _) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));
        let arbiter = ActionArbiter::new(ActionArbiterConfig::default());

        // 第一轮：留下一条痕迹。
        let first = spoken_message(
            conversation_id,
            person,
            ConversationKind::Direct,
            "项目又延期了",
        );
        let _ = runtime
            .process_event_with_planner_and_actions(first, &arbiter, &FakeActionPort)
            .await
            .expect("第一轮不该失败");
        let recorded = traces.traces.lock().expect("traces lock").clone();
        assert_eq!(recorded.len(), 1, "一件事该留下一条痕迹");
        assert_eq!(recorded[0].reinforcements(), 1);

        // 第二轮：把这条痕迹当成"早就升格过"，看下一句同类的话会不会走强化。
        let memory_id = crate::MemoryId::new();
        let mut promoted = recorded[0].clone().marked_promoted(memory_id);
        promoted = crate::MemoryTrace::restore(
            promoted.scope(),
            promoted.key(),
            promoted.summary(),
            promoted.kind(),
            promoted.stored_activation(),
            promoted.strongest(),
            promoted.reinforcements(),
            promoted.first_seen(),
            // 把最后活跃时间推远，越过防抖窗口。
            promoted.last_seen() - chrono::Duration::minutes(10),
            promoted.promoted(),
            promoted.version(),
        )
        .expect("valid trace");
        traces
            .traces
            .lock()
            .expect("traces lock")
            .retain(|trace| trace.key() != promoted.key());
        traces
            .traces
            .lock()
            .expect("traces lock")
            .push(promoted.clone());
        // 会话里的历史也推远一点，免得落到同一秒。
        let second = spoken_message(
            conversation_id,
            person,
            ConversationKind::Direct,
            "项目又延期了",
        );
        let _ = runtime
            .process_event_with_planner_and_actions(second, &arbiter, &FakeActionPort)
            .await
            .expect("第二轮不该失败");

        let reinforcements = memories
            .reinforcements
            .lock()
            .expect("reinforcement lock")
            .clone();
        assert_eq!(
            reinforcements.len(),
            1,
            "第二句该走强化，而不是再写一条记忆：{reinforcements:?}"
        );
        assert_eq!(reinforcements[0].0, memory_id, "抬的是那条已有的记忆");
        assert!(reinforcements[0].1 > 0);
    }

    /// **MustHandle 是独立的硬约束层：认知模型判沉默也吞不掉它。**
    ///
    /// 这是与"表达判定说了算"并列的一条边界。表达判定读的是有界的当下状态，
    /// 它会误判；而它误判的代价不该是**一句直接对她说的话被完全吞掉**。
    ///
    /// 这里用一个**必然被判沉默**的熟人场景（张力拉满、陌生感高、又是公开
    /// 场合）来验证：`Attend` 与 `MustHandle` 都会得到一次模型复核，但后者
    /// 明确标成 Protected，不能伪装成普通候选。
    #[tokio::test]
    async fn a_must_handle_message_is_never_swallowed_by_the_expression_gate() {
        async fn calls_for(
            attention_is_mandatory: bool,
        ) -> (usize, Vec<crate::ExecutiveReasonTag>) {
            let conversation_id = ConversationId::new();
            let person_id = PersonId::new();
            let relations = Arc::new(RoundTripRelationStore::default());
            let affect = Arc::new(RoundTripAffectStore::default());
            let services = CoreServices::new(Arc::new(FakeModel))
                .with_relations(relations.clone())
                .with_affect(affect.clone());
            let (_, mut runtime) =
                CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                    .expect("runtime builds");
            let (model, calls, _) = RecordingModel::new();
            runtime = runtime.with_planner(Planner::from_model(model));

            // 一个"必然想忍住"的场景：张力拉满、不熟、情绪很差。
            relations.set(RelationState {
                person_id,
                familiarity: 0.05,
                affinity: -0.5,
                trust: -0.6,
                comfort: -0.7,
                tension: 0.95,
            });
            affect.set(
                person_id,
                AffectState {
                    valence: -0.9,
                    arousal: 0.8,
                    social_energy: 0.9,
                    curiosity: 0.6,
                },
            );

            let event = if attention_is_mandatory {
                // 点名了她：`MustHandle`。
                spoken_message(
                    conversation_id,
                    person_id,
                    ConversationKind::Group,
                    "你怎么看",
                )
            } else {
                // 同一条消息，但没点她名：`Attend`。
                ambient_group_message(conversation_id, person_id, "你怎么看")
            };
            let _ = runtime
                .process_event_with_planner_and_actions(
                    event,
                    &ActionArbiter::new(ActionArbiterConfig::default()),
                    &FakeActionPort,
                )
                .await
                .expect("the turn must not fail");
            let decisions = runtime.executive().snapshot().recent_decisions;
            let tags = decisions
                .last()
                .map(|record| record.reason_tags.clone())
                .unwrap_or_default();
            (calls.load(Ordering::SeqCst), tags)
        }

        let (ordinary_calls, ordinary_tags) = calls_for(false).await;
        assert_eq!(
            ordinary_calls, 1,
            "普通沉默候选也应得到一次有界复核：{ordinary_tags:?}"
        );
        assert!(
            ordinary_tags.contains(&crate::ExecutiveReasonTag::ExpressionSuppressed),
            "普通候选仍要保留原始沉默理由：{ordinary_tags:?}"
        );
        assert!(
            !ordinary_tags.contains(&crate::ExecutiveReasonTag::ExpressionProtected),
            "普通候选不能误记成必须处理：{ordinary_tags:?}"
        );

        let (protected_calls, protected_tags) = calls_for(true).await;
        assert_eq!(
            protected_calls, 1,
            "被点名的消息即使判定想沉默，也必须走到模型那里：{protected_tags:?}"
        );
        assert!(
            protected_tags.contains(&crate::ExecutiveReasonTag::ExpressionProtected),
            "硬约束层顶回来的那一轮必须在账本上留下痕迹：{protected_tags:?}"
        );
    }

    /// **场景 3：想说，但不适合说。**
    ///
    /// 冲动很高（有一件到期的事在拽她、情绪也在），但社交风险更高
    /// ——熟悉度低、舒适度为负、张力拉满、又是公开场合，而且这话不是冲她来的。
    ///
    /// 期望：`SILENCE`，理由是 `Suppressed`（"想说但忍住了"），
    /// **不是** `NoImpulse`（"没想说"）。这两者后续行为完全不同。
    #[tokio::test]
    async fn scenario_3_wanting_to_speak_does_not_beat_the_room() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let open_loop = OpenLoop::from_draft(
            OpenLoopId::new(),
            &OpenLoopDraft::new(
                Owner::Conversation(conversation_id),
                OpenLoopKind::FollowUp,
                "那件一直没说完的事",
            )
            .expect("valid draft")
            .with_due_at(Some(Utc::now() - chrono::Duration::hours(1))),
            Utc::now() - chrono::Duration::days(1),
        )
        .expect("valid open loop");

        let relations = Arc::new(RoundTripRelationStore::default());
        let affect = Arc::new(RoundTripAffectStore::default());
        let services = CoreServices::new(Arc::new(FakeModel))
            .with_open_loops(Arc::new(TestOpenLoopStore::with_loops(vec![open_loop])))
            .with_relations(relations.clone())
            .with_affect(affect.clone());
        let (_, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        let (model, calls, _) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));

        // 先把关系做成"刚吵过、还不熟"，再让那一记落空的预期把情绪压下去。
        let hostile = RelationState {
            person_id,
            familiarity: 0.05,
            affinity: -0.5,
            trust: -0.6,
            comfort: -0.7,
            tension: 0.95,
        };
        // 上一轮留下的关系与情绪：这一轮她读得回来。
        relations.set(hostile);
        affect.set(
            person_id,
            AffectState {
                valence: -0.8,
                arousal: 0.7,
                social_energy: 0.9,
                curiosity: 0.6,
            },
        );

        // 一条**没点她名**的群消息：她有话想说，但这个房间不是说话的地方。
        // 用它而不是"点名问她"，是因为点名本身就意味着她该答话——那时忍住
        // 才是错的（见 `expression::tests::being_addressed_is_never_blocked_by_her_own_cooldown`）。
        let outcome = runtime
            .process_event_with_planner_and_actions(
                ambient_group_message(conversation_id, person_id, "你们怎么看这件事"),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn must not fail");

        assert!(silent_plan(&outcome), "张力拉满时她不该开口：{outcome:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "普通沉默候选应得到一次模型复核"
        );
        let decisions = runtime.executive().snapshot().recent_decisions;
        let last = decisions.last().expect("一次判定必须留下记录");
        assert!(
            last.reason_tags
                .contains(&crate::ExecutiveReasonTag::ExpressionSuppressed),
            "必须是「想说但忍住了」：{:?}",
            last.reason_tags
        );
    }

    /// **场景 4：等待，然后在合适的时刻开口。**
    ///
    /// 她手上还悬着一件没结算的事，而眼前这句话不是冲她来的 →
    /// `WAIT`（模型接受候选），并且**这件事会落成一件未结之事**；
    /// 之后同一件未结之事到点了 → 它重新进入规划上下文。
    ///
    /// 这一条测的就是"等她重新考虑"不会随这一轮一起消失。
    #[tokio::test]
    async fn scenario_4_waiting_survives_the_turn_and_then_speaks() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        // 她名下挂着一件事。用固定 id 是为了在"到点"那一半里让同一件事
        // 真的被她自己认出来。
        let open_loop_id = OpenLoopId::new();
        let open_loops = Arc::new(TestOpenLoopStore::with_visible(
            open_loop_id,
            Owner::Conversation(conversation_id),
        ));
        let services = CoreServices::new(Arc::new(FakeModel)).with_open_loops(open_loops.clone());
        let (_, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        let (model, calls, seen) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));

        // 她正在等这个会话里的一件（或两件）事有结果。
        let waiting_for = spoken_message(
            conversation_id,
            person_id,
            ConversationKind::Group,
            "晚上再跟你说",
        );
        for needle in ["结果出来了", "我到家了"] {
            assert!(
                runtime
                    .register_conversation_expectation(
                        &waiting_for,
                        crate::Expectation::new(
                            crate::ActionId::new(),
                            crate::executive::ExpectedEventPattern::MessageContains(
                                needle.to_owned(),
                            ),
                            0.8,
                            Some(Utc::now() + chrono::Duration::hours(6)),
                        ),
                    )
                    .expect("registering the expectation")
            );
        }

        // 眼下这句话不是冲她来的，而她手上没有到点的事：等。
        let outcome = runtime
            .process_event_with_planner_and_actions(
                ambient_group_message(conversation_id, person_id, "随便聊聊"),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn must not fail");
        assert!(silent_plan(&outcome), "时机不对时不该开口：{outcome:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "等待候选应当先给模型一次接受或改判的机会"
        );
        {
            let seen = seen.lock().expect("lock");
            assert!(matches!(
                seen.first()
                    .and_then(|input| input.expression_proposal.as_ref())
                    .map(crate::ExpressionProposal::decision),
                Some(crate::ExpressionDecision::Wait(_))
            ));
        }
        assert!(
            open_loops
                .created_owners
                .lock()
                .expect("lock")
                .contains(&Owner::Conversation(conversation_id)),
            "一次「等一等」必须落成一件未结之事，否则它只是一次措辞更委婉的放弃"
        );

        // 那件事到点了：同一条未结之事必须重新回到模型眼前。到期事件走的是
        // `ProspectiveMemoryDue → Planner`，不是入站/主动表达提案入口。
        let outcome = runtime
            .process_event_with_planner_and_actions(
                due_event(conversation_id, open_loop_id),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("a due loop must plan");
        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "到点后应再完成一轮规划");
        let seen = seen.lock().expect("lock");
        let due_input = seen.last().expect("模型必须看到到期事件");
        assert!(
            due_input.expression_proposal.is_none(),
            "到期事件不是 Expression 提案入口"
        );
        assert!(
            due_input
                .open_loops
                .iter()
                .any(|open_loop| open_loop.id() == open_loop_id),
            "到期时必须把同一条未结之事带回规划上下文"
        );
    }

    /// **主动开口的判定看见的是她自己真实的状态。**
    ///
    /// 主动开口那条路曾经由宿主拿着候选直接调策略函数，她"那一半"（情绪、人格、
    /// 关系、未结之事、没结算的预期、预测压力、念头）全是默认值——于是"她心里正压着
    /// 事"对她主不主动找人完全没有影响。判定并进回合之后，这条判据不变，只是入口
    /// 从专用 API 换成了**带读数的 tick**：同一个人、同一份宿主读数，只因为他名下
    /// 多了一件到点没做完的事，冲动就不一样了。
    #[tokio::test]
    async fn initiative_reads_her_real_state_instead_of_defaults() {
        let person_id = PersonId::new();
        let person = Owner::Person(person_id);
        let candidate =
            crate::proactive::ProactiveCandidate::new(Some(person_id), 70, 60, 60, 20, 24)
                .expect("valid candidate")
                .with_prospective_signal(Some(
                    crate::ProspectiveSignal::new(OpenLoopId::new(), 90, true)
                        .expect("valid signal"),
                ));

        // 这一次开口的冲动：从规划器看到的表达提案上读——判定给的数就在那里。
        let impulse_after = |loops: Arc<TestOpenLoopStore>| async move {
            let services = CoreServices::with_model(FakeModel)
                .with_affect(Arc::new(TestAffectStore::default()))
                .with_relations(Arc::new(TestRelationStore::default()))
                .with_open_loops(loops);
            let (_, mut runtime) =
                CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                    .expect("runtime builds");
            let (model, _calls, seen) = RecordingModel::new();
            runtime = runtime.with_planner(Planner::from_model(model));
            runtime
                .process_event_with_planner_and_actions(
                    initiative_tick(
                        EventScope::Person { person_id },
                        person_id,
                        crate::proactive::ProactiveContext::new(100, 0, 0).expect("valid context"),
                        candidate,
                    ),
                    &ActionArbiter::new(ActionArbiterConfig::default()),
                    &FakeActionPort,
                )
                .await
                .expect("turn runs");
            seen.lock()
                .expect("planner input recorder lock")
                .last()
                .and_then(|input| input.expression_proposal.as_ref())
                .expect("这一轮该带着表达提案进规划")
                .brief()
                .impulse()
        };

        let without = impulse_after(Arc::new(TestOpenLoopStore::default())).await;

        // 他名下一件**到点且没做完**的事：它该实打实地抬她的冲动。
        let draft = OpenLoopDraft::new(person, OpenLoopKind::FollowUp, "他说过今晚告诉我面试结果")
            .expect("valid draft")
            .with_salience(90)
            .expect("valid salience")
            .with_due_at(Some(Utc::now() - chrono::Duration::hours(2)));
        let pending = OpenLoop::from_draft(
            OpenLoopId::new(),
            &draft,
            Utc::now() - chrono::Duration::hours(3),
        )
        .expect("valid open loop");
        let with_state =
            impulse_after(Arc::new(TestOpenLoopStore::with_loops(vec![pending]))).await;
        assert!(
            with_state > without,
            "同一件未结之事该抬高主动开口的冲动：{without} -> {with_state}"
        );
    }

    /// 一条带宿主读数的 tick。
    ///
    /// `claim_token` 留空是刻意的：主动接触那条路没有宿主侧的会话租约
    /// （租约只属于自主续聊），而事件校验允许旧式/无租约的 tick。
    fn initiative_tick(
        scope: EventScope,
        person_id: PersonId,
        context: crate::proactive::ProactiveContext,
        candidate: crate::proactive::ProactiveCandidate,
    ) -> WorldEvent {
        WorldEvent::new(
            Utc::now(),
            scope,
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(crate::AutonomousConversationTickEvent {
                conversation_kind: Some(ConversationKind::Direct),
                person_id: Some(person_id),
                claim_token: None,
                context: Some(context),
                candidate: Some(candidate),
                tuning: Some(crate::ProactiveTuning::default()),
                activity: None,
            }),
        )
    }

    /// **判定在回合里做一次，而且只在有读数时做。**
    ///
    /// 这条钉三件事，都是"读数上事件"之后的第一次接线：
    ///
    /// 1. 有读数、但**这个人名下没有任何一条有据可依的理由** ⇒ 一次模型调用都不花。
    ///    在此之前，这类 tick 一律会把模型叫起来问"要不要续一句"。
    /// 2. 有读数、理由成立 ⇒ 模型看得到这一轮的表达提案（动机在里面），
    ///    也就是说"为什么找这个人"随事件进了规划，而不是宿主在提示词外面拼的。
    /// 3. **没带读数的 tick（旧宿主 / 群聊续聊）保持原样**：只由注意闸门决定，
    ///    模型照旧被叫起来——读数上事件之前的行为一位不差。
    #[tokio::test]
    async fn initiative_ticks_are_judged_in_the_turn_and_only_when_readings_travel() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let scope = EventScope::Conversation { conversation_id };
        let gate_open =
            || crate::proactive::ProactiveContext::new(100, 0, 0).expect("valid context");
        // 一个什么信号都没有的人：五条动机一条都不成立（好奇不算理由，得有锚点）。
        let ungrounded = || {
            crate::proactive::ProactiveCandidate::new(Some(person_id), 0, 0, 0, 0, 0)
                .expect("valid candidate")
        };
        // 到点且没做完的跟进：最硬的那条理由。
        let grounded = || {
            crate::proactive::ProactiveCandidate::new(Some(person_id), 70, 60, 80, 40, 26)
                .expect("valid candidate")
                .with_prospective_signal(Some(
                    crate::ProspectiveSignal::new(OpenLoopId::new(), 90, true)
                        .expect("valid signal"),
                ))
        };

        let (_, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        let (model, calls, seen) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));
        let arbiter = ActionArbiter::new(ActionArbiterConfig::default());

        // 1. 没有理由：判在回合里，模型一次都不叫。
        let outcome = runtime
            .process_event_with_planner_and_actions(
                initiative_tick(scope, person_id, gate_open(), ungrounded()),
                &arbiter,
                &FakeActionPort,
            )
            .await
            .expect("a silent tick is still a valid turn");
        assert!(
            silent_plan(&outcome),
            "没有有据可依的理由时她不该开口：{outcome:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "判定就该拦住这次模型调用");

        // 2. 理由成立：这一轮到模型，而且带着"为什么找这个人"的表达提案。
        let outcome = runtime
            .process_event_with_planner_and_actions(
                initiative_tick(scope, person_id, gate_open(), grounded()),
                &arbiter,
                &FakeActionPort,
            )
            .await
            .expect("a grounded tick must plan");
        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "有理由就该真的想一想");
        let brief = seen
            .lock()
            .expect("planner input recorder lock")
            .last()
            .and_then(|input| input.expression_proposal.as_ref())
            .expect("这一轮该带着表达提案进规划")
            .brief()
            .clone();
        assert_eq!(
            brief.motive(),
            crate::ExpressionMotive::FollowUp,
            "到点的跟进就该是跟进那条理由"
        );
        assert_eq!(
            brief.target(),
            crate::SpeakTarget::Conversation(conversation_id),
            "会话里的续聊落在会话上"
        );

        // 3. 有理由、但**社会电量低于宿主那道硬闸门**：同样一次模型调用都不花。
        //    这道闸门以前写在宿主的判定函数里（`decide_with_state` 的第一段），
        //    并进回合之后它必须仍然拦得住——否则"她今天没力气开口"会变成一句空话。
        let calls_before_low_energy = calls.load(Ordering::SeqCst);
        let outcome = runtime
            .process_event_with_planner_and_actions(
                initiative_tick(
                    scope,
                    person_id,
                    crate::proactive::ProactiveContext::new(10, 0, 0).expect("valid context"),
                    grounded(),
                ),
                &arbiter,
                &FakeActionPort,
            )
            .await
            .expect("a drained tick is still a valid turn");
        assert!(silent_plan(&outcome), "电量不够时她不该开口：{outcome:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_before_low_energy,
            "电量不够这一轮不该花模型调用"
        );

        // 4. 没带读数：与读数上事件之前一样，只受注意闸门管。
        //
        // **这一格是 Core 侧的有意设计，不是缺口**：没有读数就没有可判的依据，表达
        // 闸门不参与，于是模型会被叫起来。它服务的是**旧宿主与群聊续聊**那条兼容路径。
        //
        // 但"主动开口"这条新通道不能走它：宿主拿不到读数时如果照样发一件空读数的
        // tick，这一轮就**绕过了全部表达判定**（冷却、电量、每日上限、有没有由头），
        // 直接由模型自行决定开不开口。宿主那一侧的对应判据是"取不到读数就跳过这一轮"
        // （`plugins/model/src/proactive_chat/mod.rs` 的 `skip_unjudgeable_tick`）。
        // 这条断言把 Core 这半边钉住：兼容行为不许被顺手"修掉"，因为改它会让旧宿主
        // 的每一轮都变成静默；真正该挡住空读数的是生产者的那一侧。
        let legacy = WorldEvent::new(
            Utc::now(),
            scope,
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(crate::AutonomousConversationTickEvent {
                conversation_kind: Some(ConversationKind::Direct),
                person_id: Some(person_id),
                claim_token: None,
                ..Default::default()
            }),
        );
        let before = calls.load(Ordering::SeqCst);
        runtime
            .process_event_with_planner_and_actions(legacy, &arbiter, &FakeActionPort)
            .await
            .expect("legacy ticks still plan");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            before + 1,
            "没带读数的 tick 保持原样：注意闸门说了算"
        );
    }

    /// 这一轮她为什么没开口（从决策账本里读，按事件 id 找）。
    fn silence_tag(
        runtime: &CognitiveRuntime,
        event_id: crate::EventId,
    ) -> crate::ExecutiveReasonTag {
        runtime
            .executive()
            .snapshot()
            .recent_decisions
            .into_iter()
            .find(|record| record.event_id == event_id)
            .and_then(|record| record.reason_tags.first().copied())
            .unwrap_or_else(|| {
                panic!(
                    "判了沉默的回合必须在决策账本里留下理由：{:#?}",
                    runtime.executive().snapshot().recent_decisions
                )
            })
    }

    /// **"她为什么没开口"每种情形只有一个词，而且是**对的那个词**。
    ///
    /// 这条是两套沉默词汇合并之后的网：合并之前，同一个情形在入站那条路与主动那条路
    /// 里各有一个名字（甚至同一条路上"门槛没过"还有两种说法），所以"她这次为什么没说"
    /// 取决于问的是谁。理由词写错不会报错、也不会让任何东西崩，只会让运维面读到一句
    /// 别的话——那正是这次合并要消除的东西，因此逐档钉住。
    ///
    /// 覆盖：没有落点、没有理由、电量不够、宿主那把尺子没过、宿主那本全局账的冷却与
    /// 日上限、Executive 按人记的冷却、负载过高。它们分散在三个地方（前置闸门、
    /// 裁决层、判定本身），这条用例把三处合成一张表。
    #[tokio::test]
    async fn initiative_silences_name_the_reason_they_blocked_on() {
        use crate::ExecutiveReasonTag as Tag;
        let person_id = PersonId::new();
        let scope = EventScope::Person { person_id };
        let context = |energy: u8, load: u8, floor: u8, cooldown: bool, limit: bool| {
            crate::proactive::ProactiveContext::new(energy, load, floor)
                .expect("valid context")
                .with_global_suppression(cooldown, limit)
        };
        let grounded = || {
            crate::proactive::ProactiveCandidate::new(Some(person_id), 70, 60, 80, 40, 26)
                .expect("valid candidate")
                .with_prospective_signal(Some(
                    crate::ProspectiveSignal::new(OpenLoopId::new(), 90, true)
                        .expect("valid signal"),
                ))
        };

        let run = |context: crate::proactive::ProactiveContext,
                   candidate: crate::proactive::ProactiveCandidate,
                   executive: Option<crate::ExecutiveController>| async move {
            let (_, mut runtime) = CognitiveRuntime::new_with_services(
                RuntimeConfig::default(),
                CoreServices::new(Arc::new(FakeModel)),
            )
            .expect("runtime builds");
            let (model, calls, _seen) = RecordingModel::new();
            runtime = runtime.with_planner(Planner::from_model(model));
            if let Some(executive) = executive {
                runtime.set_executive(executive);
            }
            let event = initiative_tick(scope, person_id, context, candidate);
            let event_id = event.id();
            runtime
                .process_event_with_planner_and_actions(
                    event,
                    &ActionArbiter::new(ActionArbiterConfig::default()),
                    &FakeActionPort,
                )
                .await
                .expect("turn runs");
            (
                silence_tag(&runtime, event_id),
                calls.load(Ordering::SeqCst),
            )
        };

        // 没有可投递的落点。
        assert_eq!(
            run(
                context(100, 0, 0, false, false),
                grounded().with_availability(false),
                None
            )
            .await
            .0,
            Tag::NoDeliverableTarget
        );
        // 有人可找，但这个人名下没有任何一条有据可依的理由。
        assert_eq!(
            run(
                context(100, 0, 0, false, false),
                crate::proactive::ProactiveCandidate::new(Some(person_id), 0, 0, 0, 0, 0)
                    .expect("valid candidate"),
                None
            )
            .await
            .0,
            Tag::NoGroundedReason
        );
        // 她今天没有社交电量了（宿主那道硬闸门）。
        assert_eq!(
            run(context(10, 0, 0, false, false), grounded(), None)
                .await
                .0,
            Tag::ExpressionLowSocialEnergy
        );
        // 宿主那把尺子没过（冲动低于它）。
        assert_eq!(
            run(context(100, 0, 100, false, false), grounded(), None)
                .await
                .0,
            Tag::NoExpressionImpulse
        );
        // 宿主那本全局账：冷却 / 当日上限 —— 与 Executive 那本共用同一个词。
        assert_eq!(
            run(context(100, 0, 0, true, false), grounded(), None)
                .await
                .0,
            Tag::ExpressionCooldown
        );
        assert_eq!(
            run(context(100, 0, 0, false, true), grounded(), None)
                .await
                .0,
            Tag::ExpressionDailyLimitReached
        );
        // 负载过高。
        assert_eq!(
            run(context(100, 95, 0, false, false), grounded(), None)
                .await
                .0,
            Tag::ExpressionSystemBusy
        );
        // Executive 按**这个人**记的冷却：证明主动开口的账落在这个作用域上。
        let executive = crate::ExecutiveController::new(crate::ExecutivePolicy {
            expression: crate::executive::ExpressionPolicy {
                cooldown: std::time::Duration::from_secs(3_600),
                daily_limit: None,
                ..crate::executive::ExpressionPolicy::standard()
            },
            ..crate::ExecutivePolicy::default()
        })
        .expect("valid policy");
        executive.record_expression(&crate::ExecutiveScope::Person { person_id }, Utc::now());
        assert_eq!(
            run(
                context(100, 0, 0, false, false),
                grounded(),
                Some(executive)
            )
            .await
            .0,
            Tag::ExpressionCooldown
        );
    }

    /// 一条**会话作用域**、带读数的 tick（群聊那条：落点是一段会话）。
    fn group_initiative_tick(
        conversation_id: ConversationId,
        context: crate::proactive::ProactiveContext,
        candidate: crate::proactive::ProactiveCandidate,
    ) -> WorldEvent {
        WorldEvent::new(
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(crate::AutonomousConversationTickEvent {
                conversation_kind: Some(ConversationKind::Group),
                person_id: None,
                claim_token: None,
                context: Some(context),
                candidate: Some(candidate),
                tuning: Some(crate::ProactiveTuning::default()),
                activity: None,
            }),
        )
    }

    /// **判定的账记在落点上，不是记在某个成员头上。**
    ///
    /// 落点有两种：对人说（私聊主动接触）记在那个人名下，对会话说（群里起话头）记在
    /// 那段会话名下。判错的方向很具体——把群那条记到候选里偶然带上的人头上，会让
    /// "这个群刚开过口"变成"这个人刚开过口"：群被问第二次时，冷却根本没生效。
    #[tokio::test]
    async fn initiative_ticks_land_on_the_scope_they_came_in_on() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let context = || crate::proactive::ProactiveContext::new(100, 0, 0).expect("valid context");
        let candidate = || {
            crate::proactive::ProactiveCandidate::new(None, 70, 60, 80, 40, 26)
                .expect("valid candidate")
                .with_venue_comfort(80)
                .expect("valid comfort")
        };
        let speak = |marks: &[crate::ExecutiveScope]| {
            let executive = crate::ExecutiveController::new(crate::ExecutivePolicy {
                expression: crate::executive::ExpressionPolicy {
                    cooldown: std::time::Duration::from_secs(3_600),
                    daily_limit: None,
                    ..crate::executive::ExpressionPolicy::standard()
                },
                ..crate::ExecutivePolicy::default()
            })
            .expect("valid policy");
            for scope in marks {
                executive.record_expression(scope, Utc::now());
            }
            async move {
                let (_, mut runtime) = CognitiveRuntime::new_with_services(
                    RuntimeConfig::default(),
                    CoreServices::new(Arc::new(FakeModel)),
                )
                .expect("runtime builds");
                let (model, calls, seen) = RecordingModel::new();
                runtime = runtime.with_planner(Planner::from_model(model));
                runtime.set_executive(executive);
                runtime
                    .process_event_with_planner_and_actions(
                        group_initiative_tick(conversation_id, context(), candidate()),
                        &ActionArbiter::new(ActionArbiterConfig::default()),
                        &FakeActionPort,
                    )
                    .await
                    .expect("turn runs");
                let _ = person_id;
                (
                    calls.load(Ordering::SeqCst),
                    seen.lock()
                        .expect("planner input recorder lock")
                        .last()
                        .and_then(|input| {
                            input
                                .expression_proposal
                                .as_ref()
                                .map(|proposal| proposal.brief().clone())
                        }),
                )
            }
        };

        // 1. 没有冷却：这一轮到模型，而且表达提案的落点是**那段会话**。
        let (calls, brief) = speak(&[]).await;
        assert_eq!(calls, 1, "群里有理由时该真的想一想");
        let brief = brief.expect("这一轮该带着表达提案进规划");
        assert_eq!(
            brief.target(),
            crate::SpeakTarget::Conversation(conversation_id),
            "群聊那条的落点是会话"
        );

        // 2. 那段会话刚开过口：冷却生效，一次模型调用都不花。
        let (calls, _) = speak(&[crate::ExecutiveScope::Conversation { conversation_id }]).await;
        assert_eq!(calls, 0, "这个群刚开过口，就不该再问一次");

        // 3. 冷却是**别人名下**的：不该拦住这个群。
        let (calls, _) = speak(&[crate::ExecutiveScope::Person { person_id }]).await;
        assert_eq!(calls, 1, "按人记的冷却不该挡住对会话说的一条");
    }

    /// **公开场合的风险用宿主给的读数**，而不是没人给就按"公开=最危险"算。
    ///
    /// 同一个理由、同一段会话，只改"她在那儿自不自在"这一个读数：自在 = 公开暴露
    /// 那一项为 0，不自在 = 顶到 1，冲动必须跟着动。这条读数在真实宿主里来自世界模型
    /// 的"打扰这个场合要付多少代价"（反过面就是自在程度）。
    #[tokio::test]
    async fn public_venue_risk_reads_the_hosts_comfort_reading() {
        let conversation_id = ConversationId::new();
        let impulse_at = |comfort: u8| {
            let candidate = crate::proactive::ProactiveCandidate::new(None, 70, 60, 80, 40, 26)
                .expect("valid candidate")
                .with_venue_comfort(comfort)
                .expect("valid comfort");
            let event = group_initiative_tick(
                conversation_id,
                crate::proactive::ProactiveContext::new(100, 0, 0).expect("valid context"),
                candidate,
            );
            async move {
                let (_, mut runtime) = CognitiveRuntime::new_with_services(
                    RuntimeConfig::default(),
                    CoreServices::new(Arc::new(FakeModel)),
                )
                .expect("runtime builds");
                let (model, _calls, seen) = RecordingModel::new();
                runtime = runtime.with_planner(Planner::from_model(model));
                runtime
                    .process_event_with_planner_and_actions(
                        event,
                        &ActionArbiter::new(ActionArbiterConfig::default()),
                        &FakeActionPort,
                    )
                    .await
                    .expect("turn runs");
                seen.lock()
                    .expect("planner input recorder lock")
                    .last()
                    .and_then(|input| input.expression_proposal.as_ref())
                    .expect("这一轮该带着表达提案进规划")
                    .brief()
                    .impulse()
            }
        };

        let at_ease = impulse_at(100).await;
        let uneasy = impulse_at(0).await;
        assert!(
            at_ease > uneasy,
            "同一个理由，她在那儿的自在程度该影响公开开口的冲动：{uneasy} -> {at_ease}"
        );
    }

    /// **宿主那把尺子仍在判定里，而且只比一次。**
    ///
    /// `ProactiveContext::minimum_salience` 原本由宿主在自己的判定函数末尾拿来比，
    /// 并进回合之后它随信号进表达判定（`InitiativeSignals::minimum_salience`）。
    /// 这条用一个"理由成立但冲动不高"的候选把两端都钉住：尺子抬到冲动之上就沉默
    /// （而且不花模型调用），放平就开口。
    #[tokio::test]
    async fn the_hosts_salience_ruler_still_gates_the_initiative_turn() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let candidate = crate::proactive::ProactiveCandidate::new(Some(person_id), 70, 0, 80, 0, 0)
            .expect("valid candidate");
        // 先量一次冲动：它就是这条路上"宿主那把尺子"要量的那个数。
        let signals = crate::proactive::project_initiative(
            candidate,
            crate::ProactiveTuning::default(),
            crate::SpeakTarget::Conversation(conversation_id),
            0,
            None,
            None,
        )
        .expect("valid tuning")
        .expect("这条记忆锚点该给出一条理由");
        let impulse = crate::ExpressionSystem::with_defaults()
            .assess(
                &crate::ExpressionInput {
                    source: crate::ExpressionSource::Initiative(&signals),
                    affect: AffectState {
                        social_energy: 1.0,
                        ..AffectState::default()
                    },
                    personality: None,
                    self_assurance: crate::SelfAssessment::steady(),
                    relation: None,
                    activations: &[],
                    goals: &[],
                    pending_expectations: 0,
                    pending_expectation_ids: &[],
                    conversation: None,
                    prediction_pressure: 0.0,
                    thought_pressure: 0.0,
                    now: Utc::now(),
                },
                crate::ExpressionVerdict::Approve,
            )
            .impulse()
            .strength();
        let salience = (impulse * 100.0).round() as u8;
        assert!(salience > 0, "这个候选该有非零的冲动：{salience}");

        let run = |minimum_salience: u8| {
            let event = initiative_tick(
                EventScope::Conversation { conversation_id },
                person_id,
                crate::proactive::ProactiveContext::new(100, 0, minimum_salience)
                    .expect("valid context"),
                candidate,
            );
            async move {
                let (_, mut runtime) = CognitiveRuntime::new_with_services(
                    RuntimeConfig::default(),
                    CoreServices::new(Arc::new(FakeModel)),
                )
                .expect("runtime builds");
                let (model, calls, _seen) = RecordingModel::new();
                runtime = runtime.with_planner(Planner::from_model(model));
                runtime
                    .process_event_with_planner_and_actions(
                        event,
                        &ActionArbiter::new(ActionArbiterConfig::default()),
                        &FakeActionPort,
                    )
                    .await
                    .expect("turn runs");
                calls.load(Ordering::SeqCst)
            }
        };

        assert_eq!(
            run(salience.saturating_add(1)).await,
            0,
            "宿主那把尺子高过冲动时，这一轮不该花模型调用"
        );
        assert_eq!(run(0).await, 1, "尺子放平时同一条 tick 会真的想一想");
    }

    /// **主动开口也进 Executive 那本账——而且只在真的投递成功之后。**
    ///
    /// 这条链路以前断在两头：Core 的 `record_expression` 只在"计划里有一条 Speak"
    /// 时记（早于投递，且主动开口那条路根本不经过它），于是 Executive 的按作用域
    /// 冷却/配额对主动开口完全无效——宿主只能在自己那边再记一本账（全局那份），
    /// 而 per-person 那本谁都没有。
    ///
    /// 现在记账点在**投递成真**上（观察到 `ActionSucceeded`），两条路共用它。
    #[tokio::test]
    async fn a_delivered_reach_out_consumes_her_own_cooldown() {
        let person_id = PersonId::new();
        let scope = crate::ExecutiveScope::Person { person_id };
        let executive = crate::ExecutiveController::new(crate::ExecutivePolicy {
            expression: crate::executive::ExpressionPolicy {
                // 一小时冷却、无配额：这一条要钉的是"投递把冷却点着了"。
                cooldown: std::time::Duration::from_secs(3_600),
                daily_limit: None,
                ..crate::executive::ExpressionPolicy::default()
            },
            ..crate::ExecutivePolicy::default()
        })
        .expect("valid policy");
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime builds");
        runtime.install_services(CoreServices::with_model(FakeModel));
        runtime.set_executive(executive.clone());

        // 宿主那边投递成功：Core 观察到这条派生事件（作用域 = 那个人）。
        let delivered = WorldEvent::new(
            Utc::now(),
            EventScope::Person { person_id },
            EventPriority::High,
            WorldEventKind::ActionSucceeded(crate::ActionSucceededEvent {
                idempotency_key: "reach-out:1".to_owned(),
            }),
        );
        let _ = runtime.process_event(delivered);

        assert_eq!(
            executive.evaluate_expression(
                &scope,
                &crate::ExpressionRequest {
                    addressed: false,
                    urgency: 0.0,
                    deliverable: true,
                    system_load: None,
                },
                Utc::now(),
            ),
            crate::ExpressionVerdict::Veto(crate::executive::ExpressionVetoReason::CooldownActive),
            "投递成功该把这个人名下那档冷却点着"
        );
        assert!(
            handle
                .submit(spoken_message(
                    ConversationId::new(),
                    PersonId::new(),
                    ConversationKind::Group,
                    "别的事",
                ))
                .await
                .is_ok(),
            "runtime 仍然接得住事件"
        );
    }

    /// **校准账本要能扛过一次重启。**
    ///
    /// 在此之前它只在内存里：进程一起来，每个工具/领域都回到 `initial_confidence`
    /// ——"试过三次都失败的工具"重新变得可信，而她并没有学到任何新东西。这条用例
    /// 走的是完整的两端：复盘那一拍落库，新进程把它装回来，读数与停机前一致。
    #[tokio::test]
    async fn the_calibration_ledger_survives_a_restart() {
        let store = Arc::new(TestCalibrationStore::default());
        let scope = crate::CalibrationScope::tool("web.search");
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_calibration(store.clone()),
        )
        .expect("runtime builds");

        for _ in 0..4 {
            let _ = runtime.calibration.observe(
                scope.clone(),
                crate::CalibrationOutcome::Missed { magnitude: 1.0 },
                Utc::now(),
            );
        }
        let before = runtime.calibration.confidence(&scope, Utc::now());
        assert!(before.is_some(), "账本里该有这条记录");
        assert!(runtime.calibration.is_dirty(), "变过了就该是脏的");

        // 复盘那一拍是它唯一的落库点。
        let reports = runtime
            .run_due_ticks(Utc::now() + chrono::Duration::hours(7))
            .await;
        assert!(
            reports.iter().any(|report| report
                .lines()
                .iter()
                .any(|line| line.what.contains("calibration flush"))),
            "复盘那一拍该把账本落库：{reports:?}"
        );
        assert!(!runtime.calibration.is_dirty(), "落过库就不再是脏的");
        assert_eq!(store.writes.load(Ordering::SeqCst), 1);

        // 重启：新的 runtime，同一个库。
        let (_handle, mut restarted) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel).with_calibration(store.clone()),
        )
        .expect("runtime builds");
        assert!(
            restarted
                .calibration
                .confidence(&scope, Utc::now())
                .is_none(),
            "还没装回来之前，账本是空的"
        );
        assert_eq!(restarted.restore_calibration().await.expect("restore"), 1);
        let after = restarted
            .calibration
            .confidence(&scope, Utc::now())
            .expect("restored record");
        assert!(
            (after - before.expect("recorded")).abs() < 1e-6,
            "装回来的读数该与停机前一致：{after} vs {before:?}"
        );
        assert!(
            restarted.calibration.is_unusable(&scope, Utc::now()),
            "她该记得这个工具不好使"
        );
        assert!(!restarted.calibration.is_dirty(), "装回来的是已落库的状态");

        // 只装一次：第二次调用不会把这一段时间新记的读数冲掉。
        let _ = restarted.calibration.observe(
            scope.clone(),
            crate::CalibrationOutcome::Confirmed,
            Utc::now(),
        );
        assert_eq!(
            restarted.restore_calibration().await.expect("idempotent"),
            0
        );
        assert_eq!(store.writes.load(Ordering::SeqCst), 1, "重装不该产生写库");
    }

    /// **工具失败只降它自己那一档的置信度**：不碰别的域，也不碰她的情绪与关系。
    ///
    /// 这是要求里那条"工具失败不能直接降低整个芸汐的自信"的落点——它连"改她的
    /// 情绪"都不该发生。
    #[tokio::test]
    async fn a_tool_miss_moves_only_that_tools_calibration() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let operation = "web.search";
        let affect = Arc::new(TestAffectStore::default());
        let relations = Arc::new(TestRelationStore::default());
        let services = CoreServices::with_model(FakeModel)
            .with_affect(affect.clone())
            .with_relations(relations.clone());
        let (handle, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");

        // 一条**工具**预期，且已经过期：等的那个结果没有来。
        let promised = spoken_message(
            conversation_id,
            person_id,
            ConversationKind::Direct,
            "帮我查一下",
        );
        assert!(
            runtime
                .register_conversation_expectation(
                    &promised,
                    crate::Expectation::new(
                        crate::ActionId::new(),
                        crate::executive::ExpectedEventPattern::ToolCompleted {
                            operation: operation.to_owned(),
                        },
                        0.9,
                        Some(Utc::now() - chrono::Duration::minutes(5)),
                    ),
                )
                .expect("registering the tool expectation")
        );

        // 任何一个事件路过，都会顺手结算已经过期的预期。
        handle
            .submit(WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::Normal,
                WorldEventKind::IdleTick,
            ))
            .await
            .expect("submitting an idle tick");
        let _ = runtime.process_next().await.expect("the tick is observed");

        // **必须真的走一趟回合**：排队的误差是在回合装配上下文之前落盘的
        // （`flush_prediction_affect`）。没有这一趟，"情绪没被改"只证明队列是空的，
        // 证明不了那道域闸门拦住了它。
        let incoming = spoken_message(
            conversation_id,
            person_id,
            ConversationKind::Direct,
            "查到了吗",
        );
        let WorldEventKind::MessageReceived(message) = incoming.kind() else {
            unreachable!("message fixture");
        };
        let structural = crate::evolve_interaction_state(message, None, AffectState::default());
        let outcome = runtime
            .process_event_with_planner_and_actions(
                incoming,
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await;
        assert!(outcome.is_ok(), "a direct message must plan: {outcome:?}");

        let now = Utc::now();
        let tool = runtime
            .calibration()
            .confidence(&crate::CalibrationScope::tool(operation), now)
            .expect("工具那一档必须留下读数");
        assert!(
            tool < crate::CalibrationTuning::default().initial_confidence,
            "落空该把那个工具的置信度压低：{tool}"
        );
        assert!(
            runtime
                .calibration()
                .confidence(&crate::CalibrationScope::domain("social"), now)
                .is_none(),
            "工具域的事不许在社交域留下读数"
        );
        assert_eq!(
            affect
                .updates
                .lock()
                .expect("affect recorder lock")
                .as_slice(),
            &[(person_id, structural.affect)],
            "only the incoming message, not the tool miss, changes affect"
        );
        assert_eq!(
            relations
                .updates
                .lock()
                .expect("relation recorder lock")
                .as_slice(),
            &[structural.relation],
            "only the incoming message, not the tool miss, changes relation"
        );
        // 但它照样进误差账本：内部压力仍然被抬高，她仍然更想开口。
        assert!(runtime.predictions().tracked_scopes() > 0);
    }

    /// **没有预测就不许伪造预测误差。**
    ///
    /// 一条被撤回的预期（她自己撤的、或这一轮被顶掉）不是"现实打了她一下"：
    /// 它既不该进误差账本，也不该进校准账本，更不该动她的情绪。
    #[tokio::test]
    async fn a_withdrawn_expectation_fabricates_no_prediction_error() {
        let (_, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        let person_id = PersonId::new();
        let mut expectation = crate::Expectation::new(
            crate::ActionId::new(),
            crate::executive::ExpectedEventPattern::MessageContains("我回来了".to_owned()),
            0.9,
            None,
        );
        expectation.status = crate::ExpectationStatus::Cancelled;
        // 落点先登记好：这样"队列为空"证明的是**撤回**拦住了它，
        // 而不是"找不到人"顺手挡掉的。
        let promised = spoken_message(
            ConversationId::new(),
            person_id,
            ConversationKind::Direct,
            "我晚上再跟你说",
        );
        runtime.remember_expectation_subject(expectation.id, &promised);
        let resolved = crate::ResolvedExpectation {
            expectation,
            status: crate::ExpectationStatus::Cancelled,
            scope: ExecutiveScope::Global,
        };
        let before = runtime.cognitive_state().affect();
        let transitions = runtime.cognitive_state().load().transitions();

        runtime.record_expectation_results(vec![resolved], None);

        assert_eq!(
            runtime.predictions().tracked_scopes(),
            0,
            "撤回不是一次误差，账本里不该多出一条"
        );
        assert_eq!(
            runtime.calibration().tracked_scopes(),
            0,
            "撤回不是一次读数：没试过的东西不给置信度"
        );
        assert!(runtime.pending_prediction_affect.is_empty(), "也不该排队");
        assert_eq!(runtime.cognitive_state().affect(), before);
        assert_eq!(
            runtime.cognitive_state().load().transitions(),
            transitions,
            "没有误差就没有状态迁移"
        );
    }

    /// **预测成功也是一次校准信号。**
    ///
    /// 只记失败会让置信度单向衰减，一个用久了的工具必然被判成不可靠——
    /// 而"它又成了"本身就是信息。
    #[tokio::test]
    async fn a_satisfied_prediction_is_also_a_calibration_signal() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let operation = "web.search";
        let services = CoreServices::with_model(FakeModel);
        let (handle, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        let initial = crate::CalibrationTuning::default().initial_confidence;

        // 她在等这个工具回话，窗口还没到。
        let promised = spoken_message(
            conversation_id,
            person_id,
            ConversationKind::Direct,
            "帮我查一下",
        );
        assert!(
            runtime
                .register_conversation_expectation(
                    &promised,
                    crate::Expectation::new(
                        crate::ActionId::new(),
                        crate::executive::ExpectedEventPattern::ToolCompleted {
                            operation: operation.to_owned(),
                        },
                        0.5,
                        Some(Utc::now() + chrono::Duration::minutes(5)),
                    ),
                )
                .expect("registering the tool expectation")
        );

        // 现实来了：那个工具真的完成了。
        handle
            .submit(WorldEvent::new(
                Utc::now(),
                EventScope::Conversation { conversation_id },
                EventPriority::High,
                WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                    operation: operation.to_owned(),
                    output: "ok".to_owned(),
                    requires_follow_up: false,
                }),
            ))
            .await
            .expect("submitting the tool result");
        let _ = runtime
            .process_next()
            .await
            .expect("the result is observed");

        let now = Utc::now();
        let tool = runtime
            .calibration()
            .confidence(&crate::CalibrationScope::tool(operation), now)
            .expect("命中必须在工具那一档留下读数");
        assert!(
            tool > initial,
            "被兑现该抬高置信度，而不是只记失败：{tool} <= {initial}"
        );
        // 被证实也是一次（很弱的、正方向的）误差，所以账本里也该有它。
        let errors = runtime.predictions().salient(now, 4);
        assert!(
            errors.iter().any(
                |error| error.outcome == crate::ExpectationOutcome::Confirmed
                    && error.direction > 0.0
                    && error.domain == crate::PredictionDomain::Tool
            ),
            "被证实该留下一条正方向的误差：{errors:?}"
        );
    }

    fn queue_social_miss(
        runtime: &mut CognitiveRuntime,
        person_id: PersonId,
        conversation_id: ConversationId,
    ) -> crate::PredictionError {
        runtime
            .register_conversation_expectation(
                &direct_message(conversation_id, person_id),
                crate::Expectation::new(
                    crate::ActionId::new(),
                    crate::ExpectedEventPattern::MessageContains("back".to_owned()),
                    0.8,
                    Some(Utc::now() - chrono::Duration::minutes(5)),
                ),
            )
            .expect("register social expectation");
        runtime.settle_due_expectations();
        runtime.pending_prediction_affect[&person_id]
            .last()
            .expect("social miss queued")
            .error
            .clone()
    }

    #[tokio::test]
    async fn prediction_failures_keep_work_and_publish_only_confirmed_receipts() {
        for failing_port in 0..3 {
            let person = PersonId::new();
            let affects = Arc::new(TestAffectStore {
                read_back_writes: true,
                ..TestAffectStore::default()
            });
            let relations = Arc::new(RoundTripRelationStore::default());
            relations.set(RelationState::new(person));
            affects
                .fail_reads
                .store(failing_port == 0, Ordering::SeqCst);
            affects
                .fail_writes
                .store(failing_port == 1, Ordering::SeqCst);
            relations
                .fail_reads
                .store(failing_port == 2, Ordering::SeqCst);
            let affect_receipt = AffectState {
                valence: 0.42,
                ..AffectState::default()
            };
            let relation_receipt = RelationState {
                person_id: person,
                tension: 0.63,
                ..RelationState::new(person)
            };
            *affects.receipt.lock().expect("receipt") = Some(affect_receipt);
            *relations.receipt.lock().expect("receipt") = Some(relation_receipt);
            let (_, mut runtime) = CognitiveRuntime::new_with_services(
                RuntimeConfig::default(),
                CoreServices::with_model(FakeModel)
                    .with_affect(affects.clone())
                    .with_relations(relations.clone()),
            )
            .expect("runtime");
            queue_social_miss(&mut runtime, person, ConversationId::new());
            let before = runtime.cognitive.affect();
            let load = runtime.cognitive.load().transitions();
            assert_eq!(runtime.flush_prediction_affect().await, 1);
            assert!(affects.updates.lock().expect("writes").is_empty());
            assert!(relations.nudges.lock().expect("nudges").is_empty());
            assert_eq!(runtime.cognitive.affect(), before);
            assert_eq!(runtime.cognitive.load().transitions(), load);
            let log = runtime.take_turn_transitions().join(" ");
            assert!(!log.contains("affect[prediction]"), "{log}");
            assert!(log.contains("prediction retry pending"), "{log}");

            affects.fail_reads.store(false, Ordering::SeqCst);
            affects.fail_writes.store(false, Ordering::SeqCst);
            relations.fail_reads.store(false, Ordering::SeqCst);
            assert_eq!(runtime.flush_prediction_affect().await, 0);
            assert_eq!(runtime.cognitive.affect(), affect_receipt);
            assert_eq!(runtime.cognitive.relation(), Some(relation_receipt));
            let log = runtime.take_turn_transitions().join(" ");
            assert!(log.contains("affect[prediction]"), "{log}");
            assert!(log.contains("relation[prediction]"), "{log}");
            assert_eq!(runtime.flush_prediction_affect().await, 0);
            assert_eq!(affects.updates.lock().expect("writes").len(), 1);
            assert_eq!(relations.nudges.lock().expect("nudges").len(), 1);
        }
    }

    #[tokio::test]
    async fn prediction_partial_commit_retries_only_the_unconfirmed_port() {
        let person = PersonId::new();
        let affects = Arc::new(TestAffectStore {
            read_back_writes: true,
            ..TestAffectStore::default()
        });
        let relations = Arc::new(RoundTripRelationStore::default());
        relations.set(RelationState::new(person));
        relations.fail_nudges.store(true, Ordering::SeqCst);
        let (_, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel)
                .with_affect(affects.clone())
                .with_relations(relations.clone()),
        )
        .expect("runtime");
        let error = queue_social_miss(&mut runtime, person, ConversationId::new());
        assert_eq!(runtime.flush_prediction_affect().await, 1);
        assert_eq!(affects.updates.lock().expect("writes").len(), 1);
        assert!(relations.nudges.lock().expect("nudges").is_empty());
        let log = runtime.take_turn_transitions().join(" ");
        assert!(log.contains("affect[prediction]"), "{log}");
        assert!(!log.contains("relation[prediction]"), "{log}");
        assert!(log.contains("committed=1"), "{log}");
        let committed_affect = runtime.cognitive.affect();
        runtime.cognitive.hydrate_affect(AffectState {
            valence: 0.9,
            ..AffectState::default()
        });
        runtime
            .cognitive
            .hydrate_relation(Some(RelationState::new(PersonId::new())));

        // Evidence arriving during the outage must survive the retry.
        let latest = RelationState {
            person_id: person,
            familiarity: 0.8,
            affinity: 0.5,
            trust: 0.7,
            comfort: 0.3,
            tension: 0.25,
        };
        relations.set(latest);
        relations.fail_nudges.store(false, Ordering::SeqCst);
        let expected = crate::adjust_relation_tension(latest, -(error.direction * error.magnitude));
        assert_eq!(runtime.flush_prediction_affect().await, 0);
        assert_eq!(relations.get(person), Some(expected));
        assert_eq!(runtime.cognitive.relation(), Some(expected));
        assert_eq!(runtime.cognitive.affect(), committed_affect);
        assert_eq!(
            runtime.cognitive.person_owner(),
            Some(crate::state::cognitive::PersonStateOwner {
                person_id: person,
                conversation_id: match error.scope {
                    ExecutiveScope::Conversation { conversation_id } => Some(conversation_id),
                    _ => unreachable!("a conversation expectation"),
                },
            }),
        );
        let log = runtime.take_turn_transitions().join(" ");
        assert!(
            log.contains(&format!(
                "tension {:.2}->{:.2}",
                latest.tension, expected.tension
            )),
            "{log}"
        );
        assert_eq!(affects.reads.lock().expect("reads").len(), 3);
        assert_eq!(affects.updates.lock().expect("writes").len(), 1);
        assert_eq!(relations.nudges.lock().expect("nudges").len(), 1);
    }

    #[tokio::test]
    async fn cancelled_prediction_flush_keeps_its_commit_progress_and_log() {
        let person = PersonId::new();
        let affects = Arc::new(TestAffectStore {
            read_back_writes: true,
            ..TestAffectStore::default()
        });
        let relations = Arc::new(RoundTripRelationStore::default());
        relations.set(RelationState::new(person));
        relations.pause_nudges.store(true, Ordering::SeqCst);
        let (_, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::with_model(FakeModel)
                .with_affect(affects.clone())
                .with_relations(relations.clone()),
        )
        .expect("runtime");
        queue_social_miss(&mut runtime, person, ConversationId::new());
        {
            let flushing = runtime.flush_prediction_affect();
            tokio::pin!(flushing);
            tokio::select! {
                _ = &mut flushing => panic!("relation write should still be pending"),
                started = tokio::time::timeout(
                    std::time::Duration::from_secs(2), relations.nudge_started.notified(),
                ) => started.expect("relation write was reached"),
            }
        }
        assert_eq!(runtime.pending_prediction_affect[&person].len(), 1);
        assert_eq!(affects.updates.lock().expect("writes").len(), 1);
        assert!(relations.nudges.lock().expect("nudges").is_empty());
        let log = runtime.take_turn_transitions().join(" ");
        assert!(log.contains("affect[prediction]"), "{log}");
        relations.pause_nudges.store(false, Ordering::SeqCst);
        assert_eq!(runtime.flush_prediction_affect().await, 0);
        assert_eq!(affects.updates.lock().expect("writes").len(), 1);
        assert_eq!(relations.nudges.lock().expect("nudges").len(), 1);
    }

    #[tokio::test]
    async fn erasure_removes_only_the_affected_prediction_retries() {
        for erase_person in [false, true] {
            let person = PersonId::new();
            let other = PersonId::new();
            let conversation = ConversationId::new();
            let kept_conversation = ConversationId::new();
            let (handle, mut runtime) =
                CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
            queue_social_miss(&mut runtime, person, conversation);
            queue_social_miss(&mut runtime, person, kept_conversation);
            queue_social_miss(&mut runtime, other, ConversationId::new());
            let driver = tokio::spawn(async move {
                while runtime.process_next().await.is_some() {}
                runtime
            });
            if erase_person {
                handle
                    .begin_data_erasure(person, [conversation])
                    .await
                    .expect("erase person");
            } else {
                handle
                    .begin_conversation_data_erasure(conversation)
                    .await
                    .expect("erase conversation");
            }
            drop(handle);
            let runtime = driver.await.expect("driver");
            assert_eq!(runtime.pending_prediction_affect[&other].len(), 1);
            if erase_person {
                assert!(!runtime.pending_prediction_affect.contains_key(&person));
            } else {
                let kept = &runtime.pending_prediction_affect[&person];
                assert_eq!(kept.len(), 1);
                assert_eq!(
                    kept[0].error.scope,
                    ExecutiveScope::Conversation {
                        conversation_id: kept_conversation
                    }
                );
            }
        }
    }

    /// 社交落空端到端：她的情绪被改、与那个人的张力被抬高，而且两样都写回了端口。
    ///
    /// `TestRelationStore` 永远返回"没有关系"，所以这一个用真的存得住的关系。
    #[tokio::test]
    async fn a_social_miss_reaches_her_mood_and_the_tension_with_that_person() {
        #[derive(Default)]
        struct FixedRelationStore {
            relation: Mutex<Option<RelationState>>,
            updates: Mutex<Vec<RelationState>>,
        }

        impl RelationStore for FixedRelationStore {
            fn nudge<'a>(
                &'a self,
                _: PersonId,
                nudge: crate::RelationNudge,
            ) -> RelationStoreFuture<'a, Option<RelationState>> {
                Box::pin(async move {
                    let mut stored = self.relation.lock().expect("relation store lock");
                    let Some(state) = stored.as_mut() else {
                        return Ok(None);
                    };
                    *state = crate::apply_relation_nudge_damped(
                        *state,
                        nudge,
                        crate::RelationConfidenceTuning { max_damping: 0.0 },
                    )
                    .0;
                    self.updates
                        .lock()
                        .expect("relation recorder lock")
                        .push(*state);
                    Ok(Some(*state))
                })
            }

            fn get<'a>(
                &'a self,
                _person_id: PersonId,
            ) -> RelationStoreFuture<'a, Option<RelationState>> {
                Box::pin(async move { Ok(*self.relation.lock().expect("relation store lock")) })
            }

            fn set<'a>(&'a self, state: RelationState) -> RelationStoreFuture<'a, RelationState> {
                Box::pin(async move {
                    *self.relation.lock().expect("relation store lock") = Some(state);
                    self.updates
                        .lock()
                        .expect("relation recorder lock")
                        .push(state);
                    Ok(state)
                })
            }
        }

        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let affect = Arc::new(TestAffectStore::default());
        let relations = Arc::new(FixedRelationStore::default());
        *relations.relation.lock().expect("relation store lock") = Some(RelationState {
            person_id,
            familiarity: 0.4,
            affinity: 0.3,
            trust: 0.3,
            comfort: 0.2,
            tension: 0.0,
        });
        let services = CoreServices::with_model(FakeModel)
            .with_affect(affect.clone())
            .with_relations(relations.clone());
        let (handle, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");

        // 她说"我晚上再跟你说"，而那个晚上过去了。
        let promised = spoken_message(
            conversation_id,
            person_id,
            ConversationKind::Direct,
            "我晚上再跟你说",
        );
        assert!(
            runtime
                .register_conversation_expectation(
                    &promised,
                    crate::Expectation::new(
                        crate::ActionId::new(),
                        crate::executive::ExpectedEventPattern::MessageContains(
                            "我回来了".to_owned(),
                        ),
                        0.8,
                        Some(Utc::now() - chrono::Duration::minutes(5)),
                    ),
                )
                .expect("registering the expectation")
        );
        handle
            .submit(WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::Normal,
                WorldEventKind::IdleTick,
            ))
            .await
            .expect("submitting an idle tick");
        let _ = runtime.process_next().await.expect("the tick is observed");

        // 下一轮她带着这记误差面对他：`flush` 在装配上下文之前跑。
        let outcome = runtime
            .process_event_with_planner_and_actions(
                spoken_message(
                    conversation_id,
                    person_id,
                    ConversationKind::Direct,
                    "抱歉，昨天有事",
                ),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await;
        assert!(outcome.is_ok(), "a direct message must plan: {outcome:?}");

        let updates = relations
            .updates
            .lock()
            .expect("relation recorder lock")
            .clone();
        assert!(
            updates.iter().any(|state| state.tension > 0.0),
            "等的人没来该把张力写回端口：{updates:?}"
        );
        assert!(
            affect
                .updates
                .lock()
                .expect("affect recorder lock")
                .iter()
                .any(|(id, _)| *id == person_id),
            "社交落空也要落到她的情绪上"
        );
    }

    /// **场景 5：预测错误。**
    ///
    /// 她以为对方今天会回来（一条 1 小时窗口的预期），结果那条预期过期了。
    ///
    /// 期望：产生一条预期误差，它至少改变一样内部状态——这里断言三样：
    /// 账本里的压力、下一次判定看到的误差、以及**这个人的情绪真的被改动了**。
    #[tokio::test]
    async fn scenario_5_a_prediction_that_never_happens_changes_her() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let affect = Arc::new(TestAffectStore::default());
        let services = CoreServices::new(Arc::new(FakeModel)).with_affect(affect.clone());
        let (handle, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        let (model, calls, seen) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));

        // 她等的那件事**已经过期**：对方说今晚会回来，而今晚过去了。
        let promised = spoken_message(
            conversation_id,
            person_id,
            ConversationKind::Direct,
            "我晚上再跟你说",
        );
        assert!(
            runtime
                .register_conversation_expectation(
                    &promised,
                    crate::Expectation::new(
                        crate::ActionId::new(),
                        crate::executive::ExpectedEventPattern::MessageContains(
                            "我回来了".to_owned(),
                        ),
                        0.8,
                        Some(Utc::now() - chrono::Duration::minutes(5)),
                    ),
                )
                .expect("registering the expectation")
        );
        assert_eq!(runtime.predictions().tracked_scopes(), 0);

        // 任何一个事件路过，都会顺手结算已经过期的预期——她这里没有别的时钟。
        handle
            .submit(WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::Normal,
                WorldEventKind::IdleTick,
            ))
            .await
            .expect("submitting an idle tick");
        let _ = runtime.process_next().await.expect("the tick is observed");

        let pressure = runtime.predictions().pressure_for(
            &ExecutiveScope::Conversation { conversation_id },
            Utc::now(),
        );
        assert!(
            pressure > 0.0,
            "等的人没来必须留下一条预期误差，而不是无声无息"
        );

        // 对方真的回来了：这一轮她带着那记误差去面对他，情绪也因此被改动。
        let outcome = runtime
            .process_event_with_planner_and_actions(
                spoken_message(
                    conversation_id,
                    person_id,
                    ConversationKind::Direct,
                    "抱歉，昨天有事",
                ),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("a direct message must plan");
        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let writes = affect.updates.lock().expect("affect recorder lock").clone();
        let pull = writes
            .iter()
            .find(|(id, _)| *id == person_id)
            .map(|(_, state)| *state)
            .expect("那一记误差必须落到这个人的情绪上");
        assert!(
            pull.valence < 0.0,
            "等的人没来该让价键往下走，实际 {}",
            pull.valence
        );
        assert!(pull.arousal > 0.0, "意外也该抬高唤醒度");

        let seen = seen.lock().expect("lock");
        let input = seen.last().expect("模型必须看到一次输入");
        assert!(
            !input.prediction_errors.is_empty(),
            "模型必须看得到「她原本以为会怎样」，否则它解释不了她为什么情绪不对"
        );
    }

    /// **场景 6：时间衰减。**
    ///
    /// 情绪必须随时间淡下去，但**不是瞬间归零**：昨天发生的事今天还在，
    /// 只是轻了。
    #[test]
    fn scenario_6_affect_decays_without_snapping_to_zero() {
        let peak = AffectState {
            valence: 0.9,
            arousal: 0.9,
            social_energy: 0.2,
            curiosity: 1.0,
        };
        let an_hour = crate::drift_affect_state(peak, std::time::Duration::from_secs(60 * 60));
        let a_day = crate::drift_affect_state(peak, std::time::Duration::from_secs(24 * 60 * 60));
        let a_month =
            crate::drift_affect_state(peak, std::time::Duration::from_secs(30 * 24 * 60 * 60));

        assert!(an_hour.valence < peak.valence && an_hour.valence > 0.0);
        assert!(an_hour.arousal < peak.arousal && an_hour.arousal > 0.0);
        assert!(
            hourly_energy_recovered(peak.social_energy, an_hour.social_energy),
            "社交电量低时该往回恢复，而不是继续掉"
        );
        assert!(a_day.valence < an_hour.valence);
        assert!(a_day.valence > 0.0, "一天之后还没到中性");
        assert!(a_month.valence.abs() < 0.05, "一个月后基本回到平衡点");
        // 平衡点不是零：社交电量与好奇各自有各自的基线。
        assert!(a_month.social_energy > 0.4);
        assert!(a_month.curiosity >= 0.45 && a_month.curiosity <= 0.55);
    }

    fn hourly_energy_recovered(before: f32, after: f32) -> bool {
        after > before
    }

    /// **场景 7：跨天的连续性。**
    ///
    /// 第一天她说了一件没说完的事（未结之事）。第二天那个人回来说起了它。
    ///
    /// 期望：那件旧事被**这一句话**重新激活，进了上下文，并且被她带进了
    /// 交给模型的表达提案里——她不是每一次都从零开始。
    #[tokio::test]
    async fn scenario_7_yesterdays_unfinished_thing_comes_back_today() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let open_loop = OpenLoop::new(
            OpenLoopId::new(),
            Owner::Conversation(conversation_id),
            OpenLoopKind::FollowUp,
            "辞职那件事后来怎么样了",
            // 昨天留下的：它已经在她脑子里挂了一整天。
            Utc::now() - chrono::Duration::hours(20),
        )
        .expect("valid open loop");

        let services = CoreServices::new(Arc::new(FakeModel))
            .with_open_loops(Arc::new(TestOpenLoopStore::with_loops(vec![open_loop])));
        let (_, mut runtime) =
            CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                .expect("runtime builds");
        let (model, calls, seen) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));

        let outcome = runtime
            .process_event_with_planner_and_actions(
                spoken_message(
                    conversation_id,
                    person_id,
                    ConversationKind::Direct,
                    "辞职的手续终于办完了",
                ),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("a direct message must plan");
        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let seen = seen.lock().expect("lock");
        let input = seen.first().expect("模型必须看到一次输入");
        assert!(
            !input.activated_open_loops.is_empty(),
            "她说到了那件旧事，它必须被重新激活"
        );
        let brief = input
            .expression_proposal
            .as_ref()
            .expect("她应当拿到表达提案")
            .brief();
        assert!(
            brief
                .must_address()
                .iter()
                .any(|line| line.contains("辞职")),
            "她本来就打算提这件事，表达提案里必须带着它：{:?}",
            brief.must_address()
        );
    }

    /// **场景 8：一句没点她的闲聊，碰上她手上那件已经到点的未结之事。**
    ///
    /// 场景 1 定过口径：普通群聊（没点她名、优先级普通）连知觉都过不去，一次
    /// 模型调用都不花。这条守的是**那个口径唯一有意开的例外**——她手上有件
    /// **已经到点**的未结之事时，旁听消息不该在知觉闸门处被丢掉。话题词袋已撤，
    /// 正文不再是抬知觉的第二条腿。
    ///
    /// 两侧一起断言，才排除"她本来就理这条消息"和"她连相关的都不理"两种巧合：
    /// 同一句话、同一套运行时，只有"她名下有没有那件到点的未结之事"不同。
    ///
    /// 上限也一并钉住：抬起来的是 `Attend`，不是 `MustHandle`——"她有件没做完
    /// 的事"永远不等于"这话是冲她说的"（见 `crate::motivation::open_loop::escalate_attention`）。
    #[tokio::test]
    async fn an_ambient_message_about_unfinished_business_is_not_dropped_at_the_gate() {
        let conversation_id = ConversationId::new();
        let text = "辞职的手续办完了吗";
        let now = Utc::now();
        let open_loop = OpenLoop::from_draft(
            OpenLoopId::new(),
            &OpenLoopDraft::new(
                Owner::Conversation(conversation_id),
                OpenLoopKind::FollowUp,
                "辞职那件事后来怎么样了",
            )
            .expect("valid draft")
            .with_due_at(Some(now - chrono::Duration::hours(1))),
            now - chrono::Duration::hours(20),
        )
        .expect("valid open loop");

        let (_, mut with_loop) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel))
                .with_open_loops(Arc::new(TestOpenLoopStore::with_loops(vec![open_loop]))),
        )
        .expect("runtime builds");
        let (model, calls, seen) = RecordingModel::new();
        with_loop = with_loop.with_planner(Planner::from_model(model));
        let outcome = with_loop
            .process_event_with_planner_and_actions(
                quiet_group_message(conversation_id, PersonId::new(), text),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn itself must not fail");
        let PlannedProcessingOutcome::Planned { observation, .. } = &outcome else {
            panic!("这一轮该被观察到，实际 {outcome:?}");
        };
        assert_eq!(
            observation.attention.disposition,
            crate::AttentionDisposition::Attend,
            "说到那件旧事，它就不该在闸门处被丢掉：{:?}",
            observation.attention
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "放过闸门之后她确实考虑了这一轮"
        );
        let activated = {
            let seen = seen.lock().expect("lock");
            seen.first()
                .expect("模型必须看到一次输入")
                .activated_open_loops
                .iter()
                .map(|activation| activation.summary().to_owned())
                .collect::<Vec<_>>()
        };
        assert!(
            activated
                .iter()
                .any(|summary| summary == "辞职那件事后来怎么样了"),
            "那句话把这件事拽了回来，它必须跟着进上下文：{activated:?}"
        );

        // 同一句话、没有那件未结之事：连知觉都过不去，一次都不花。
        let (_, mut bare) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        let (bare_model, bare_calls, bare_seen) = RecordingModel::new();
        bare = bare.with_planner(Planner::from_model(bare_model));
        let bare_outcome = bare
            .process_event_with_planner_and_actions(
                quiet_group_message(conversation_id, PersonId::new(), text),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn itself must not fail");
        let PlannedProcessingOutcome::Planned { observation, .. } = &bare_outcome else {
            panic!("这一轮该被观察到，实际 {bare_outcome:?}");
        };
        assert_eq!(
            observation.attention.disposition,
            crate::AttentionDisposition::ObserveOnly,
            "没有非提不可的事，普通群聊就只是被观察：{:?}",
            observation.attention
        );
        assert_eq!(
            bare_calls.load(Ordering::SeqCst),
            0,
            "她没理由理它时，模型不该被叫醒"
        );
        assert!(bare_seen.lock().expect("lock").is_empty());
    }

    /// 记下"第一道门挡下了这一轮"这条通知的次数，同时数模型调用次数。
    struct GateBlockedRecorder {
        blocked: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
    }

    impl GateBlockedRecorder {
        fn new() -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let blocked = Arc::new(AtomicUsize::new(0));
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    blocked: blocked.clone(),
                    calls: calls.clone(),
                },
                blocked,
                calls,
            )
        }
    }

    impl ModelBackend for GateBlockedRecorder {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(DecisionPlan::silent().with_intent(crate::CognitiveIntent::noop()))
            })
        }

        fn note_gate_blocked_turn(&self, _input: &PlannerInput) {
            self.blocked.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// **重放的事件不许再跑一遍减量。**
    ///
    /// 决策补交（`promote_shadow_candidate`）是把一条**已经作为观察进过感知层**的
    /// 消息重新提交上来；`prepare_turn_input` 里的 `reducer.observe_interaction`
    /// 会把情绪与关系的增量再记一遍——那是"她对这个人的熟悉度涨两次"（§9.87）。
    ///
    /// 判据用**测试专用计数**而不是"有没有多记一条迁移"：减量的增量是**条件性**的
    /// （关系状态不存在时一条都不记），拿迁移条数当判据会在"两条都没记"时空过——
    /// 那是本仓库反复抓到的假测试形状。
    ///
    /// 变异：把 `prepare_turn_input` 里那道 `if !observe { … }` 删掉 ⇒ 红。
    #[tokio::test]
    async fn a_replayed_event_does_not_re_run_the_state_reducer() {
        let conversation_id = ConversationId::new();
        let (_, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        let (model, _calls, _seen) = RecordingModel::new();
        runtime = runtime.with_planner(Planner::from_model(model));

        let before = CognitiveRuntime::replay_reductions_skipped();
        // ① 正常一条：走减量，计数不动。
        runtime
            .process_event_with_planner_and_actions(
                quiet_group_message(conversation_id, PersonId::new(), "第一条"),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn itself must not fail");
        assert_eq!(
            CognitiveRuntime::replay_reductions_skipped(),
            before,
            "没标记的事件照常走减量"
        );

        // ② 标成"已经观察过"：跳过减量，而且这一轮照样跑完。
        let replayed =
            quiet_group_message(conversation_id, PersonId::new(), "第二条").mark_already_observed();
        runtime
            .process_event_with_planner_and_actions(
                replayed,
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn itself must not fail");
        assert_eq!(
            CognitiveRuntime::replay_reductions_skipped(),
            before + 1,
            "标了 already_observed 的那条必须跳过减量"
        );
    }

    /// **第一道门挡下的可开口回合，要报给规划器那一侧。**
    ///
    /// 第 3 步的反事实读数（"她本来会不会开口"）挂在这条通知上：**门有十几处，
    /// "哪一轮被挡下"这个事实只有 Core 知道；而调用模型只有后端能做**（Core 平台中立，
    /// 不调模型、不落库）。不报，那一格就永远是空的——§9.68 量的正是这一格：
    /// 7 天 143 条可开口事件里 117 条被第一道门挡下，读数一条都没有。
    ///
    /// 变异：删掉闸门那处的 `note_gate_blocked_turn` 调用 ⇒ 这条红。
    /// 第二段盯反向：**放过闸门时不许报**——同一轮报两次的话，第二次那条读数
    /// （按"没问过模型"记的）会把真读数盖掉。
    #[tokio::test]
    async fn the_attention_gate_reports_the_turns_it_blocks() {
        let conversation_id = ConversationId::new();

        // ① 普通群聊、没点她名 ⇒ 闸门挡下 ⇒ 报一次，且模型一次都没被叫。
        let (model, blocked, calls) = GateBlockedRecorder::new();
        let (_, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        runtime = runtime.with_planner(Planner::from_model(model));
        let outcome = runtime
            .process_event_with_planner_and_actions(
                quiet_group_message(conversation_id, PersonId::new(), "今天天气不错"),
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn itself must not fail");
        let PlannedProcessingOutcome::Planned { observation, .. } = &outcome else {
            panic!("这一轮该被观察到，实际 {outcome:?}");
        };
        assert_eq!(
            observation.attention.disposition,
            crate::AttentionDisposition::ObserveOnly,
            "没点她名的普通群聊就该只被旁观：{:?}",
            observation.attention
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "闸门后面没有模型调用");
        assert_eq!(
            blocked.load(Ordering::SeqCst),
            1,
            "被挡下的可开口回合必须报**一次**给后端"
        );

        // ② 点了她名 ⇒ 放过闸门 ⇒ 模型真的被叫起来 ⇒ **不许**再报一次。
        let (model, blocked, calls) = GateBlockedRecorder::new();
        let (_, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        runtime = runtime.with_planner(Planner::from_model(model));
        let addressed = WorldEvent::message_received(
            EventPriority::Normal,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id,
                sender: PersonId::new(),
                content: MessageContent::text("芸汐在吗"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Group,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        );
        let outcome = runtime
            .process_event_with_planner_and_actions(
                addressed,
                &ActionArbiter::new(ActionArbiterConfig::default()),
                &FakeActionPort,
            )
            .await
            .expect("the turn itself must not fail");
        let PlannedProcessingOutcome::Planned { observation, .. } = &outcome else {
            panic!("这一轮该被观察到，实际 {outcome:?}");
        };
        assert!(
            observation.attention.should_invoke_planner(),
            "点了她名就该进规划器：{:?}",
            observation.attention
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "进了规划器就要真的问一次");
        assert_eq!(
            blocked.load(Ordering::SeqCst),
            0,
            "放过闸门的回合不许再报一次——那会多出一条按「没问过」记的假读数"
        );
    }

    /// 优先级普通、没点她名的群聊——知觉层最容易直接丢掉的那种。
    fn quiet_group_message(
        conversation_id: ConversationId,
        sender: PersonId,
        text: &str,
    ) -> WorldEvent {
        WorldEvent::message_received(
            EventPriority::Normal,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id,
                sender,
                content: MessageContent::text(text),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Group,
                addressed_to_agent: false,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        )
    }

    /// **没有外部事件时，她自己照样维护。**
    ///
    /// 这是 Phase 8 的总目标：安静不等于死机，也不等于无限思考。一次调用把到点的
    /// 每一拍各跑一遍，每一拍都留下账目；维护那一拍一次模型都不该花。
    #[tokio::test]
    async fn a_quiet_afternoon_still_runs_reflection_and_maintenance() {
        let conversation_id = ConversationId::new();
        let memory = Arc::new(TestMemoryStore::default());
        let open_loops = Arc::new(TestOpenLoopStore::with_loops(vec![
            OpenLoop::new(
                OpenLoopId::new(),
                Owner::Conversation(conversation_id),
                OpenLoopKind::FollowUp,
                "他答应今晚回话",
                Utc::now() - chrono::Duration::hours(20),
            )
            .expect("valid open loop"),
        ]));
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel))
                .with_memory(memory)
                .with_open_loops(open_loops),
        )
        .expect("runtime builds");

        // 一条入站消息把归属记下来（她手上那摊事挂在哪个会话上）。
        let _ = runtime.process_event(ambient_group_message(
            conversation_id,
            PersonId::new(),
            "在吗",
        ));
        // 之后很久没有任何输入。
        let quiet = Utc::now() + chrono::Duration::hours(13);
        let reports = runtime.run_due_ticks(quiet).await;

        let kinds = reports
            .iter()
            .map(crate::TickReport::kind)
            .collect::<Vec<_>>();
        assert!(kinds.contains(&crate::TickKind::Reflection), "{kinds:?}");
        assert!(kinds.contains(&crate::TickKind::Maintenance), "{kinds:?}");

        let reflection = reports
            .iter()
            .find(|report| report.kind() == crate::TickKind::Reflection)
            .expect("reflection report");
        let lines = reflection
            .lines()
            .iter()
            .map(|line| line.what.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(lines.contains("expectation review"), "{lines}");
        assert!(lines.contains("calibration review"), "{lines}");
        assert!(lines.contains("open-loop review"), "{lines}");

        let maintenance = reports
            .iter()
            .find(|report| report.kind() == crate::TickKind::Maintenance)
            .expect("maintenance report");
        let maintenance_lines = maintenance
            .lines()
            .iter()
            .map(|line| line.what.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            maintenance_lines.contains("decay: elapsed"),
            "{maintenance_lines}"
        );
        assert!(
            maintenance_lines.contains("expiration: thoughts"),
            "{maintenance_lines}"
        );
        assert_eq!(
            maintenance.spend().tool_calls,
            0,
            "维护那一拍只读状态与账本：工具与模型都不该动"
        );
        // 十三个小时没人说话：Idle——整理与复盘照跑，省下的是模型的钱。
        assert_eq!(runtime.activity_state(quiet), crate::ActivityState::Idle);

        // 再久一点（一整天以上）→ Offline：只剩维护那一拍。
        let offline = Utc::now() + chrono::Duration::hours(25);
        let reports = runtime.run_due_ticks(offline).await;
        assert_eq!(
            runtime.activity_state(offline),
            crate::ActivityState::Offline
        );
        assert_eq!(
            reports
                .iter()
                .map(crate::TickReport::kind)
                .collect::<Vec<_>>(),
            vec![crate::TickKind::Maintenance],
            "离线时只该跑维护"
        );
    }

    #[tokio::test]
    async fn maintenance_refreshes_owned_state_without_drifting_it_twice() {
        for with_relation_store in [false, true] {
            let person = PersonId::new();
            let conversation = ConversationId::new();
            let affects = Arc::new(TestAffectStore {
                read_back_writes: true,
                ..TestAffectStore::default()
            });
            let relations = Arc::new(RoundTripRelationStore::default());
            let mut services = CoreServices::with_model(FakeModel).with_affect(affects.clone());
            if with_relation_store {
                services = services.with_relations(relations.clone());
            }
            let (_, mut runtime) =
                CognitiveRuntime::new_with_services(RuntimeConfig::default(), services)
                    .expect("runtime");
            let event = direct_message(conversation, person);
            runtime
                .prepare_turn_input(event.clone(), true)
                .await
                .expect("turn");
            let projected_affect = AffectState {
                valence: -0.7,
                arousal: 0.8,
                social_energy: 0.3,
                curiosity: 0.9,
            };
            let projected_relation = RelationState {
                tension: 0.6,
                ..RelationState::new(person)
            };
            *affects.receipt.lock().expect("receipt") = Some(projected_affect);
            relations.set(projected_relation);
            drop(runtime.take_turn_transitions());

            for hours in [13, 26] {
                let reports = runtime
                    .run_due_ticks(Utc::now() + chrono::Duration::hours(hours))
                    .await;
                assert!(reports.iter().any(|report| {
                    report
                        .lines()
                        .iter()
                        .any(|line| line.what == "decay: person state refreshed from stores")
                }));
                assert_eq!(runtime.cognitive.affect(), projected_affect);
                assert_eq!(
                    runtime.cognitive.relation(),
                    with_relation_store.then_some(projected_relation),
                );
                assert_eq!(
                    runtime.cognitive.person_owner(),
                    Some(crate::state::cognitive::PersonStateOwner {
                        person_id: person,
                        conversation_id: Some(conversation),
                    }),
                );
            }
            assert_eq!(affects.updates.lock().expect("writes").len(), 1);
            assert!(
                affects
                    .reads
                    .lock()
                    .expect("reads")
                    .iter()
                    .all(|id| *id == person)
            );
            let input = runtime.planner_input_with_context(event).await;
            assert_eq!(runtime.cognitive.affect(), input.affect);
            assert_eq!(runtime.cognitive.relation(), input.relation);
            let log = runtime.take_turn_transitions().join(" ");
            assert!(!log.contains("affect[elapsed]"), "{log}");
        }
    }

    #[tokio::test]
    async fn failed_maintenance_refresh_keeps_the_whole_owned_snapshot() {
        for fail_affect in [false, true] {
            let person = PersonId::new();
            let affects = Arc::new(TestAffectStore {
                read_back_writes: true,
                ..TestAffectStore::default()
            });
            let relations = Arc::new(RoundTripRelationStore::default());
            let (_, mut runtime) = CognitiveRuntime::new_with_services(
                RuntimeConfig::default(),
                CoreServices::with_model(FakeModel)
                    .with_affect(affects.clone())
                    .with_relations(relations.clone()),
            )
            .expect("runtime");
            runtime
                .prepare_turn_input(direct_message(ConversationId::new(), person), true)
                .await
                .expect("turn");
            let before = (
                runtime.cognitive.person_owner(),
                runtime.cognitive.affect(),
                runtime.cognitive.relation(),
            );
            let projected_affect = AffectState {
                valence: 0.8,
                ..AffectState::default()
            };
            let projected_relation = RelationState {
                familiarity: 0.7,
                ..RelationState::new(person)
            };
            *affects.receipt.lock().expect("receipt") = Some(projected_affect);
            relations.set(projected_relation);
            affects.fail_reads.store(fail_affect, Ordering::SeqCst);
            relations.fail_reads.store(!fail_affect, Ordering::SeqCst);
            let reports = runtime
                .run_due_ticks(Utc::now() + chrono::Duration::hours(13))
                .await;
            assert_eq!(
                (
                    runtime.cognitive.person_owner(),
                    runtime.cognitive.affect(),
                    runtime.cognitive.relation(),
                ),
                before,
            );
            assert!(reports.iter().any(|report| {
                report
                    .lines()
                    .iter()
                    .any(|line| line.what.contains("person state refresh pending"))
            }));
            affects.fail_reads.store(false, Ordering::SeqCst);
            relations.fail_reads.store(false, Ordering::SeqCst);
            runtime
                .run_due_ticks(Utc::now() + chrono::Duration::hours(26))
                .await;
            assert_eq!(runtime.cognitive.person_owner(), before.0);
            assert_eq!(runtime.cognitive.affect(), projected_affect);
            assert_eq!(runtime.cognitive.relation(), Some(projected_relation));
            assert_eq!(affects.updates.lock().expect("writes").len(), 1);
        }
    }

    /// A bare, unscoped in-memory state has no storage clock to refresh.
    #[tokio::test]
    async fn maintenance_decays_what_nothing_has_touched() {
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        runtime
            .cognitive
            .hydrate_affect(crate::executive::plan::AffectState {
                valence: -0.9,
                arousal: 0.9,
                social_energy: 0.2,
                curiosity: 0.9,
            });
        let before = runtime.cognitive.affect();

        let reports = runtime
            .run_due_ticks(Utc::now() + chrono::Duration::hours(13))
            .await;
        assert!(
            reports
                .iter()
                .any(|report| report.kind() == crate::TickKind::Maintenance),
            "维护那一拍必须跑到"
        );
        let after = runtime.cognitive.affect();
        assert!(
            (after.valence - before.valence).abs() > f32::EPSILON
                || (after.arousal - before.arousal).abs() > f32::EPSILON
                || (after.social_energy - before.social_energy).abs() > f32::EPSILON,
            "过了十三个小时，情绪该往基线漂：{before:?} -> {after:?}"
        );
        assert!(
            after.arousal < before.arousal,
            "兴奋该退下去：{} -> {}",
            before.arousal,
            after.arousal
        );
    }

    /// **离线想事有额度、有深度、有寿命。**
    ///
    /// 连着跑好几拍复盘，念头不会无限长：集合有界、深度不超过这一拍的预算、
    /// 而且每一拍都记得住自己花了多少。
    #[tokio::test]
    async fn offline_thinking_stays_inside_the_tick_budget() {
        let conversation_id = ConversationId::new();
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel))
                .with_memory(Arc::new(TestMemoryStore::default())),
        )
        .expect("runtime builds");
        let _ = runtime.process_event(ambient_group_message(
            conversation_id,
            PersonId::new(),
            "在吗",
        ));

        let mut spent_thoughts = 0;
        for round in 1..=4 {
            let now = Utc::now() + chrono::Duration::hours(7 * round);
            for report in runtime.run_due_ticks(now).await {
                spent_thoughts += report.spend().thoughts;
                if report.kind() == crate::TickKind::Reflection {
                    let budget = crate::TickBudget::for_kind(crate::TickKind::Reflection);
                    assert!(
                        report.spend().thoughts <= budget.thoughts,
                        "这一拍想的念头数超了预算：{}",
                        report.spend().thoughts
                    );
                }
            }
            assert!(
                runtime.offline_thoughts().count() <= crate::MAX_THOUGHTS,
                "念头集合必须有界：{}",
                runtime.offline_thoughts().count()
            );
            assert!(
                runtime
                    .offline_thoughts()
                    .all(|thought| thought.depth() <= 3),
                "离线想出来的念头不该越过深度上限"
            );
        }
        assert!(runtime.tick_log().count() <= 16, "节拍的账也要有界");
        let _ = spent_thoughts;
    }

    /// **高压力的离线念头要进入宿主可轮询的唤醒通道。**
    ///
    /// 这里走真实的 reflection → `think_offline` 路径，不直接构造
    /// `WakeRequest` 或调用队列。宿主拿到请求后确认一次即可；确认之前同一去重键
    /// 不能重复消费，确认之后下一次新的 reflection 才能再次唤醒。
    #[tokio::test]
    async fn offline_thinking_emits_a_host_wake_request_once_per_claim() {
        let conversation_id = ConversationId::new();
        let base = Utc::now();
        let draft = OpenLoopDraft::new(
            Owner::Conversation(conversation_id),
            OpenLoopKind::FollowUp,
            "等待面试结果",
        )
        .expect("valid open-loop draft")
        .with_salience(100)
        .expect("valid salience")
        .with_due_at(Some(base - chrono::Duration::hours(1)));
        let open_loop =
            OpenLoop::from_draft(OpenLoopId::new(), &draft, base - chrono::Duration::hours(2))
                .expect("valid open loop");
        let (handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel))
                .with_memory(Arc::new(TestMemoryStore::default()))
                .with_open_loops(Arc::new(TestOpenLoopStore::with_loops(vec![open_loop]))),
        )
        .expect("runtime builds");

        let _ = runtime.process_event(ambient_group_message(
            conversation_id,
            PersonId::new(),
            "在吗",
        ));

        let first_reports = runtime
            .run_due_ticks(base + chrono::Duration::hours(7))
            .await;
        let first_reflection = first_reports
            .iter()
            .find(|report| report.kind() == crate::TickKind::Reflection)
            .expect("reflection tick");
        assert_eq!(first_reflection.wake_requests().len(), 1);

        let first = handle.drain_wake_requests();
        assert_eq!(first.len(), 1);
        let request = &first[0];
        assert_eq!(request.owner, Owner::Conversation(conversation_id));
        assert!(matches!(
            request.reason,
            super::WakeReason::ThoughtPressure {
                source: crate::ThoughtSource::OpenLoop
            }
        ));
        assert!(request.salience >= super::WAKE_PRESSURE_THRESHOLD);
        assert!(request.expires_at > request.created_at);
        assert!(handle.drain_wake_requests().is_empty());

        handle.acknowledge_wake_request(&request.dedupe_key);
        let second_reports = runtime
            .run_due_ticks(base + chrono::Duration::hours(13))
            .await;
        assert!(
            second_reports
                .iter()
                .any(|report| !report.wake_requests().is_empty())
        );
        assert_eq!(handle.drain_wake_requests().len(), 1);
    }

    /// **任务静默结束时，那批预期必须走完整的结算链。**
    ///
    /// 这里曾经写着"结果反正没人读"就丢掉——代价是 `Violated`（`Contradicted`：
    /// 她原本确信的事被现实否掉）那一整支在生产里成了死代码：没有预测误差、
    /// 没有校准读数、没有工作记忆观察，挂着的 subject 也再没人清。
    #[tokio::test]
    async fn a_quiet_task_still_settles_its_expectations_into_the_prediction_pipeline() {
        let (handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        let root = crate::EventId::new();
        let scope = crate::executive::ExecutiveScope::Global;
        let expectation = crate::Expectation::new(
            crate::ActionId::new(),
            crate::executive::ExpectedEventPattern::ToolCompleted {
                operation: "web.search".to_owned(),
            },
            0.8,
            Some(Utc::now() + chrono::Duration::minutes(5)),
        )
        .for_trace(root);
        let expectation_id = expectation.id;
        assert!(
            runtime
                .executive
                .register_expectation(expectation)
                .unwrap_or(false),
            "预期该注册成功"
        );
        assert_eq!(
            runtime.executive.snapshot().pending_expectations.len(),
            1,
            "注册之后它是挂着的"
        );

        // 这一趟任务就此安静下来：没有任何事件来兑现它。
        runtime.release_tool_budget_root_if_terminal(root);

        assert!(
            runtime.executive.snapshot().pending_expectations.is_empty(),
            "任务结束后它不该再挂着"
        );
        let errors = runtime.predictions.salient_for(&scope, Utc::now(), 8);
        let contradicted = errors
            .iter()
            .find(|error| error.correlation.expectation_id == expectation_id)
            .expect("静默结束必须留下一条预测误差");
        assert_eq!(
            contradicted.outcome,
            crate::prediction::ExpectationOutcome::Contradicted,
            "没有兑现就是被否定"
        );
        assert!(
            (contradicted.magnitude - 0.8).abs() < 0.01,
            "误差大小该是她当时的把握：{}",
            contradicted.magnitude
        );
        assert_eq!(contradicted.domain, crate::PredictionDomain::Tool);

        // 同一记误差必须同时落进校准账本：0.5 - 0.5×0.5×0.8 = 0.3。
        let tool = crate::CalibrationScope::tool("web.search");
        let confidence = runtime
            .calibration
            .confidence(&tool, Utc::now())
            .expect("工具该有校准读数");
        assert!(
            (confidence - 0.3).abs() < 0.01,
            "校准账本要按同一条误差扣：{confidence}"
        );
        assert!(
            !runtime.calibration.is_unusable(&tool, Utc::now()),
            "一次静默不该把一个工具打成不可用（观察次数还不够）"
        );
        let _ = handle;
    }

    /// **兑现也要走同一条链**：成功不是"没什么可记的"。
    ///
    /// 与上面那条配对：一条工具预期被真的兑现时，同样要留下预测误差（这次是
    /// `Confirmed`）、同样要让校准账本记一笔命中——只记失败会让"一直好用"的工具
    /// 永远停在起点。
    #[tokio::test]
    async fn a_fulfilled_expectation_still_writes_its_success_into_the_pipeline() {
        let (handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        let expectation = crate::Expectation::new(
            crate::ActionId::new(),
            crate::executive::ExpectedEventPattern::ToolCompleted {
                operation: "time.now".to_owned(),
            },
            0.6,
            Some(Utc::now() + chrono::Duration::minutes(5)),
        );
        let expectation_id = expectation.id;
        assert!(
            runtime
                .executive
                .register_expectation(expectation)
                .unwrap_or(false)
        );

        // 现实来了：那条工具真的完成了。
        let event = WorldEvent::new(
            Utc::now(),
            crate::EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::ToolCompleted(crate::perception::event::ToolCompletedEvent {
                operation: "time.now".to_owned(),
                output: "2026-09-17".to_owned(),
                requires_follow_up: false,
            }),
        );
        let resolved = runtime.executive.observe_expectations_resolved(&event);
        assert_eq!(resolved.len(), 1, "这条事件该兑现那一条预期");
        runtime.record_expectation_results(resolved, Some(&event));

        let errors = runtime.predictions.salient_for(
            &crate::executive::ExecutiveScope::Global,
            Utc::now(),
            8,
        );
        let confirmed = errors
            .iter()
            .find(|error| error.correlation.expectation_id == expectation_id)
            .expect("兑现同样是一条预测误差（这次是正的）");
        assert_eq!(
            confirmed.outcome,
            crate::prediction::ExpectationOutcome::Confirmed
        );
        assert!(confirmed.direction > 0.0, "兑现的方向是正的");
        assert!(
            (confirmed.magnitude - 0.25 * (1.0 - 0.6)).abs() < 0.01,
            "被证实的误差按确认下限算：{}",
            confirmed.magnitude
        );

        let tool = crate::CalibrationScope::tool("time.now");
        let confidence = runtime
            .calibration
            .confidence(&tool, Utc::now())
            .expect("命中也要记一笔读数");
        assert!(confidence > 0.5, "命中之后置信度该高于起点：{confidence}");
        let _ = handle;
    }

    /// **一批里成的那条兑现、败的那条不兑现——连校准账本一起。**
    ///
    /// 与上一条同一条链，只是结果装在信封里（[`TOOL_BATCH_OPERATION`]）。此前匹配
    /// 只比 `operation` 名、不看逐条 `status`，于是同一批里 `status:"failed"` 的那条
    /// 也**兑现成一次成功命中**：校准置信度被推高、还多一条正向的 confirmation 误差。
    /// 同一个事实在"单工具轮"记不准、在"多工具轮"记准，那是纯记账错误。
    ///
    /// 两侧一起断言才排除蒙对：成功的那条必须真有校准读数，失败的那条必须**一条
    /// 读数都没有**（它还在挂着等现实，不是"记了一次落空"）。
    #[tokio::test]
    async fn a_mixed_tool_batch_settles_only_the_successful_tool_as_confirmed() {
        let (handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        for operation in ["web.search", "calculator"] {
            let expectation = crate::Expectation::new(
                crate::ActionId::new(),
                crate::executive::ExpectedEventPattern::ToolCompleted {
                    operation: operation.to_owned(),
                },
                0.6,
                Some(Utc::now() + chrono::Duration::minutes(5)),
            );
            assert!(
                runtime
                    .executive
                    .register_expectation(expectation)
                    .unwrap_or(false)
            );
        }

        let envelope = WorldEvent::new(
            Utc::now(),
            crate::EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::ToolCompleted(crate::perception::event::ToolCompletedEvent {
                operation: crate::executive::TOOL_BATCH_OPERATION.to_owned(),
                output: r#"{"results":[{"operation":"web.search","status":"completed"},{"operation":"calculator","status":"failed"}]}"#
                    .to_owned(),
                requires_follow_up: false,
            }),
        );
        let resolved = runtime.executive.observe_expectations_resolved(&envelope);
        assert_eq!(
            resolved.len(),
            1,
            "这一批里只有成功的那条该被兑现：{:?}",
            resolved
                .iter()
                .map(|resolved| resolved.expectation.expected_event.subject())
                .collect::<Vec<_>>()
        );
        let settled = resolved[0].expectation.expected_event.subject();
        assert_eq!(
            settled,
            crate::ExpectationSubject::Tool {
                operation: "web.search".to_owned(),
            },
            "被兑现的必须是成功的那条"
        );
        runtime.record_expectation_results(resolved, Some(&envelope));

        let now = Utc::now();
        let confirmed = runtime
            .calibration
            .confidence(&crate::CalibrationScope::tool("web.search"), now)
            .expect("成功的那条该留下校准读数");
        assert!(confirmed > 0.5, "命中之后置信度该高于起点：{confirmed}");
        assert!(
            runtime
                .calibration
                .confidence(&crate::CalibrationScope::tool("calculator"), now)
                .is_none(),
            "失败的那条不许被记成命中——它还在等现实，不该有任何校准读数"
        );
        let _ = handle;
    }

    /// **她想的事要留在认知状态里，不只是给模型看一眼。**
    ///
    /// `TaskUpdate::Thoughts` 此前全仓没有一个调用点，工作记忆里的 `thoughts`
    /// 永远是空的。这条钉住生产写入路径：一轮之后，这一趟任务的工作记忆里装着她
    /// 刚才想到的事。
    #[tokio::test]
    async fn a_turn_records_its_thoughts_into_the_task_working_memory() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let open_loop = OpenLoop::new(
            OpenLoopId::new(),
            Owner::Conversation(conversation_id),
            OpenLoopKind::FollowUp,
            "他答应今晚回话",
            Utc::now() - chrono::Duration::hours(20),
        )
        .expect("valid open loop");
        let (_handle, mut runtime) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel))
                .with_open_loops(Arc::new(TestOpenLoopStore::with_loops(vec![open_loop]))),
        )
        .expect("runtime builds");

        let event = quiet_group_message(conversation_id, person_id, "他答应今晚回话这件事");
        let root = event.trace().root_event_id();
        // 走装配那一步：念头在那里被折出来（`planner_input_with_context` 是只读的，
        // 写回工作记忆由调用方那一层负责）。
        let input = runtime.planner_input_with_context(event).await;
        assert!(
            !input.thoughts.is_empty(),
            "这一轮该想到点什么：{:?}",
            input.thoughts
        );
        runtime.record_task_thoughts(root, &input.thoughts);

        let working = runtime
            .cognitive
            .task(root)
            .expect("任务的工作记忆该被建起来");
        assert_eq!(
            working.thoughts().len(),
            input.thoughts.len(),
            "想到的事该原样留在工作记忆里"
        );
        assert!(
            working
                .thoughts()
                .iter()
                .any(|thought| thought.subject().contains("他答应今晚回话")),
            "那件未结之事该在里面：{:?}",
            working.thoughts()
        );
        // 念头不是步骤：它不该让"这一趟做过什么"看起来有内容。
        assert!(working.is_empty());
    }

    /// **认知判据表在生产里真的生效。**
    ///
    /// 在此之前 `set_cognitive_parameters` 全仓没有一个调用者：表达门槛、冲动权重
    /// 永远是 `default()`——"调参"这件事在生产里不存在。现在它由 `RuntimeConfig`
    /// 在构造时确定，测试必须能证明改它真的改变行为，而不是只换了一个字段。
    #[tokio::test]
    async fn custom_cognitive_parameters_change_production_behaviour() {
        let tuning = crate::expression::CognitiveParameters {
            // 把门槛抬到几乎不可能越过：同一句话，她就不该再开口。
            expression_threshold: 0.99,
            ..crate::expression::CognitiveParameters::default()
        };
        let eager = crate::expression::CognitiveParameters {
            // 反过来：门槛压到极低，同一句话她一定开口。两侧一起钉，才排除
            // "这句话本来就说不说都行"这种巧合。
            expression_threshold: 0.02,
            ..crate::expression::CognitiveParameters::default()
        };
        assert!(tuning.validate().is_ok(), "这份判据表本身要合法");

        let strict = RuntimeConfig {
            cognitive: tuning,
            ..RuntimeConfig::default()
        };
        let (_handle, runtime) =
            CognitiveRuntime::new_with_services(strict, CoreServices::new(Arc::new(FakeModel)))
                .expect("runtime builds");
        assert_eq!(
            runtime.expression.parameters().expression_threshold,
            0.99,
            "构造时传进去的判据表必须在 runtime 里生效"
        );

        let (_handle, relaxed) = CognitiveRuntime::new_with_services(
            RuntimeConfig::default(),
            CoreServices::new(Arc::new(FakeModel)),
        )
        .expect("runtime builds");
        assert_eq!(
            relaxed.expression.parameters().expression_threshold,
            crate::expression::CognitiveParameters::default().expression_threshold,
            "不传时仍然是默认那一份"
        );

        // 而且它真的改变判定：同一句话、同一份状态，只有门槛不同。
        let event = crate::WorldEvent::message_received(
            crate::EventPriority::Normal,
            crate::perception::event::MessageReceivedEvent {
                message_id: crate::MessageId::new(),
                conversation_id: ConversationId::new(),
                sender: PersonId::new(),
                content: crate::perception::event::MessageContent::text("在吗"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: crate::ConversationKind::Direct,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        );
        let view = |system: &crate::ExpressionSystem| {
            system.assess(
                &crate::ExpressionInput {
                    source: crate::ExpressionSource::Inbound {
                        event: &event,
                        attention: crate::AttentionSystem.evaluate(&event),
                    },
                    affect: crate::executive::plan::AffectState::default(),
                    personality: None,
                    self_assurance: crate::SelfAssessment::steady(),
                    relation: None,
                    activations: &[],
                    goals: &[],
                    pending_expectations: 0,
                    pending_expectation_ids: &[],
                    conversation: None,
                    prediction_pressure: 0.0,
                    thought_pressure: 0.0,
                    now: Utc::now(),
                },
                crate::ExpressionVerdict::Approve,
            )
        };
        let strict_expression =
            crate::ExpressionSystem::new(tuning).expect("同一份判据表能建出表达系统");
        let eager_expression =
            crate::ExpressionSystem::new(eager).expect("同一份判据表能建出表达系统");
        assert!(
            !view(&strict_expression).is_speak(),
            "门槛抬到 0.99 之后，同一句话不该再让她开口"
        );
        assert!(
            view(&eager_expression).is_speak(),
            "门槛压到 0.02 之后，同一句话该让她开口——判据表真的在起作用，而不只是换了个字段"
        );
    }
}
