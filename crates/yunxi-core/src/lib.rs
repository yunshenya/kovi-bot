//! Platform-neutral domain primitives and the observe-only Yunxi runtime.
//!
//! This crate describes what Yunxi observes and keeps in working state. Hosts
//! translate environment-specific events into these types and own all concrete
//! side effects and infrastructure.

pub mod action;
pub mod arbiter;
pub mod attention;
pub mod channel;
pub mod conversation;
pub mod delivery;
pub mod driver;
pub mod event;
pub mod executive;
pub mod goal;
pub mod identity;
pub mod intent;
pub mod memory;
pub mod mind;
pub mod model;
pub mod open_loop;
pub mod planner;
pub mod ports;
pub mod proactive;
pub mod runtime;
pub mod working_memory;
pub mod working_state;
pub mod world_model;

pub use world_model::*;

pub use action::{
    ActAction, ActionClass, ActionId, ActionMetadata, ActionScope, ActionValidationError,
    HostMedium, MAX_ACTION_IDEMPOTENCY_KEY_BYTES, MAX_ACTION_IDEMPOTENCY_KEY_CHARS,
    MAX_TOOL_INPUT_BYTES, MAX_TOOL_INPUT_CHARS, MAX_TOOL_NAME_BYTES, MAX_TOOL_NAME_CHARS, PortCall,
    ProposedAction, SpeakAction, SpeakMedium, SpeakTarget, event_action_idempotency_key,
};
pub use arbiter::{
    Access, ActOutcome, ActPortFuture, ActionArbiter, ActionArbiterConfig, ActionCapability,
    ActionDescriptor, ActionOutcome, ActionPort, ActionPortError, ActionReceipt, ActionRejection,
    ActionResult, AuthorizationPolicy, EffectScope, EnvironmentCapabilities, ExecutionTimer,
    ExpressionOutcome, ExpressionPortFuture, MAX_RATE_LIMIT_WINDOW_ENTRIES,
    MAX_TRACKED_ACTION_KEYS, MAX_TRACKED_ACTION_SCOPES, PortAnswer, RateLimit, Reach, StaleReason,
};
pub use attention::{AttentionDisposition, AttentionReason, AttentionResult, AttentionSystem};
pub use channel::{ChannelAdapter, CoreHost, services_with_model};
pub use conversation::{
    AutonomyPolicy, ConversationLifecycle, ConversationLifecycleError, ConversationPhase,
    MAX_LIFECYCLE_PARTICIPANTS,
};
pub use delivery::{
    DeliveryResolutionError, DeliveryResolver, DeliveryResolverFuture, DeliveryRoute,
};
pub use driver::{
    AutonomousTurnDisposition, CognitiveTurnObserver, TurnHook, TurnOutcome, TurnReport, drain,
    drain_observed, run, run_bounded, run_observed, run_observed_bounded,
};
pub use event::{
    ActionFailedEvent, ActionRejectedEvent, ActionSucceededEvent, Attachment, AttachmentKind,
    AutonomousConversationTickEvent, EventPriority, EventScope, EventType, EventValidationError,
    GoalCompletedEvent, GoalUpdatedEvent, HostDeclaredEvent, HostForm,
    InteractionCuesObservedEvent, MAX_HOST_EVENT_KIND_BYTES, MAX_HOST_EVENT_SUMMARY_BYTES,
    MAX_HOST_EVENT_SUMMARY_CHARS, MAX_HOST_FORM_DETAIL_CHARS, MAX_HOST_FORM_NAME_CHARS,
    MAX_MESSAGE_ATTACHMENTS, MAX_MESSAGE_CONTENT_BYTES, MAX_MESSAGE_CONTENT_CHARS,
    MAX_TOOL_ERROR_DETAIL_BYTES, MAX_TOOL_ERROR_DETAIL_CHARS, MAX_TOOL_RESULT_BYTES,
    MAX_TOOL_RESULT_CHARS, Message, MessageCollisionDetectedEvent, MessageContent,
    MessageReceivedEvent, MessageSentEvent, MessageValidationError, ProspectiveMemoryEvent,
    REQUESTED_MESSAGE_COUNT_RANGE, ReminderDueEvent, ToolCompletedEvent, ToolFailedEvent,
    TraceContext, TraceError, WorldEvent, WorldEventKind,
};
pub use executive::EvidencePolarity as ExecutiveEvidencePolarity;
pub use executive::{
    AttentionBudget, AttentionBudgetSnapshot, AttentionCost, BudgetError, BudgetGrant,
    CognitiveBudget, ConfidenceCalibration, ConfidenceLevel, ConfidenceUpdate, ConflictId,
    ConflictKind, ConflictMonitor, ConflictMonitorConfig, ConflictRef, ConflictSnapshot,
    ConflictStatus, ConflictValidationError, ConsistencyKind, ConsistencySeverity,
    DecisionActionKind, DecisionRecord, DecisionRecordId, DecisionRecordPersistence,
    DecisionRecordRetention, DecisionRecordSnapshot, EvidenceSource, EvidenceWeight,
    ExecutiveConflict, ExecutiveController, ExecutivePersistenceError, ExecutivePolicy,
    ExecutivePolicyError, ExecutiveReasonTag, ExecutiveRuntime, ExecutiveScope, ExecutiveSnapshot,
    ExecutiveStore, ExecutiveStoreFuture, ExecutiveTierDecision, Expectation, ExpectationId,
    ExpectationObservation, ExpectationSnapshot, ExpectationStatus, ExpectationStore,
    ExpectationTracker, ExpectationTrackerConfig, GoalPrioritySnapshot, HardPriority,
    HypothesisState, MAX_ACTIVE_PLANS, MAX_CONFLICT_PARTICIPANTS, MAX_PLAN_REVISIONS,
    MAX_PLAN_STEPS, MAX_REASON_TAGS, MAX_SNAPSHOT_ITEMS, OutgoingSource, PendingOutgoing,
    PlanError, PlanId, PlanRevision, PlanSnapshot, PlanStaleReason, PlanState, PlanStatus,
    PlanStep, PlanStepId, PlanStepKind, PlanStepStatus, PlanStore, PlanValidationError,
    ResolvedExpectation, RetryPolicy, SelfConsistencyConflict, SnapshotExpectation, SnapshotPlan,
    confidence_level, hypothesis_state, update_confidence,
};
pub use goal::{
    Goal, GoalDraft, GoalKind, GoalOwner, GoalState, GoalValidationError, MAX_GOAL_DETAILS_BYTES,
    MAX_GOAL_DETAILS_CHARS, MAX_GOAL_TITLE_BYTES, MAX_GOAL_TITLE_CHARS,
};
pub use identity::{
    ConversationId, ConversationKind, ConversationMember, ConversationMemberValidationError,
    EventId, ExternalConversation, ExternalIdentity, ExternalReferenceError, GoalId,
    MAX_CONVERSATION_MEMBER_ROLE_BYTES, MAX_CONVERSATION_MEMBER_ROLE_CHARS, MAX_EXTERNAL_ID_BYTES,
    MAX_PLATFORM_ID_BYTES, MemoryId, MessageId, OpenLoopId, PersonId, PlatformId,
};
pub use intent::{CognitiveIntent, IntentValidationError, ToolNotificationPolicy};
pub use memory::{
    DEFAULT_MEMORY_REQUEST_IMPORTANCE, MAX_MEMORY_CONTENT_BYTES, MAX_MEMORY_CONTENT_CHARS,
    MAX_MEMORY_IMPORTANCE, MAX_MEMORY_QUERY_BYTES, MAX_MEMORY_REQUEST_CONTENT_CHARS,
    MAX_MEMORY_SUBJECT_BYTES, MAX_MEMORY_TAG_BYTES, MAX_MEMORY_TAGS, MAX_PERSON_PROFILE_FACTS,
    MAX_PERSON_PROFILE_LINE_CHARS, MEMORY_PROTECTED_IMPORTANCE, Memory, MemoryDraft, MemoryKind,
    MemoryQuery, MemoryRequest, MemoryRequestError, MemoryScope, MemoryScopeKind,
    MemoryValidationError, profile_lines, remember_standing_requirement, world_fact_draft,
};
pub use mind::*;
pub use model::*;
pub use open_loop::{
    DeferOutcome, MAX_OPEN_LOOP_DEDUPE_KEY_BYTES, MAX_OPEN_LOOP_SALIENCE,
    MAX_OPEN_LOOP_SUMMARY_BYTES, MAX_OPEN_LOOP_SUMMARY_CHARS, OpenLoop, OpenLoopDraft,
    OpenLoopKind, OpenLoopOwner, OpenLoopStatus, OpenLoopValidationError, world_loop_draft,
};
pub use planner::{
    AffectState, ConversationTurnDirective, DecisionDisposition, DecisionPlan,
    InteractionCueValidationError, InteractionCues, InteractionStateEvolution,
    MAX_PLAN_EXPECTATION_WINDOW_SECS, MAX_PLAN_EXPECTATIONS, MAX_PLAN_GOAL_BYTES,
    MAX_PLAN_GOAL_CHARS, MAX_PLANNER_GOALS, MAX_PLANNER_INTENTS, MAX_PLANNER_MEMORIES,
    MAX_PLANNER_OPEN_LOOPS, MAX_PLANNER_STATE_UPDATES, MAX_PLANNER_TOPIC_BYTES,
    MAX_PLANNER_TOPIC_CHARS, MIN_PLAN_EXPECTATION_WINDOW_SECS, MINIMUM_DRIFT, ModelBackend,
    ModelBackendError, ModelBackendFuture, PersonStateRead, PlanExpectation, PlanGoal, Planner,
    PlannerError, PlannerInput, PlannerInputValidationError, PlannerOutput,
    PlannerOutputValidationError, PlannerStateSnapshot, RelationNudge, RelationPull, RelationState,
    StateUpdateProposal, adjust_relation_tension, apply_interaction_cues, apply_relation_nudge,
    drift_affect_state, drift_relation_state, evolve_interaction_state, relation_evidence_nudge,
    relation_half_lives,
};
pub use ports::{
    AffectStore, AffectStoreError, AffectStoreFuture, Clock, ConversationMemberStore,
    ConversationMemberStoreError, ConversationMemberStoreFuture, CoreServices,
    DEFAULT_OPEN_LOOP_CLAIM_LEASE, GoalStore, GoalStoreError, GoalStoreFuture, IdentityStore,
    IdentityStoreError, IdentityStoreFuture, MemoryStore, MemoryStoreError, MemoryStoreFuture,
    OpenLoopStore, OpenLoopStoreError, OpenLoopStoreFuture, RelationStore, RelationStoreError,
    RelationStoreFuture, SystemClock,
};
pub use proactive::{
    MAX_PROACTIVE_CANDIDATES, MotiveCriterion, ProactiveCandidate, ProactiveContext,
    ProactiveDecision, ProactiveMotive, ProactiveOpportunity, ProactiveSilenceReason,
    ProactiveSystem, ProactiveTuning, ProactiveValidationError, ProspectiveSignal,
    validate_speak_medium,
};
pub use runtime::{
    Admission, CognitiveRuntime, DataErasureError, MAX_BLOCKED_DATA_ERASURE_CONVERSATIONS,
    MAX_BLOCKED_DATA_ERASURE_PEOPLE, MAX_DATA_ERASURE_CONVERSATIONS, MAX_TASK_ROUNDS,
    MAX_TASK_TOOL_ACTIONS, MAX_TOOL_ACTIONS_PER_TRACE, MIN_UNFINISHED_TASKS_FOR_LIMITATION,
    PlannedProcessingOutcome, ProcessingOutcome, RuntimeConfig, RuntimeConfigError, RuntimeHandle,
    RuntimeObservation, SelfEfficacyEvidence, SubmitError, TaskBudget,
    planned_action_idempotency_key,
};
pub use working_memory::{
    MAX_WORKING_ARGUMENT_CHARS, MAX_WORKING_ENTRIES, MAX_WORKING_EXPECTATION_CHARS,
    MAX_WORKING_FAILURE_CHARS, MAX_WORKING_RESULT_CHARS, MAX_WORKING_TOOL_NAME_CHARS,
    PlannerWorkingMemory, WorkingAttempt, WorkingAttemptOutcome, WorkingEntry, WorkingEntryPayload,
    WorkingObservation, WorkingObservationOutcome, attempt_from_intent, describe_expectation,
    observation_outcome,
};
pub use working_state::{
    CompactEvent, ConversationSnapshot, MAX_HOST_HISTORY_LINE_CHARS, MAX_HOST_HISTORY_LINES,
    StateUpdate, WorkingState, WorkingStateConfig, WorkingStateConfigError, WorkingStateError,
};
