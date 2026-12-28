// SPDX-License-Identifier: GPL-3.0-only
//! WP-F / WP-G 连续感知行动环（Continuous Perception-Action Loop）与三层决策架构。
//!
//! 将芸汐从“一问一答的回合制聊天机器人”升级为“活在连续时间流里、既省 token 又低延迟的女孩”：
//! - 跨空间统一的全局自我状态（作息与精力、情绪惯性、今日经历流、全局注意力焦点、内心便签）；
//! - Layer 0 反射与硬规则（仅三类反射 + 事件去重 + 代次围栏 + 特权与配额硬校验，永远先跑不可覆盖）；
//! - Layer 1 基底节习惯网（未读窗口聚合特征 + 6 维离散动作分布 + 自信度/熟悉度 + 4 条仲裁规则与 5%–10% 随机复评）；
//! - Layer 2 前额叶深思（真正先查后说微循环 + 过时思考作废围栏 + 极简固定六段情境卡）；
//! - 跨重启状态快照与只读影子对拍器。

pub mod action;
pub mod attention_core;
pub mod autobiographical_life_net;
pub mod cerebellar_timing_net;
pub mod circadian_ode_net;
pub mod conformal;
pub mod dopamine_critic;
pub mod global_workspace_net;
pub mod habit;
pub mod habit_net;
pub mod hopfield_memory;
mod inference_latency;
pub mod initiative_net;
pub mod jepa;
pub mod latency;
pub mod loop_engine;
pub mod memory_policy_net;
pub mod mood_inertia_acc_net;
pub mod multimodal_affect_net;
pub mod neural_expression;
pub mod neural_router;
pub mod online_opt;
pub mod open_action_jepa;
pub mod open_world_brain;
mod peer_dm;
pub mod prospective_net;
pub mod relational_schema_net;
pub mod replay_suite;
pub mod scheduler;
pub mod self_state;
pub mod semantic_embed;
pub mod sensorimotor_duplex_net;
pub mod shadow;
pub mod situation_card;
pub mod sleep_consolidation;
pub mod snapshot;
pub mod social_crowd;
pub mod social_perception_net;
pub mod theory_of_mind_net;
pub mod turn_completion_net;
pub mod working_memory_gate_net;
pub mod workspace_comparison;

pub use action::{
    CognitiveExecutor, CognitiveStep, DispatchOutcome, DispatchRejection, EvidenceItem,
    ExternalAction, HardConstraintConfig, HardConstraintDispatcher, InMemoryCognitiveExecutor,
    InternalAction, ReactKind, ThoughtProposal,
};
pub use attention_core::{
    ATTN_D_MODEL, CROWD_CROSS_ATTN_PARAM_COUNT, CrossAttentionRoutingOutput,
    CrowdCrossAttentionRouter, TRANSFORMER_BLOCK_PARAM_COUNT, TransformerBlockGrads,
    TransformerEncoderBlock, continuous_time_encoding, shared_crowd_cross_attention,
    sinusoidal_positional_encoding, sync_global_crowd_cross_attention,
};
pub use autobiographical_life_net::{
    AUTOBIO_LIFE_PARAM_COUNT, AutobiographicalEpisode, LIFE_ACT_CLASSES, LIFE_IN_DIM,
    LIFE_LATENT_DIM, LifeActivityKind, LifeTrainSample, LifeTransitionResult,
    NeuralAutobiographicalLifeNet, bootstrap_life_dataset, build_life_features,
};
pub use cerebellar_timing_net::{
    CEREBELLAR_HIDDEN, CEREBELLAR_IN_DIM, CEREBELLAR_OUT_DIM, CEREBELLAR_PARAM_COUNT,
    CerebellarTimingSampleOutput, CerebellarTimingTrainSample, NeuralCerebellarTimingNet,
    bootstrap_cerebellar_timing_dataset, build_cerebellar_timing_features,
};
pub use circadian_ode_net::{
    CIRCADIAN_ODE_PARAM_COUNT, CircadianDriveInput, CircadianReadout, CircadianTrainingSample,
    HOMEO_DRIVE_DIM, HOMEO_STATE_DIM, LivingStateVector, LocalWeatherSnapshot,
    NeuralCircadianHomeostasisNet, bootstrap_circadian_dataset,
};
pub use conformal::{
    AdaptiveConformalCalibrator, ConformalPredictionSet, ConformalStatus, DecisionPropensityRecord,
    ENSEMBLE_IN_DIM, ENSEMBLE_MEMBERS, ENSEMBLE_OUT_DIM, ENSEMBLE_PARAM_COUNT,
    EpistemicPredictorEnsemble, OpeEvaluationReport, PropensityLogBuffer,
};
pub use dopamine_critic::{
    AFFECT_DIM, AffectiveVector, CRITIC_H1, CRITIC_H2, CRITIC_IN_DIM, CRITIC_PARAM_COUNT,
    DopamineCriticNet, DopamineCriticWeights, DopamineEvaluation, DopamineExperience,
};
pub use global_workspace_net::{
    GLOBAL_WORKSPACE_PARAM_COUNT, GWT_NUM_REGIONS, GWT_OUT_DIM, GWT_REGION_IN_DIM,
    GWT_REGION_NAMES, GlobalWorkspaceBroadcast, GlobalWorkspaceInput, GlobalWorkspaceSample,
    NeuralGlobalWorkspaceTransformer, bootstrap_global_workspace_dataset,
};
pub use habit::{
    ArbitrationConfig, ArbitrationDecision, AuditSampler, CalibratedRuleHabit, ConsequenceLevel,
    DistillationConsent, DistillationFeedback, DistillationSource, EscalationReason,
    HABIT_ACTION_COUNT, HABIT_FEATURE_DIM, HabitAction, HabitAuditRecord, HabitAuditStats,
    HabitFeatures, HabitOutput, HabitPolicy, HabitTrustState, MAX_TURN_SEQ, ProceduralCacheConfig,
    ProceduralEntry, ProceduralKind, ProceduralMemoryCache, SelfDistillationBuffer,
    SelfDistillationSample, SpaceTrustRecord, TURN_TOKEN_DIM, arbitrate, arbitrate_with_conformal,
    arbitrate_with_trust,
};
pub use habit_net::{
    D_FF, D_HEAD, D_MODEL, EvalMetrics, HABIT_NET_PARAM_COUNT, HABIT_NET_SCHEMA_VERSION,
    HabitDistillTrainer, HabitNetError, HabitNetWeights, HabitRolloutMode, HabitTrainConfig,
    HabitTrainOutcome, HabitTrainingCliReport, HybridHabitPolicy, NUM_HEADS, NeuralHabitNet,
    PromotionGateConfig, PromotionVerdict, generate_habit_distillation_dataset,
    run_habit_training_pipeline, sinusoidal_pe, target_from_sample,
};
pub use hopfield_memory::{
    AssociativeTrainingPair, EpisodicActionKind, HOPFIELD_HIDDEN, HOPFIELD_IN_DIM, HOPFIELD_LATENT,
    HOPFIELD_PARAM_COUNT, HopfieldMemoryNet, HopfieldNetWeights, HopfieldRecallResult,
    MemoryRecallHit, MemoryRecallScope, MemoryTrace, MemoryWriteDecision,
    assess_memory_write_worthiness, combine_context_and_text, format_relative_time_zh,
    split_atomic_memory_clauses, text_to_semantic_16,
};
pub use initiative_net::{
    DMN_CROSS_ATTN_PARAM_COUNT, HAWKES_HEAD_PARAM_COUNT, INITIATIVE_HAWKES_H, INITIATIVE_HAWKES_IN,
    INITIATIVE_NET_PARAM_COUNT, INITIATIVE_SCHEMA_VERSION, INITIATIVE_SELF_AFFECT_DIM,
    InitiativeEvaluation, InitiativeEventKind, InitiativeGuardConfig, InitiativeTimelineEvent,
    InitiativeTrainingSample, MemorySparkCandidate, NeuralSpontaneousInitiativeNet,
    PendingOutreachTracker, RoomInitiativeState, bootstrap_initiative_dataset,
    encode_self_initiative_state, encode_spark_candidate, encode_timeline_tokens,
};
pub use jepa::{
    IntactJepaHabitPolicy, IntactJepaModel, IntactJepaReport, IntactJepaTrainConfig,
    IntactJepaTrainer, IntactJepaWeights, JEPA_ENC_HIDDEN, JEPA_INTENT_HIDDEN, JEPA_INTENT_IN,
    JEPA_LATENT_DIM, JEPA_PARAM_COUNT, JEPA_PRED_HIDDEN, JEPA_PRED_IN, JEPA_SCHEMA_VERSION,
    JepaError, SocialCounterfactual, WorldTransition, add_sigreg_grads,
    generate_jarvis_world_transitions, generate_social_crowd_transitions, jarvis_anomaly_spike_obs,
    jarvis_healthy_goal_obs, run_intact_jepa_benchmark, sigreg_isotropic_loss,
    social_awkward_risk_obs, social_warm_goal_obs, train_social_crowd_jepa,
};
pub use loop_engine::{
    AsyncMultiStepThinker, ContinuousAgent, ContinuousConfig, DecisionLayer, LoopMetrics,
    LoopTraceEntry, MultiStepThinker, PendingAuditContext, PreparedThought, ScriptedThinker,
    Thinker,
};
pub use memory_policy_net::{
    MEMORY_POLICY_PARAM_COUNT, MP_ACTION_SLOTS, MP_D_MODEL, MP_MEM_IN, MP_QUERY_IN,
    MemoryPolicyGrads, MemoryPolicyModulation, MemoryPolicySample, NeuralMemoryPolicyModulator,
    bootstrap_memory_policy_dataset, build_policy_query_16, encode_policy_memory_token,
    rel_traits_from_profile,
};
pub use mood_inertia_acc_net::{
    ACC_IN_DIM, ACC_OUT_DIM, AccConflictReadout, AccTrainSample, INERTIA_IN_DIM, INERTIA_OUT_DIM,
    InertiaTrainSample, MOOD_INERTIA_ACC_PARAM_COUNT, NeuralMoodInertiaAccNet, RoomMoodInertia,
    bootstrap_mood_acc_datasets, build_acc_conflict_features, build_inertia_features,
};
pub use multimodal_affect_net::{
    AcousticProsodyFeatures, MM_AUD_IN_DIM, MM_TEXT_IN_DIM, MM_VIS_IN_DIM,
    MULTIMODAL_AFFECT_PARAM_COUNT, MultimodalAffectOutput, MultimodalAffectSample,
    NeuralMultimodalAffectFusionNet, VisionAffectFeatures, bootstrap_multimodal_affect_dataset,
    encode_multimodal_text_20,
};
pub use neural_expression::{
    DpoPairRecord, EXPRESSION_TOTAL_PARAMS, ExpressionGateResult, IdentityProbeKind,
    KtoSampleRecord, NATURALNESS_IN_DIM, NATURALNESS_PARAM_COUNT, NeuralNaturalnessCritic,
    NeuralProsodyNet, PROSODY_IN_DIM, PROSODY_PARAM_COUNT, PreferenceDistillBuffer,
    PreferenceTraceRecord, ProsodyControl, classify_identity_probe, detects_ai_self_disclosure,
    extract_expression_features, is_hollow_after_stage_strip, soft_identity_deflection,
    strip_llm_control_tokens, strip_markdown_scaffolding, strip_roleplay_stage_directions,
};
pub use neural_router::{
    ActorAttentionWeight, BI_ENCODER_PARAM_COUNT, BiEncoderDistillSample, BiEncoderRouterWeights,
    BiEncoderToolRouter, NeuralToolRouter, OpenToolDescriptor, OpenToolRoutePrediction,
    OpenToolRouteScore, ROUTER_CLASSES, ROUTER_IN_DIM, ROUTER_PARAM_COUNT, RouterDistillSample,
    SET_ATTN_PARAM_COUNT, SET_D_MODEL, SIGNAL_FEAT_DIM, SetAttentionEncoder, SetAttentionOutput,
    SetAttentionWeights, ToolRouteClass, ToolRoutePrediction, ToolRouterWeights,
    bootstrap_router_dataset,
};
pub use online_opt::{
    NeuronPlasticityTracker, PromotionTestResult, RedoStats, ScheduleFreeAdamW, greedy_model_soup,
    statistical_promotion_test,
};
pub use open_action_jepa::{
    OPEN_JEPA_PARAM_COUNT, OPEN_JEPA_SCHEMA_VERSION, OPEN_PRED_IN, OpenActionJepaModel,
    OpenActionJepaReport, OpenActionJepaTrainer, OpenActionJepaWeights, OpenActionTrainConfig,
    OpenActionTransition, generate_open_action_transitions, train_default_open_action_jepa,
};
pub use open_world_brain::{
    BrainStatusSummary, EnvironmentMemory, EnvironmentStatus, INTENT_HEAD_IN,
    INTENT_HEAD_PARAM_COUNT, NeuralIntentProfileHead, OnlineAdaptationOutcome, OpenWorldBrain,
    ProjectedObservation, UniversalInteractionProjector, encode_intent_features,
};
pub use prospective_net::{
    NeuralProspectiveIntentNet, PROSPECTIVE_NET_PARAM_COUNT, PROSPECTIVE_SCHEMA_VERSION,
    ProspectivePrediction, ProspectiveSlot, ProspectiveTrainingSample,
    bootstrap_prospective_dataset, extract_prospective_aux,
};
pub use relational_schema_net::{
    NeuralRelationalSchemaNet, RELATIONAL_SCHEMA_PARAM_COUNT, RelationalSchemaProfile,
    RelationalSchemaSample, RoomInteractionStats, bootstrap_relational_schema_dataset,
    encode_room_stats_8, encode_trace_for_schema,
};
pub use replay_suite::{BenchmarkReport, ScenarioResult, run_human_likeness_benchmark};
pub use scheduler::{
    GlanceGate, GlanceVerdict, PerceptionEvent, ReflexKind, SchedulerConfig, SemanticRuleGlance,
    SpaceRuntimeState, TriggerReason,
};
pub use self_state::{
    AttentionFocus, EpisodeItem, GlobalSelfState, MoodInertia, MoodKind, SelfEvent, WorkingNote,
};
pub use semantic_embed::{
    EmbedDtype, SemanticEmbedError, SemanticEngineStatus, StaticModelEmbedder,
    bm25_like_bigram_overlap, cosine_slice, countsketch_16, encode_semantic_16,
    encode_semantic_tokens_16, global_embedder, hybrid_semantic_similarity,
    install_global_embedder, semantic_engine_status, try_load_global_embedder,
};
pub use sensorimotor_duplex_net::{
    NeuralFullDuplexSensorimotorNet, SENSORIMOTOR_PARAM_COUNT, SM_IN_DIM, SM_OUT_DIM,
    SensorimotorReflexOutput, SensorimotorTelemetry, SensorimotorTrainSample,
    bootstrap_sensorimotor_dataset, build_sensorimotor_features,
};
pub use shadow::{ShadowComparisonReport, ShadowRunner, run_default_shadow_comparison};
pub use situation_card::{CardInput, MemoryBlurb, SituationCard, render_situation_card};
pub use sleep_consolidation::{
    ModuleConsolidationStatus, NEURAL_SUITE_PARAM_COUNT, NeuralBrainSuite, NeuralSuiteStatus,
    SleepConsolidationReport,
};
pub use snapshot::{AgentSnapshot, SNAPSHOT_SCHEMA_VERSION, SnapshotError};
pub use social_crowd::{
    ATMO_HEAD_PARAM_COUNT, ActiveThread, AtmosphereNeuralScores, CrowdAddressClass,
    CrowdAtmosphere, CrowdMessage, InnerThoughtCandidate, NeuralAtmosphereHead,
    SocialCrowdAnalyzer, extract_text_structural_features, is_low_value_filler_text,
    is_third_party_mention_text, shared_atmosphere_head,
};
pub use social_perception_net::{
    ADDR_INTENT_PARAM_COUNT, DenseBinaryMlp, NeuralSocialCortex, SAFETY_OOC_PARAM_COUNT,
    SOCIAL_CORTEX_PARAM_COUNT, SOCIAL_CORTEX_SCHEMA_VERSION, SOCIAL_SIG_PARAM_COUNT,
    SafetyOocScores, SocialSignalSample, SocialSignalScores, cosine_sim_16,
    extract_address_intent_features, extract_safety_ooc_features, extract_social_signal_features,
    shared_social_cortex, sync_global_social_cortex,
};
pub use theory_of_mind_net::{
    MentalStateBelief, NeuralTheoryOfMindNet, RoomMentalState, TOM_CTX_DIM, TOM_NET_PARAM_COUNT,
    TOM_OUT_DIM, TOM_TURN_IN_DIM, TomTrainSample, TomTurnObservation, bootstrap_tom_dataset,
    build_tom_context_features, build_tom_turn_features,
};
pub use turn_completion_net::{
    NeuralTurnCompletionNet, SpeakerRhythmProfile, TURN_EOU_IN_DIM, TURN_EOU_PARAM_COUNT,
    TURN_EOU_SCHEMA_VERSION, TurnCompletionPrediction, TurnCompletionSample,
    encode_burst_sequence_tokens, extract_turn_eou_features,
};
pub use working_memory_gate_net::{
    MemoryClarityTier, NeuralWorkingMemoryGateNet, WM_GATE_IN_DIM, WM_GATE_OUT_DIM,
    WM_GATE_PARAM_COUNT, WmGateTrainSample, WorkingMemoryGateDecision, bootstrap_wm_gate_dataset,
    build_wm_gate_features,
};
