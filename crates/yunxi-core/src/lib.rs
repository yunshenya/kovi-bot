//! Platform-neutral domain primitives and the Yunxi cognitive core.
//!
//! This crate describes what Yunxi observes and keeps in working state. Hosts
//! translate environment-specific events into these types and own all concrete
//! side effects and infrastructure.
//!
//! # 认知闭环
//!
//! 有一条链路贯穿整个 crate。每个领域阶段只回答一个问题；表达候选会与模型
//! 完成一次有界复核：
//!
//! | 阶段 | 问的问题 | 落在哪里 |
//! |---|---|---|
//! | 知觉 | 这条事件是什么？ | [`attention::AttentionSystem`] |
//! | 注意 | 它现在有多扎眼？ | [`AttentionResult::salience`] + [`activate_open_loops`] |
//! | 状态 | 她现在是什么状态？ | [`AffectState`] / [`RelationState`] + [`drift_affect_state`] |
//! | 预测 | 她原本以为接下来会怎样？ | [`ExecutiveController`](executive::ExecutiveController) |
//! | 误差 | 现实差了多少、往哪个方向？ | [`prediction`] |
//! | 未闭合 | 她脑子里还剩什么事？ | [`open_loop`] |
//! | 编码 | 这段经历值不值得记住？ | [`EncodingStrength`] |
//! | **表达提案** | **她现在倾向于开口、等待还是沉默？** | [`ExpressionSystem`] |
//! | 模型复核 | 接受候选，还是基于完整上下文请求一次改判？ | [`ModelBackend`] |
//! | 最终约束 | 这个计划能否真的执行？ | [`ExecutiveController`](executive::ExecutiveController) |
//!
//! **最重要的一条边界是"表达提案 ⇄ 模型复核"**：`yunxi-core` 先给出开口、
//! 等待或沉默候选，以及真要表达时的目标与约束；模型可接受候选，也可基于记忆、
//! 心智与世界状态请求一次改判。反馈只有一轮，最终仍由 Core 的权限、目标、限频、
//! 预算与仲裁约束决定能否执行。停止请求、无投递目标等硬禁令不会进入模型。
//!
//! # 四种"未来 / 过去"的东西，不要混
//!
//! 它们是四个不同的类型、四个不同的 owner，各自回答一个不同的问题。
//! **这份表是唯一定义处**；四个模块的类型文档只指过来，不各写一份。
//!
//! | 类型 | 回答的问题 | 时间朝向 | 谁写 | 谁结算 |
//! |---|---|---|---|---|
//! | [`Goal`] | **我希望未来达到什么** | 未来（长期方向） | 人 / 会话 / 宿主的目标账本（`GoalStore`） | 人（完成 / 暂停 / 取消），Core 只管状态机不合法就拒 |
//! | [`OpenLoop`] | **我已经开始、但还没做完的事** | 从现在指向未来，且**现在仍占着认知资源** | Core（表达等待落成 FollowUp、宿主记承诺、感知层记到期） | 做了、放弃了、或错过了 |
//! | [`Expectation`](executive::Expectation) | **我预测接下来会发生什么** | 从现在指向**某个具体事件** | Core（每轮派发动作前自动登记） | 那个事件来了 / 到点了没来 / 被否定 / 她自己撤回 |
//! | [`Memory`] | **过去发生过什么** | 过去 | 宿主落档 + 归纳（见 [`memory_trace`]） | 不结算：只会衰减、被强化、被淘汰 |
//!
//! 四条最容易混的界线：
//!
//! - **Goal 与 OpenLoop**：Goal 是**方向**（"把那本书写完"），OpenLoop 是**手上
//!   这件没做完的事**（"他答应今晚回话，还没回"）。一件事做完了，Goal 可能还在；
//!   OpenLoop 了结不改变任何 Goal。
//! - **OpenLoop 与 Expectation**：OpenLoop 说的是"我还有事没了"，Expectation 说的是
//!   "我猜接下来会发生某件事"。**等一个结果**会同时有两者：OpenLoop 记"我在等"，
//!   Expectation 记"我猜他会回话"。前者的了结由人或 Core 决定，后者的了结由**现实**
//!   决定——现实没来，预期就作废，但那件事还在她手上。
//! - **Expectation 与 Memory**：只有现实发生之后才有记忆；预期是**事前**写下的赌注，
//!   它的价值恰恰在于事后能对账（见 [`prediction`] 的 `PredictionError`）。
//! - **OpenLoop 与 Memory**：未结之事**不是**记忆条目。它可以将来变成一条记忆
//!   （做完了、或有结论了），但在此之前它影响的是 attention / 表达 / 召回，
//!   而不是"她记得什么"。
//!
//! 一条红线：**未结之事不等于必须回复**。它最多把一条事件的知觉抬到 `Attend`
//! （见 [`attention::AttentionDisposition`]），永远不会把它抬到 `MustHandle`——
//! 那一路是"这话是冲她说的"独占的。
//!
//! Phase 5 曾写下"不引入 SelfModel / Thought"——那时它们会把这四者边界搅糊。
//! Phase 7 把它们补上了，各自有明确的落点，边界因此没有被重新搅糊：
//!
//! - **Thought**（[`thought`]）是一条**从已有状态里折出来**的认知项，七类来源封闭、
//!   有显著度与寿命，**由纯函数产生、不经模型**；它走
//!   `Thought → WorkingMemory → Attention → （可能）ExpressionDrive → Executive`，
//!   永不直接变成一条消息。
//! - **SelfModel** 分成两半：稳定的 [`mind::SelfIdentity`]（她是谁，
//!   证据改不动）与动态的 `SelfBelief`（**故意不经 `mind` 门面导出**：她到现在为止觉得自己
//!   是什么样，带 value + confidence + evidence + updated_at，会被新证据修正）。
//!
//! # 置信度：`value + confidence + evidence + updated_at`
//!
//! 系统里不许只有 `true / false`，但也不许到处是一个没有出处的分数。凡是"她有多信"
//! 这件事，四个要素必须同时在场：**信什么**（各领域自己的类型）、**有多信**（一个
//! `0..=1` 的数）、**凭什么信**（[`EvidenceSource`] 五类来源 + 可靠度 + 条数）、
//! **什么时候变成这样**（[`ConfidenceRevision::at`]）。
//!
//! 共用的只有证据词汇与修订规则（[`confidence`] 模块），**容器各归各的领域**：
//! `WorldProposition`（该域已删除，见文件顶部历史归档横幅） 装命题、[`RelationState`] 装五个维度、
//! [`executive::Expectation`] 装一个待兑现的模式、[`CalibrationLedger`]
//! 装一个作用域的历史命中率。不搞 `Belief<T>`——那只会让每个字段都要解释一遍
//! "它在这个泛型里算什么"。
//!
//! 每一步修订都留下痕迹：旧值 → 证据 → 误差 → 新值（[`ConfidenceRevision::describe`]）。

//! 所有"她多容易开口、多容易淡下去"的数字集中在 [`CognitiveParameters`] 里，
//! 各自有名字与口径；不在别处散落 `score += 0.17`。

pub mod action;
pub mod asset;
pub mod behavioral;
pub mod blind_eval;
pub mod calibration;
pub mod confidence;
pub mod conversation;
pub mod executive;
pub mod expression;
pub mod expression_drive;
pub mod identity;
pub mod impulse;
pub mod memory;
pub mod memory_trace;
pub mod mind;
pub mod model;
pub mod motivation;
pub mod neuro_advisor;
pub mod perception;
pub mod platform;
pub mod pre_decision;
pub mod prediction;
pub mod proactive;
pub mod quiet_speak;
pub mod replay;
pub mod runtime;
pub mod state;
pub mod task_entry;
pub mod thought;
pub mod verifier;
pub mod world_model;

pub use world_model::*;

pub use crate::action::types::{
    ActAction, ActionClass, ActionId, ActionMetadata, ActionScope, ActionValidationError,
    HostMedium, MAX_ACTION_IDEMPOTENCY_KEY_BYTES, MAX_ACTION_IDEMPOTENCY_KEY_CHARS,
    MAX_TOOL_INPUT_BYTES, MAX_TOOL_INPUT_CHARS, MAX_TOOL_NAME_BYTES, MAX_TOOL_NAME_CHARS, PortCall,
    ProposedAction, SpeakAction, SpeakMedium, SpeakTarget, event_action_idempotency_key,
};
pub use crate::executive::arbiter::{
    Access, ActOutcome, ActPortFuture, ActionArbiter, ActionArbiterConfig, ActionCapability,
    ActionDescriptor, ActionOutcome, ActionPort, ActionPortError, ActionReceipt, ActionRejection,
    ActionResult, AuthorizationPolicy, EffectScope, EnvironmentCapabilities, ExecutionTimer,
    ExpressionOutcome, ExpressionPortFuture, MAX_RATE_LIMIT_WINDOW_ENTRIES,
    MAX_TRACKED_ACTION_KEYS, MAX_TRACKED_ACTION_SCOPES, PortAnswer, RateLimit, Reach, StaleReason,
    ToolCall, ToolCallError, ToolParameter, ToolParameterKind,
};
pub use crate::perception::attention::{
    AttentionDisposition, AttentionReason, AttentionResult, AttentionSystem,
};
pub use calibration::{
    CalibrationError, CalibrationLedger, CalibrationOutcome, CalibrationScope, CalibrationSource,
    CalibrationTuning, ConfidenceRecord, MAX_CALIBRATION_KEY_CHARS, MAX_CALIBRATION_RECORDS,
    SelfAssessment, WorldConfidence,
};

pub use crate::action::delivery::{
    DeliveryResolutionError, DeliveryResolver, DeliveryResolverFuture, DeliveryRoute,
};
pub use crate::action::intent::{CognitiveIntent, IntentValidationError, ToolNotificationPolicy};
pub use crate::executive::plan::{
    AffectInfluence, AffectState, AffectTransition, AffectTuning, AffectTuningError,
    ConversationTurnDirective, DecisionDisposition, DecisionPlan, InteractionCueValidationError,
    InteractionCues, InteractionStateEvolution, MAX_PLAN_EXPECTATION_WINDOW_SECS,
    MAX_PLAN_EXPECTATIONS, MAX_PLAN_GOAL_BYTES, MAX_PLAN_GOAL_CHARS, MAX_PLANNER_GOALS,
    MAX_PLANNER_INTENTS, MAX_PLANNER_MEMORIES, MAX_PLANNER_OPEN_LOOPS, MAX_PLANNER_STATE_UPDATES,
    MAX_PLANNER_TOPIC_BYTES, MAX_PLANNER_TOPIC_CHARS, MIN_PLAN_EXPECTATION_WINDOW_SECS,
    MINIMUM_DRIFT, PersonStateRead, PlanExpectation, PlanGoal, Planner, PlannerError, PlannerInput,
    PlannerInputValidationError, PlannerOutput, PlannerOutputValidationError, PlannerStateSnapshot,
    PredictionMissTuning, RelationConfidence, RelationConfidenceTuning, RelationNudge,
    RelationPull, RelationState, StateUpdateProposal, StructuralMessageSignals,
    UnsettledPressureTuning, adjust_relation_tension, apply_interaction_cues, apply_relation_nudge,
    apply_relation_nudge_damped, drift_affect_state, drift_affect_state_with, drift_relation_state,
    evolve_interaction_state, exponential_retention, relation_evidence_nudge, relation_half_lives,
    structural_message_signals,
};
pub use crate::motivation::goal::{
    Goal, GoalDraft, GoalKind, GoalState, GoalValidationError, MAX_GOAL_DETAILS_BYTES,
    MAX_GOAL_DETAILS_CHARS, MAX_GOAL_TITLE_BYTES, MAX_GOAL_TITLE_CHARS,
};
pub use crate::motivation::open_loop::{
    DeferOutcome, MAX_OPEN_LOOP_ACTIVATIONS, MAX_OPEN_LOOP_DEDUPE_KEY_BYTES,
    MAX_OPEN_LOOP_SALIENCE, MAX_OPEN_LOOP_SUMMARY_BYTES, MAX_OPEN_LOOP_SUMMARY_CHARS, OpenLoop,
    OpenLoopActivation, OpenLoopDraft, OpenLoopKind, OpenLoopLifecycle, OpenLoopStatus,
    OpenLoopTuning, OpenLoopTuningError, OpenLoopValidationError, activate_open_loops,
    open_loop_draft_for_goal, world_loop_draft,
};
pub use crate::perception::event::{
    ActionFailedEvent, ActionRejectedEvent, ActionSucceededEvent, Attachment, AttachmentKind,
    AutonomousConversationTickEvent, EventPriority, EventScope, EventType, EventValidationError,
    GoalCompletedEvent, GoalUpdatedEvent, HostDeclaredEvent, HostForm,
    InteractionCuesObservedEvent, MAX_HOST_EVENT_KIND_BYTES, MAX_HOST_EVENT_SUMMARY_BYTES,
    MAX_HOST_EVENT_SUMMARY_CHARS, MAX_HOST_FORM_DETAIL_CHARS, MAX_HOST_FORM_NAME_CHARS,
    MAX_MESSAGE_ATTACHMENTS, MAX_MESSAGE_CONTENT_BYTES, MAX_MESSAGE_CONTENT_CHARS,
    MAX_TOOL_ERROR_DETAIL_BYTES, MAX_TOOL_ERROR_DETAIL_CHARS, MAX_TOOL_RESULT_BYTES,
    MAX_TOOL_RESULT_CHARS, Message, MessageCollisionDetectedEvent, MessageContent,
    MessageInterpretedEvent, MessageReceivedEvent, MessageSentEvent, MessageValidationError,
    ProspectiveMemoryEvent, REQUESTED_MESSAGE_COUNT_RANGE, ReminderDueEvent, ToolCompletedEvent,
    ToolFailedEvent, TraceContext, WorldEvent, WorldEventKind,
};
pub use crate::perception::interpretation::{
    INTERPRETATION_CONFIDENCE_SCALE, InterpretationEvidence, InterpretationTarget,
    InterpretationValidationError, InterpretedMessage, SpeechAct,
};
pub use crate::platform::channel::{ChannelAdapter, CoreHost, services_with_model};
pub use crate::platform::driver::{
    AutonomousTurnDisposition, CognitiveTurnObserver, InitiativeTurnOutcome, TurnHook, TurnOutcome,
    TurnReport, drain, drain_observed, run, run_bounded, run_observed, run_observed_bounded,
};
pub use crate::platform::ports::{
    AffectStore, AffectStoreError, AffectStoreFuture, CalibrationStore, CalibrationStoreError,
    CalibrationStoreFuture, Clock, ConversationMemberStore, ConversationMemberStoreError,
    ConversationMemberStoreFuture, CoreServices, DEFAULT_OPEN_LOOP_CLAIM_LEASE, GoalStore,
    GoalStoreError, GoalStoreFuture, IdentityStore, IdentityStoreError, IdentityStoreFuture,
    MemoryStore, MemoryStoreError, MemoryStoreFuture, OpenLoopStore, OpenLoopStoreError,
    OpenLoopStoreFuture, RelationStore, RelationStoreError, RelationStoreFuture, SystemClock,
};
pub use crate::pre_decision::{
    PreDecisionFeatures, ScopeActivityTracker, commit_scope_activity, compute_pre_decision_features,
};
pub use crate::replay::{
    DETERMINISTIC_PROPENSITY, REPLAY_POLICY_VERSION, ReplayAction, TurnReplay,
};
pub use crate::state::cognitive::{
    AttentionState, CognitiveLoad, CognitiveState, MAX_STATE_CHANGES,
    MAX_TRANSITION_DESCRIBE_CHARS, PersonStateBase, PersonStateProposal, PurgeOutcome, StateCause,
    StateChange, StateInput, StateTransition, StateTransitionError, TaskChangeKind, TaskUpdate,
    transition,
};
pub use crate::state::tick::{
    ActivityState, TickBudget, TickError, TickKind, TickReport, TickScheduler, TickSpend,
    TickTuning, may_derive_thought,
};
pub use crate::state::transition::{
    ApplyOutcome, StateReducer, StateUpdateFailure, StateUpdateViolation, StateWriteScope,
    TurnWrites,
};
pub use crate::state::working::{
    CompactEvent, ConversationSnapshot, MAX_HOST_HISTORY_LINE_CHARS, MAX_HOST_HISTORY_LINES,
    StateUpdate, WorkingState, WorkingStateConfig, WorkingStateConfigError, WorkingStateError,
};
pub use crate::state::working_memory::{
    MAX_WORKING_ARGUMENT_CHARS, MAX_WORKING_ENTRIES, MAX_WORKING_EXPECTATION_CHARS,
    MAX_WORKING_FAILURE_CHARS, MAX_WORKING_RESULT_CHARS, MAX_WORKING_TOOL_NAME_CHARS,
    PlannerWorkingMemory, WorkingAttempt, WorkingAttemptOutcome, WorkingEntry, WorkingEntryPayload,
    WorkingObservation, WorkingObservationOutcome, attempt_from_intent, describe_expectation,
    observation_outcome,
};
pub use behavioral::{
    BehavioralError, BehavioralIndex, BehavioralItem, BehavioralKind, BehavioralSource,
    BehavioralStatus, BehavioralView, EPISODE_PROTECTED_SALIENCE, EpisodeBrief, EpisodeScaleParams,
    FeelingBrief, FeelingKind, FeelingScaleParams, LiftedReason, MAX_BEHAVIORAL_INDEX,
    MAX_EPISODE_FOLLOWUPS_DUE, MAX_EPISODES_PER_TARGET, MAX_FEELINGS_PER_TARGET, MAX_FOLLOWUPS_DUE,
    MAX_OPEN_THREAD_FOLLOWUPS_DUE, MAX_PLANNER_EPISODES, MAX_PLANNER_FEELINGS,
    MAX_PLANNER_OPEN_THREADS, MAX_PLANNER_OWN_PROMISES, OpenThreadBrief, OwnPromiseBrief,
    QuietReason, QuietScopeKind, combine_interjection_scales, episode_burst_ready,
    feeling_hard_gates_block, feeling_proactive_scale, feeling_scale_reason, feeling_speak_scale,
    modulate_gated_percent, relative_time_zh, valid_open_thread_key,
};
pub use confidence::{
    ConfidenceError, ConfidenceEvidence, ConfidenceRevision, ConfidenceTrail, ConfidenceTuning,
    EvidenceSource, MAX_CONFIDENCE_HISTORY, step_push,
};
pub use conversation::{
    AutonomyPolicy, ConversationLifecycle, ConversationLifecycleError, ConversationPhase,
    MAX_LIFECYCLE_PARTICIPANTS,
};
pub use executive::{
    DecisionActionKind, DecisionRecord, DecisionRecordId, DecisionRecordPersistence,
    DecisionRecordRetention, DecisionRecordSnapshot, ExecutiveController,
    ExecutivePersistenceError, ExecutivePolicy, ExecutivePolicyError, ExecutiveReasonTag,
    ExecutiveRuntime, ExecutiveScope, ExecutiveSnapshot, ExecutiveStore, ExecutiveStoreFuture,
    Expectation, ExpectationId, ExpectationObservation, ExpectationSnapshot, ExpectationStatus,
    ExpectationStore, ExpectationSubject, ExpressionPolicy, ExpressionRequest, ExpressionVerdict,
    ExpressionVetoReason, MAX_REASON_TAGS, MAX_SNAPSHOT_ITEMS, OutgoingSource, ResolvedExpectation,
    SnapshotExpectation,
};
pub use expression::{
    CognitiveParameters, ExpressionAssessment, ExpressionAuthority, ExpressionBrief,
    ExpressionConfigError, ExpressionDecision, ExpressionDrive, ExpressionImpulse, ExpressionInput,
    ExpressionMotive, ExpressionProposal, ExpressionReasonTag, ExpressionRiskWeights,
    ExpressionSilence, ExpressionSilenceReason, ExpressionSource, ExpressionSystem, ExpressionTone,
    ExpressionWait, ExpressionWaitReason, ExpressionWeights, ImpulseDisposition, InitiativeSignals,
    MAX_BRIEF_LINE_CHARS, MAX_BRIEF_MUST_ADDRESS, PersonalityFactors, RelevanceTable,
    expression_authority, is_addressed_to_her,
};
pub use identity::{
    BehavioralItemId, ConversationId, ConversationKind, ConversationMember,
    ConversationMemberValidationError, EventId, ExternalConversation, ExternalIdentity,
    ExternalReferenceError, GoalId, MAX_CONVERSATION_MEMBER_ROLE_BYTES,
    MAX_CONVERSATION_MEMBER_ROLE_CHARS, MAX_EXTERNAL_ID_BYTES, MAX_PLATFORM_ID_BYTES, MemoryId,
    MessageId, OpenLoopId, Owner, PersonId, PlatformId,
};
pub use memory::{
    CONTEXT_DIRECT_TAG, CONTEXT_GROUP_TAG, DEFAULT_EVIDENCE_MIN, DEFAULT_EXCLUDE_OWN_OUTGOING_SECS,
    DEFAULT_FACT_FRESHNESS_HALF_LIFE_DAYS, DEFAULT_FRESHNESS_HALF_LIFE_DAYS,
    DEFAULT_RECALL_LEDGER_MAX_ROWS, DEFAULT_RECALL_LEDGER_TOP_N, DEFAULT_RETRIEVAL_WINDOW_TURNS,
    EncodingEvidence, EncodingStrength, EncodingTuning, EncodingTuningError, FACT_KEY_TAG_PREFIX,
    FormedRetrievalQuery, LEGACY_RETRIEVAL_POLICY, MAX_MEMORY_CONTENT_BYTES,
    MAX_MEMORY_CONTENT_CHARS, MAX_MEMORY_IMPORTANCE, MAX_MEMORY_QUERY_BYTES,
    MAX_MEMORY_REQUEST_CONTENT_CHARS, MAX_MEMORY_SUBJECT_BYTES, MAX_MEMORY_TAG_BYTES,
    MAX_MEMORY_TAGS, MAX_PERSON_PROFILE_FACTS, MAX_PERSON_PROFILE_LINE_CHARS,
    MEMORY_PROTECTED_IMPORTANCE, Memory, MemoryDraft, MemoryKind, MemoryQuery, MemoryRequest,
    MemoryRequestError, MemoryScope, MemoryScopeKind, MemoryValidationError,
    NOTED_DURING_TAG_PREFIX, OWN_OUTGOING_TAG, RetrievalDecision, RetrievalEvalScores,
    RetrievalPolicy, RetrievalQueryParts, SEMANTIC_RETRIEVAL_POLICY, SPEAKER_TAG_PREFIX,
    ScoredMemory, UNKNOWN_CONTEXT_LABEL, UNLABELED_SPEAKER, apply_injection_budget,
    attributed_turn_text, context_tag_for_memory_scope, conversation_context_from_tags,
    conversation_context_tag, discovery_terms, eval_selection, form_retrieval_query,
    format_memory_for_recall, is_recent_own_outgoing, latest_by_fact_key, ledger_records_for_eval,
    legacy_select_memories, noted_during_tag, profile_lines, query_information,
    query_is_uninformative, remember_standing_requirement, retain_memories_for_turn,
    select_memories, speaker_from_tags, speaker_tag, world_fact_draft,
};
pub use memory_trace::{
    ConsolidationEvidence, ConsolidationGroup, ConsolidationRejection, ConsolidationSource,
    MAX_CONSOLIDATION_CONTENT_CHARS, MAX_CONSOLIDATION_EVIDENCE, MAX_CONSOLIDATIONS_PER_BEAT,
    MAX_MEMORY_TRACE_KEY_CHARS, MAX_MEMORY_TRACE_LIST, MAX_MEMORY_TRACE_SUMMARY_CHARS,
    MAX_REINFORCEMENT_GAIN, MemoryConsolidation, MemoryTrace, MemoryTraceStore, TraceAbsorption,
    TraceError, TraceObservation, TraceSettlement, TraceTuning, TraceTuningError, absorb,
    consolidated_draft, consolidation_allows_narrative, decayed_strength,
    fallback_consolidation_content, plan_consolidations, promoted_draft, reinforced_strength,
    reinforcement_gain, resolve_consolidation_content, settle, source_traces, trace_key,
    validate_consolidated_content,
};
pub use mind::*;
pub use model::*;
pub use neuro_advisor::{TurnAdvice, TurnDecisionAdvisor};
pub use prediction::{
    ExpectationLedger, ExpectationOutcome, ExpectationTuning, ExpectationTuningError,
    ObservedReality, PredictionCorrelation, PredictionDomain, PredictionError,
    ToolExpectationEvidence, tool_expectation_evidence,
};
pub use proactive::{
    CheckInTuning, MotiveCriterion, ProactiveCandidate, ProactiveContext, ProactiveMotive,
    ProactiveTuning, ProactiveValidationError, ProspectiveSignal, validate_speak_medium,
};
pub use quiet_speak::{QUIET_COMMITMENT_REASON, QuietConsult, QuietSpeakGate};
pub use runtime::{
    ACTION_DISPATCH_TIMEOUT, Admission, CognitiveRuntime, DataErasureError,
    MAX_BLOCKED_DATA_ERASURE_CONVERSATIONS, MAX_BLOCKED_DATA_ERASURE_PEOPLE,
    MAX_DATA_ERASURE_CONVERSATIONS, MAX_TASK_ROUNDS, MAX_TASK_TOOL_ACTIONS,
    MAX_TOOL_ACTIONS_PER_TRACE, MIN_UNFINISHED_TASKS_FOR_LIMITATION, PlannedProcessingOutcome,
    ProcessingOutcome, RuntimeConfig, RuntimeConfigError, RuntimeIngress, RuntimeObservation,
    RuntimeStage, RuntimeStageTrace, SelfEfficacyEvidence, SubmitError, TaskBudget, WakeReason,
    WakeRequest, planned_action_idempotency_key,
};
pub use thought::{
    MAX_THOUGHT_SUBJECT_CHARS, MAX_THOUGHTS, ThinkInput, Thought, ThoughtError, ThoughtSet,
    ThoughtSource, ThoughtTuning, escalate_attention_from_thoughts, expression_pressure,
    expression_pressure_of, think, thoughts_pressure,
};
