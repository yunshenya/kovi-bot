// SPDX-License-Identifier: GPL-3.0-only
//! 神经大脑套件（NeuralBrainSuite）与后台“睡眠巩固”联合演化引擎（WP-N ④）。
//!
//! 脑科学对齐：
//! - **海马体-新皮层睡眠重放（Hippocampal-Neocortical Sleep Consolidation）**：
//!   在低负载空闲期或手动触发时，统一使用白天积累的真实经历、多巴胺回报、工具自蒸馏样本和 JEPA 转移，
//!   在后台离线克隆候选权重做联合巩固微调；
//! - 按授权回放只在独立副本上训练。训练指标用于候选对照，不能替代冻结后的独立验收。

use super::habit::DistillationConsent;
use serde::{Deserialize, Serialize};
use std::time::Instant;

use super::attention_core::{CROWD_CROSS_ATTN_PARAM_COUNT, CrowdCrossAttentionRouter};
use super::autobiographical_life_net::{
    AUTOBIO_LIFE_PARAM_COUNT, LifeActivityKind, NeuralAutobiographicalLifeNet,
    bootstrap_life_dataset,
};
use super::cerebellar_timing_net::{
    CEREBELLAR_PARAM_COUNT, NeuralCerebellarTimingNet, bootstrap_cerebellar_timing_dataset,
};
use super::circadian_ode_net::{
    CIRCADIAN_ODE_PARAM_COUNT, CircadianReadout, LivingStateVector, LocalWeatherSnapshot,
    NeuralCircadianHomeostasisNet,
};
use super::conformal::{
    AdaptiveConformalCalibrator, ConformalStatus, ENSEMBLE_PARAM_COUNT, EpistemicPredictorEnsemble,
    PropensityLogBuffer,
};
use super::dopamine_critic::{CRITIC_PARAM_COUNT, DopamineCriticNet};
use super::global_workspace_net::{
    GLOBAL_WORKSPACE_PARAM_COUNT, GlobalWorkspaceBroadcast, NeuralGlobalWorkspaceTransformer,
    bootstrap_global_workspace_dataset,
};
use super::hopfield_memory::{HOPFIELD_PARAM_COUNT, HopfieldMemoryNet};
use super::initiative_net::{INITIATIVE_NET_PARAM_COUNT, NeuralSpontaneousInitiativeNet};
use super::memory_policy_net::{MEMORY_POLICY_PARAM_COUNT, NeuralMemoryPolicyModulator};
use super::mood_inertia_acc_net::{
    AccConflictReadout, MOOD_INERTIA_ACC_PARAM_COUNT, NeuralMoodInertiaAccNet,
    bootstrap_mood_acc_datasets,
};
use super::multimodal_affect_net::{
    MULTIMODAL_AFFECT_PARAM_COUNT, MultimodalAffectOutput, NeuralMultimodalAffectFusionNet,
};
use super::neural_expression::{
    EXPRESSION_TOTAL_PARAMS, NATURALNESS_IN_DIM, NeuralNaturalnessCritic, NeuralProsodyNet,
    PreferenceDistillBuffer, extract_expression_features,
};
use super::neural_router::{
    BI_ENCODER_PARAM_COUNT, BiEncoderToolRouter, NeuralToolRouter, ROUTER_PARAM_COUNT,
    SET_ATTN_PARAM_COUNT, SetAttentionEncoder, bootstrap_router_dataset,
};
use super::online_opt::statistical_promotion_test;
use super::open_world_brain::{INTENT_HEAD_PARAM_COUNT, OnlineAdaptationOutcome, OpenWorldBrain};
use super::prospective_net::{NeuralProspectiveIntentNet, PROSPECTIVE_NET_PARAM_COUNT};
use super::relational_schema_net::{NeuralRelationalSchemaNet, RELATIONAL_SCHEMA_PARAM_COUNT};
use super::semantic_embed::{SemanticEngineStatus, semantic_engine_status};
use super::sensorimotor_duplex_net::{
    NeuralFullDuplexSensorimotorNet, SENSORIMOTOR_PARAM_COUNT, SensorimotorReflexOutput,
    bootstrap_sensorimotor_dataset,
};
use super::social_perception_net::{NeuralSocialCortex, SOCIAL_CORTEX_PARAM_COUNT};
use super::theory_of_mind_net::{
    NeuralTheoryOfMindNet, TOM_NET_PARAM_COUNT, bootstrap_tom_dataset,
};
use super::turn_completion_net::{NeuralTurnCompletionNet, TURN_EOU_PARAM_COUNT};
use super::working_memory_gate_net::{
    NeuralWorkingMemoryGateNet, WM_GATE_PARAM_COUNT, bootstrap_wm_gate_dataset,
};

pub const NEURAL_SUITE_PARAM_COUNT: usize = HOPFIELD_PARAM_COUNT
    + CRITIC_PARAM_COUNT
    + SET_ATTN_PARAM_COUNT
    + ROUTER_PARAM_COUNT
    + BI_ENCODER_PARAM_COUNT
    + EXPRESSION_TOTAL_PARAMS
    + ENSEMBLE_PARAM_COUNT
    + TURN_EOU_PARAM_COUNT
    + SOCIAL_CORTEX_PARAM_COUNT
    + CROWD_CROSS_ATTN_PARAM_COUNT
    + INITIATIVE_NET_PARAM_COUNT
    + PROSPECTIVE_NET_PARAM_COUNT
    + CIRCADIAN_ODE_PARAM_COUNT
    + MULTIMODAL_AFFECT_PARAM_COUNT
    + RELATIONAL_SCHEMA_PARAM_COUNT
    + MEMORY_POLICY_PARAM_COUNT
    + CEREBELLAR_PARAM_COUNT
    + TOM_NET_PARAM_COUNT
    + MOOD_INERTIA_ACC_PARAM_COUNT
    + AUTOBIO_LIFE_PARAM_COUNT
    + WM_GATE_PARAM_COUNT
    + SENSORIMOTOR_PARAM_COUNT
    + GLOBAL_WORKSPACE_PARAM_COUNT;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModuleConsolidationStatus {
    pub module: String,
    pub samples_used: usize,
    pub metric_before: f64,
    pub metric_after: f64,
    pub promoted: bool,
    #[serde(default)]
    pub replay_improved: bool,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SleepConsolidationReport {
    pub cycle_index: u64,
    pub at_ms: i64,
    pub duration_ms: u64,
    pub modules: Vec<ModuleConsolidationStatus>,
    pub open_brain_adapted: Option<OnlineAdaptationOutcome>,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NeuralSuiteStatus {
    pub total_suite_params: usize,
    pub hopfield_params: usize,
    pub hopfield_version: u64,
    pub hopfield_memories: usize,
    pub hopfield_recalls: u64,
    pub critic_params: usize,
    pub critic_version: u64,
    pub critic_value: f64,
    pub critic_td_error: f64,
    pub critic_curiosity: f64,
    pub critic_affect: super::dopamine_critic::AffectiveVector,
    pub critic_experiences: usize,
    pub set_attention_params: usize,
    pub router_params: usize,
    pub router_version: u64,
    pub router_predictions: u64,
    pub router_prefetches: u64,
    pub router_distill_samples: usize,
    pub bi_router_params: usize,
    pub bi_router_version: u64,
    pub bi_router_routes: u64,
    pub bi_router_prefetches: u64,
    pub intent_head_params: usize,
    pub prosody_params: usize,
    pub naturalness_params: usize,
    pub dpo_records_count: usize,
    pub epistemic_ensemble_params: usize,
    pub turn_eou_params: usize,
    pub turn_eou_version: u64,
    pub turn_eou_predictions: u64,
    pub turn_eou_online_updates: u64,
    pub token_transformer_params: usize,
    pub social_signal_params: usize,
    pub address_intent_params: usize,
    pub safety_ooc_params: usize,
    pub crowd_cross_attn_params: usize,
    pub initiative_net_params: usize,
    pub initiative_net_version: u64,
    pub initiative_evaluations: u64,
    pub initiative_initiations: u64,
    pub initiative_online_updates: u64,
    pub prospective_net_params: usize,
    pub prospective_net_version: u64,
    pub prospective_active_slots: usize,
    pub prospective_tracked_total: u64,
    pub circadian_ode_params: usize,
    pub circadian_ode_version: u64,
    pub circadian_living_state: LivingStateVector,
    pub circadian_last_readout: Option<CircadianReadout>,
    pub circadian_weather: LocalWeatherSnapshot,
    pub multimodal_affect_params: usize,
    pub multimodal_affect_version: u64,
    pub multimodal_fusions_total: u64,
    pub multimodal_mismatches_total: u64,
    pub multimodal_last_output: Option<MultimodalAffectOutput>,
    pub relational_schema_params: usize,
    pub relational_schema_version: u64,
    pub relational_rooms_profiled: usize,
    pub relational_consolidations: u64,
    pub memory_policy_params: usize,
    pub memory_policy_version: u64,
    pub memory_policy_modulations: u64,
    pub memory_policy_online_updates: u64,
    pub memory_policy_sleep_replays: u64,
    pub cerebellar_timing_params: usize,
    pub cerebellar_timing_version: u64,
    pub cerebellar_timing_samples_drawn: u64,
    pub cerebellar_timing_online_updates: u64,
    pub tom_net_params: usize,
    pub tom_net_version: u64,
    pub tom_inferences: u64,
    pub tom_rooms_tracked: usize,
    pub tom_online_updates: u64,
    pub mood_inertia_acc_params: usize,
    pub mood_inertia_acc_version: u64,
    pub mood_inertia_steps: u64,
    pub acc_audits_total: u64,
    pub acc_repair_impulses: u64,
    pub acc_last_readout: Option<AccConflictReadout>,
    pub autobio_life_params: usize,
    pub autobio_life_version: u64,
    pub autobio_current_activity: LifeActivityKind,
    pub autobio_timeline_count: usize,
    pub autobio_transitions: u64,
    pub wm_gate_params: usize,
    pub wm_gate_version: u64,
    pub wm_gate_evaluations: u64,
    pub wm_gate_fuzzy_recalls: u64,
    pub wm_gate_faded_filtered: u64,
    pub wm_gate_spontaneous_assocs: u64,
    pub sensorimotor_params: usize,
    pub sensorimotor_version: u64,
    pub sensorimotor_reflex_steps: u64,
    pub sensorimotor_barge_in_yields: u64,
    pub sensorimotor_orienting_reflexes: u64,
    pub sensorimotor_last_reflex: Option<SensorimotorReflexOutput>,
    pub global_workspace_params: usize,
    pub global_workspace_version: u64,
    pub global_workspace_broadcasts: u64,
    pub global_workspace_last_broadcast: Option<GlobalWorkspaceBroadcast>,
    pub social_cortex_online_samples: usize,
    pub social_cortex_static_embed: bool,
    pub conformal: ConformalStatus,
    pub propensity_logged: u64,
    pub dormant_ratio: f64,
    pub total_recycled_neurons: u64,
    pub semantic_engine: SemanticEngineStatus,
    pub sleep_cycles: u64,
    pub last_sleep_report: Option<SleepConsolidationReport>,
}

/// 统一承载 WP-N / WP-O / WP-P / WP-Q 脑区神经网络的可持久化大脑套件。
/// 保存本轮合格的对照权重，不复制任何消息、上下文或训练缓冲。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SleepCandidates {
    pub cycle: u64,
    pub router: Option<super::neural_router::ToolRouterWeights>,
    pub bi_router: Option<super::neural_router::BiEncoderRouterWeights>,
    pub naturalness: Option<NeuralNaturalnessCritic>,
    pub critic: Option<super::dopamine_critic::DopamineCriticWeights>,
    pub base_versions: [u64; 4],
    pub online_sources: Vec<yunxi_contracts::identity::SpaceId>,
    pub text_sources: Vec<yunxi_contracts::identity::SpaceId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralBrainSuite {
    pub hopfield: HopfieldMemoryNet,
    pub critic: DopamineCriticNet,
    pub set_attention: SetAttentionEncoder,
    pub tool_router: NeuralToolRouter,
    #[serde(default)]
    pub bi_router: BiEncoderToolRouter,
    #[serde(default)]
    pub prosody: NeuralProsodyNet,
    #[serde(default)]
    pub naturalness: NeuralNaturalnessCritic,
    #[serde(default)]
    pub pref_buffer: PreferenceDistillBuffer,
    #[serde(default)]
    pub conformal: AdaptiveConformalCalibrator,
    #[serde(default)]
    pub epistemic_ensemble: EpistemicPredictorEnsemble,
    #[serde(default)]
    pub turn_eou: NeuralTurnCompletionNet,
    #[serde(default)]
    pub social_cortex: NeuralSocialCortex,
    #[serde(default)]
    pub crowd_cross_attn: CrowdCrossAttentionRouter,
    #[serde(default)]
    pub initiative: NeuralSpontaneousInitiativeNet,
    #[serde(default)]
    pub prospective: NeuralProspectiveIntentNet,
    #[serde(default)]
    pub circadian: NeuralCircadianHomeostasisNet,
    #[serde(default)]
    pub multimodal_affect: NeuralMultimodalAffectFusionNet,
    #[serde(default)]
    pub relational_schema: NeuralRelationalSchemaNet,
    #[serde(default)]
    pub memory_policy: NeuralMemoryPolicyModulator,
    #[serde(default)]
    pub cerebellar_timing: NeuralCerebellarTimingNet,
    #[serde(default)]
    pub theory_of_mind: NeuralTheoryOfMindNet,
    #[serde(default)]
    pub mood_inertia_acc: NeuralMoodInertiaAccNet,
    #[serde(default)]
    pub autobio_life: NeuralAutobiographicalLifeNet,
    #[serde(default)]
    pub wm_gate: NeuralWorkingMemoryGateNet,
    #[serde(default)]
    pub sensorimotor: NeuralFullDuplexSensorimotorNet,
    #[serde(default)]
    pub global_workspace: NeuralGlobalWorkspaceTransformer,
    #[serde(default)]
    pub propensity_log: PropensityLogBuffer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_candidates: Option<Box<SleepCandidates>>,
    pub sleep_cycles: u64,
    pub last_sleep_report: Option<SleepConsolidationReport>,
}

impl Default for NeuralBrainSuite {
    fn default() -> Self {
        Self::new(2026_1218)
    }
}

impl NeuralBrainSuite {
    pub fn new(seed: u64) -> Self {
        Self {
            hopfield: HopfieldMemoryNet::new(seed),
            critic: DopamineCriticNet::new(seed.wrapping_add(17)),
            set_attention: SetAttentionEncoder::new(seed.wrapping_add(31)),
            tool_router: NeuralToolRouter::bootstrapped(seed.wrapping_add(53)),
            bi_router: BiEncoderToolRouter::new(seed.wrapping_add(71)),
            prosody: NeuralProsodyNet::bootstrapped(seed.wrapping_add(89)),
            naturalness: NeuralNaturalnessCritic::bootstrapped(seed.wrapping_add(101)),
            pref_buffer: PreferenceDistillBuffer::default(),
            conformal: AdaptiveConformalCalibrator::default(),
            epistemic_ensemble: EpistemicPredictorEnsemble::new(seed.wrapping_add(131)),
            turn_eou: NeuralTurnCompletionNet::bootstrapped(seed.wrapping_add(149)),
            social_cortex: NeuralSocialCortex::from_shared_or_bootstrap(),
            crowd_cross_attn: CrowdCrossAttentionRouter::bootstrapped(seed.wrapping_add(181)),
            initiative: NeuralSpontaneousInitiativeNet::bootstrapped(seed.wrapping_add(211)),
            prospective: NeuralProspectiveIntentNet::bootstrapped(seed.wrapping_add(223)),
            circadian: NeuralCircadianHomeostasisNet::bootstrapped(seed.wrapping_add(239)),
            multimodal_affect: NeuralMultimodalAffectFusionNet::bootstrapped(
                seed.wrapping_add(251),
            ),
            relational_schema: NeuralRelationalSchemaNet::bootstrapped(seed.wrapping_add(263)),
            memory_policy: NeuralMemoryPolicyModulator::bootstrapped(seed.wrapping_add(277)),
            cerebellar_timing: NeuralCerebellarTimingNet::bootstrapped(seed.wrapping_add(293)),
            theory_of_mind: NeuralTheoryOfMindNet::bootstrapped(seed.wrapping_add(307)),
            mood_inertia_acc: NeuralMoodInertiaAccNet::bootstrapped(seed.wrapping_add(311)),
            autobio_life: NeuralAutobiographicalLifeNet::bootstrapped(seed.wrapping_add(313)),
            wm_gate: NeuralWorkingMemoryGateNet::bootstrapped(seed.wrapping_add(317)),
            sensorimotor: NeuralFullDuplexSensorimotorNet::bootstrapped(seed.wrapping_add(331)),
            global_workspace: NeuralGlobalWorkspaceTransformer::bootstrapped(
                seed.wrapping_add(337),
            ),
            propensity_log: PropensityLogBuffer::default(),
            sleep_cycles: 0,
            sleep_candidates: None,
            last_sleep_report: None,
        }
    }

    pub fn status(&self) -> NeuralSuiteStatus {
        let redo = self.critic.plasticity_stats();
        NeuralSuiteStatus {
            total_suite_params: self.hopfield.weights.param_count()
                + self.critic.weights.param_count()
                + self.set_attention.weights.param_count()
                + self.tool_router.weights.param_count()
                + self.bi_router.weights.param_count()
                + self.prosody.param_count()
                + self.naturalness.param_count()
                + self.epistemic_ensemble.param_count()
                + self.turn_eou.param_count()
                + self.social_cortex.param_count()
                + self.crowd_cross_attn.param_count()
                + self.initiative.param_count()
                + self.prospective.param_count()
                + self.circadian.param_count()
                + self.multimodal_affect.param_count()
                + self.relational_schema.param_count()
                + self.memory_policy.param_count()
                + self.cerebellar_timing.param_count()
                + self.theory_of_mind.param_count()
                + self.mood_inertia_acc.param_count()
                + self.autobio_life.param_count()
                + self.wm_gate.param_count()
                + self.sensorimotor.param_count()
                + self.global_workspace.param_count(),
            hopfield_params: self.hopfield.weights.param_count(),
            hopfield_version: self.hopfield.weights.model_version,
            hopfield_memories: self.hopfield.traces.len(),
            hopfield_recalls: self.hopfield.total_recalls,
            critic_params: self.critic.weights.param_count(),
            critic_version: self.critic.weights.model_version,
            critic_value: self.critic.last_value,
            critic_td_error: self.critic.last_td_error,
            critic_curiosity: self.critic.last_curiosity,
            critic_affect: self.critic.affect,
            critic_experiences: self.critic.replay_buffer.len(),
            set_attention_params: self.set_attention.weights.param_count(),
            router_params: self.tool_router.weights.param_count(),
            router_version: self.tool_router.weights.model_version,
            router_predictions: self.tool_router.total_predictions,
            router_prefetches: self.tool_router.speculative_prefetches,
            router_distill_samples: self.tool_router.distill_buffer.len(),
            bi_router_params: self.bi_router.weights.param_count(),
            bi_router_version: self.bi_router.weights.model_version,
            bi_router_routes: self.bi_router.total_routes,
            bi_router_prefetches: self.bi_router.open_prefetches,
            intent_head_params: INTENT_HEAD_PARAM_COUNT,
            prosody_params: self.prosody.param_count(),
            naturalness_params: self.naturalness.param_count(),
            dpo_records_count: self.pref_buffer.records.len(),
            epistemic_ensemble_params: self.epistemic_ensemble.param_count(),
            turn_eou_params: self.turn_eou.param_count(),
            turn_eou_version: self.turn_eou.model_version,
            turn_eou_predictions: self.turn_eou.total_predictions,
            turn_eou_online_updates: self.turn_eou.total_online_updates,
            token_transformer_params: self.social_cortex.token_transformer.param_count(),
            social_signal_params: self.social_cortex.social_signal.param_count(),
            address_intent_params: self.social_cortex.address_intent.param_count(),
            safety_ooc_params: self.social_cortex.safety_ooc.param_count(),
            crowd_cross_attn_params: self.crowd_cross_attn.param_count(),
            initiative_net_params: self.initiative.param_count(),
            initiative_net_version: self.initiative.model_version,
            initiative_evaluations: self.initiative.total_evaluations,
            initiative_initiations: self.initiative.total_initiations,
            initiative_online_updates: self.initiative.total_online_updates,
            prospective_net_params: self.prospective.param_count(),
            prospective_net_version: self.prospective.model_version,
            prospective_active_slots: self.prospective.active_slot_count(),
            prospective_tracked_total: self.prospective.total_slots_created,
            circadian_ode_params: self.circadian.param_count(),
            circadian_ode_version: self.circadian.model_version,
            circadian_living_state: self.circadian.state,
            circadian_last_readout: Some(self.circadian.last_readout),
            circadian_weather: self.circadian.last_weather.clone(),
            multimodal_affect_params: self.multimodal_affect.param_count(),
            multimodal_affect_version: self.multimodal_affect.model_version,
            multimodal_fusions_total: self.multimodal_affect.total_fusions,
            multimodal_mismatches_total: self.multimodal_affect.total_mismatches_detected,
            multimodal_last_output: self.multimodal_affect.last_output,
            relational_schema_params: self.relational_schema.param_count(),
            relational_schema_version: self.relational_schema.model_version,
            relational_rooms_profiled: self.relational_schema.room_schemas.len(),
            relational_consolidations: self.relational_schema.total_consolidations,
            memory_policy_params: self.memory_policy.param_count(),
            memory_policy_version: self.memory_policy.model_version,
            memory_policy_modulations: self.memory_policy.total_modulations,
            memory_policy_online_updates: self.memory_policy.total_online_updates,
            memory_policy_sleep_replays: self.memory_policy.total_sleep_replays,
            cerebellar_timing_params: self.cerebellar_timing.param_count(),
            cerebellar_timing_version: self.cerebellar_timing.model_version,
            cerebellar_timing_samples_drawn: self.cerebellar_timing.total_samples_drawn,
            cerebellar_timing_online_updates: self.cerebellar_timing.total_online_updates,
            tom_net_params: self.theory_of_mind.param_count(),
            tom_net_version: self.theory_of_mind.model_version,
            tom_inferences: self.theory_of_mind.total_inferences,
            tom_rooms_tracked: self.theory_of_mind.room_states.len(),
            tom_online_updates: self.theory_of_mind.total_online_updates,
            mood_inertia_acc_params: self.mood_inertia_acc.param_count(),
            mood_inertia_acc_version: self.mood_inertia_acc.model_version,
            mood_inertia_steps: self.mood_inertia_acc.total_inertia_steps,
            acc_audits_total: self.mood_inertia_acc.total_acc_audits,
            acc_repair_impulses: self.mood_inertia_acc.total_repair_impulses,
            acc_last_readout: self.mood_inertia_acc.last_acc_readout,
            autobio_life_params: self.autobio_life.param_count(),
            autobio_life_version: self.autobio_life.model_version,
            autobio_current_activity: self.autobio_life.current_activity,
            autobio_timeline_count: self.autobio_life.recent_timeline.len(),
            autobio_transitions: self.autobio_life.total_transitions,
            wm_gate_params: self.wm_gate.param_count(),
            wm_gate_version: self.wm_gate.model_version,
            wm_gate_evaluations: self.wm_gate.total_evaluations,
            wm_gate_fuzzy_recalls: self.wm_gate.total_fuzzy_recalls,
            wm_gate_faded_filtered: self.wm_gate.total_faded_filtered,
            wm_gate_spontaneous_assocs: self.wm_gate.total_spontaneous_assocs,
            sensorimotor_params: self.sensorimotor.param_count(),
            sensorimotor_version: self.sensorimotor.model_version,
            sensorimotor_reflex_steps: self.sensorimotor.total_reflex_steps,
            sensorimotor_barge_in_yields: self.sensorimotor.total_barge_in_yields,
            sensorimotor_orienting_reflexes: self.sensorimotor.total_orienting_reflexes,
            sensorimotor_last_reflex: self.sensorimotor.last_reflex,
            global_workspace_params: self.global_workspace.param_count(),
            global_workspace_version: self.global_workspace.model_version,
            global_workspace_broadcasts: self.global_workspace.total_broadcasts,
            global_workspace_last_broadcast: self.global_workspace.last_broadcast.clone(),
            social_cortex_online_samples: self.social_cortex.online_samples.len(),
            social_cortex_static_embed: self.social_cortex.bootstrapped_with_static_embed,
            conformal: self.conformal.status(),
            propensity_logged: self.propensity_log.total_logged,
            dormant_ratio: redo.dormant_ratio,
            total_recycled_neurons: redo.total_recycled,
            semantic_engine: semantic_engine_status(),
            sleep_cycles: self.sleep_cycles,
            last_sleep_report: self.last_sleep_report.clone(),
        }
    }

    /// 统一检查并热升级所有含 Transformer 架构升级钩子的子网络（保留既有房间状态与历史记忆）。
    pub fn ensure_all_transformers_upgraded(&mut self) {
        self.theory_of_mind.ensure_transformer_upgraded();
        self.mood_inertia_acc.ensure_transformer_upgraded();
        self.autobio_life.ensure_transformer_upgraded();
        self.wm_gate.ensure_transformer_upgraded();
        self.sensorimotor.ensure_transformer_upgraded();
        self.global_workspace.ensure_transformer_upgraded();
    }

    /// 离线重放也使用与线上相同的候选隔离边界。
    pub fn run_sleep_consolidation(
        &mut self,
        open_brain: Option<&mut OpenWorldBrain>,
        now_ms: i64,
    ) -> SleepConsolidationReport {
        let started = Instant::now();
        let mut draft = self.clone();
        let modules = draft.fit_offline(now_ms);
        let open = open_brain
            .filter(|ob| ob.online_transitions.len() >= ob.min_transitions_to_adapt)
            .map(OpenWorldBrain::adapt_online);
        self.finish_sleep(now_ms, started, modules, open, draft, None)
    }

    fn fit_offline(&mut self, now_ms: i64) -> Vec<ModuleConsolidationStatus> {
        let mut modules = Vec::new();
        // 1. 海马体 Modern Hopfield 对比重放巩固
        let hop_pairs = self.hopfield.build_self_supervised_pairs();
        if hop_pairs.len() >= 2 {
            let before_loss: f64 = hop_pairs
                .iter()
                .map(|p| self.hopfield.contrastive_loss_and_grads(p).0)
                .sum::<f64>()
                / (hop_pairs.len() as f64);
            let mut candidate = self.hopfield.clone();
            let mut after_loss = before_loss;
            for _ in 0..12 {
                after_loss = candidate.train_contrastive_epoch(&hop_pairs, 0.05, 1e-4);
            }
            let replay_improved = after_loss.is_finite() && after_loss < before_loss;
            if replay_improved {
                self.hopfield = candidate;
            }
            modules.push(ModuleConsolidationStatus {
                module: "hopfield_memory".into(),
                samples_used: hop_pairs.len(),
                metric_before: before_loss,
                metric_after: after_loss,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "联想对比损失 {:.4} -> {:.4}，对照候选 v{}",
                        before_loss, after_loss, self.hopfield.weights.model_version
                    )
                } else {
                    "已收敛无需替换权重".into()
                },
            });
        } else {
            modules.push(ModuleConsolidationStatus {
                module: "hopfield_memory".into(),
                samples_used: hop_pairs.len(),
                metric_before: 0.0,
                metric_after: 0.0,
                promoted: false,
                replay_improved: false,
                note: "记忆痕不足 2 条，跳过对比巩固".into(),
            });
        }

        // 优化、模型平均的选择、样本内回放诊断按时间分开。最后一段仍来自回放，
        // 可能已用于过往在线学习，因此不得宣称独立验收或据此晋升。
        let mut td_batch: Vec<_> = self.critic.replay_buffer.iter().cloned().collect();
        td_batch.sort_by_key(|s| s.at_ms);
        if td_batch.len() >= 8 {
            let n = td_batch.len();
            let (development, diagnostic) = td_batch.split_at(n * 3 / 4);
            let (fit, selection) = development.split_at(n / 2);
            let mut a = self.critic.clone();
            let mut b = self.critic.clone();
            for _ in 0..18 {
                a.train_batch(fit, 0.030, 1e-4);
                b.train_batch(fit, 0.050, 1e-4);
            }
            let mut average = a.clone();
            average.average_weights_with(&b);
            let mut best = [a, b, average]
                .into_iter()
                .min_by(|x, y| x.eval_mse(selection).total_cmp(&y.eval_mse(selection)))
                .unwrap();
            best.recycle_dormant_neurons(2);
            let before_vec = self.critic.eval_sample_losses(diagnostic);
            let after_vec = best.eval_sample_losses(diagnostic);
            let stat = statistical_promotion_test(&before_vec, &after_vec, 0.85);
            let mse_before = self.critic.eval_mse(diagnostic);
            let mse_after = best.eval_mse(diagnostic);
            let replay_improved = stat.approved
                && mse_after.is_finite()
                && mse_after < mse_before
                && fit.last().unwrap().at_ms < selection[0].at_ms
                && selection.last().unwrap().at_ms < diagnostic[0].at_ms;
            if replay_improved {
                self.critic = best;
            }
            modules.push(ModuleConsolidationStatus {
                module: "dopamine_critic".into(),
                samples_used: n,
                metric_before: mse_before,
                metric_after: mse_after,
                promoted: false,
                replay_improved,
                note: format!(
                    "回放拟合 {} 条、择模 {} 条、诊断 {} 条，未独立验收",
                    fit.len(),
                    selection.len(),
                    diagnostic.len()
                ),
            });
        } else {
            modules.push(ModuleConsolidationStatus {
                module: "dopamine_critic".into(),
                samples_used: td_batch.len(),
                metric_before: 0.0,
                metric_after: 0.0,
                promoted: false,
                replay_improved: false,
                note: "TD 经验不足 8 条，跳过巩固".into(),
            });
        }

        self.consolidate_distillation(&mut modules, None);

        // 3d. 语义话轮完结预测网（VAP / Semantic EOU）睡眠巩固
        if self.turn_eou.replay_buffer.len() >= 4 {
            let samples: Vec<_> = self.turn_eou.replay_buffer.iter().cloned().collect();
            let loss_before: f64 = samples
                .iter()
                .map(|s| {
                    self.turn_eou
                        .loss_and_grads(&s.feat, s.y_complete, s.y_wait_norm)
                        .0
                })
                .sum::<f64>()
                / (samples.len() as f64);
            let mut cand = self.turn_eou.clone();
            let mut loss_after = loss_before;
            for _ in 0..10 {
                let mut sum = 0.0;
                for s in &samples {
                    sum += cand.train_step(&s.feat, s.y_complete, s.y_wait_norm, 0.04);
                }
                loss_after = sum / (samples.len() as f64);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                cand.model_version = cand.model_version.saturating_add(1);
                self.turn_eou = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_turn_completion_net".into(),
                samples_used: samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "语义话轮完结损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.turn_eou.model_version
                    )
                } else {
                    "语义话轮完结预测网已收敛".into()
                },
            });
        }

        // 3e. 社交认知三联皮层（#15 NeuralSocialSignalNet）基于在线纠偏样本巩固
        if self.social_cortex.online_samples.len() >= 2 {
            let samples: Vec<_> = self.social_cortex.online_samples.iter().cloned().collect();
            let loss_before: f64 = samples
                .iter()
                .map(|s| {
                    self.social_cortex
                        .social_signal
                        .loss_and_grads(&s.feat, &s.labels)
                        .0
                })
                .sum::<f64>()
                / (samples.len() as f64);
            let mut cand = self.social_cortex.social_signal.clone();
            let mut loss_after = loss_before;
            for _ in 0..10 {
                let mut sum = 0.0;
                for s in &samples {
                    sum += cand.train_step(&s.feat, &s.labels, 0.04);
                }
                loss_after = sum / (samples.len() as f64);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                cand.model_version = cand.model_version.saturating_add(1);
                self.social_cortex.social_signal = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_social_signal_net".into(),
                samples_used: samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "社交情绪感知损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.social_cortex.social_signal.model_version
                    )
                } else {
                    "社交情绪感知网已收敛".into()
                },
            });
        }

        // 3f. 默想自发社交网（#20 NeuralSpontaneousInitiativeNet）基于真实主动成败样本睡眠巩固
        if self.initiative.online_samples.len() >= 2 {
            let samples: Vec<_> = self.initiative.online_samples.clone();
            let loss_before = self.initiative.eval_loss(&samples);
            let mut cand = self.initiative.clone();
            let mut loss_after = loss_before;
            for _ in 0..8 {
                loss_after = cand.train_epoch(&samples, 0.022, 2.5e-4);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                cand.model_version = cand.model_version.saturating_add(1);
                self.initiative = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_spontaneous_initiative_net".into(),
                samples_used: samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "默想自发社交损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.initiative.model_version
                    )
                } else {
                    "默想自发社交网已收敛".into()
                },
            });
        }

        // 3g. 前瞻记忆网（#21 NeuralProspectiveIntentNet）在线校准样本巩固
        if self.prospective.online_samples.len() >= 2 {
            let samples = self.prospective.online_samples.clone();
            let loss_before = self.prospective.eval_loss(&samples);
            let mut cand = self.prospective.clone();
            let mut loss_after = loss_before;
            for _ in 0..8 {
                loss_after = cand.train_epoch(&samples, 0.02, 2e-4);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.prospective = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_prospective_intent_net".into(),
                samples_used: samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "前瞻记忆回访窗口损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.prospective.model_version
                    )
                } else {
                    "前瞻记忆时间脉冲网已收敛".into()
                },
            });
        }

        // 3h. 液态生物节律 ODE（#22 NeuralCircadianHomeostasisNet）在线经验巩固
        if self.circadian.online_samples.len() >= 2 {
            let samples = self.circadian.online_samples.clone();
            let loss_before = self.circadian.eval_loss(&samples);
            let mut cand = self.circadian.clone();
            let mut loss_after = loss_before;
            for _ in 0..8 {
                loss_after = cand.train_epoch(&samples, 0.025, 1.5e-4);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.circadian = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_circadian_homeostasis_net".into(),
                samples_used: samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "液态节律 ODE 损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.circadian.model_version
                    )
                } else {
                    "液态生物节律 ODE 已收敛".into()
                },
            });
        }

        // 3i. 跨模态情绪融合网（#23 NeuralMultimodalAffectFusionNet）在线样本巩固
        if self.multimodal_affect.online_samples.len() >= 2 {
            let samples = self.multimodal_affect.online_samples.clone();
            let loss_before = self.multimodal_affect.eval_loss(&samples);
            let mut cand = self.multimodal_affect.clone();
            let mut loss_after = loss_before;
            for _ in 0..8 {
                loss_after = cand.train_epoch(&samples, 0.025, 1.5e-4);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.multimodal_affect = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_multimodal_affect_fusion_net".into(),
                samples_used: samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "跨模态情绪融合损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.multimodal_affect.model_version
                    )
                } else {
                    "跨模态情绪融合网已收敛".into()
                },
            });
        }

        // 3j. 互补学习系统关系图式网（#24 NeuralRelationalSchemaNet）睡眠期分房情景记忆归纳 + 权重巩固
        let consolidated_rooms = self
            .relational_schema
            .consolidate_all_rooms(&self.hopfield.traces, now_ms);
        if self.relational_schema.online_samples.len() >= 2 {
            let samples = self.relational_schema.online_samples.clone();
            let loss_before = self.relational_schema.eval_loss(&samples);
            let mut cand = self.relational_schema.clone();
            let mut loss_after = loss_before;
            for _ in 0..8 {
                loss_after = cand.train_epoch(&samples, 0.025, 1.5e-4);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.relational_schema = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_relational_schema_net".into(),
                samples_used: samples.len() + consolidated_rooms,
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: format!(
                    "归纳 {} 个隔离房间关系图式，图式权重损失 {:.4} -> {:.4}",
                    consolidated_rooms, loss_before, loss_after
                ),
            });
        } else if consolidated_rooms > 0 {
            modules.push(ModuleConsolidationStatus {
                module: "neural_relational_schema_net".into(),
                samples_used: consolidated_rooms,
                metric_before: 0.0,
                metric_after: 0.0,
                promoted: false,
                replay_improved: false,
                note: format!(
                    "CLS 睡眠期完成 {} 个隔离房间关系图式归纳",
                    consolidated_rooms
                ),
            });
        }

        // 3k. 海马体尖波涟漪重放巩固（#5 情景记忆痕 → #25 行为记忆 FiLM 调制网 + #10 韵律长期直觉蒸馏）
        let mp_batch = self
            .memory_policy
            .build_hopfield_replay_batch(&self.hopfield.traces);
        if mp_batch.len() >= 2 {
            let loss_before = self.memory_policy.eval_loss(&mp_batch);
            let mut cand = self.memory_policy.clone();
            let mut loss_after = loss_before;
            for _ in 0..10 {
                loss_after = cand.train_epoch(&mp_batch, 0.024, 2.5e-4);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                cand.total_sleep_replays = cand.total_sleep_replays.saturating_add(1);
                self.memory_policy = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_memory_policy_modulator".into(),
                samples_used: mp_batch.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted:false,replay_improved,
                note: if replay_improved {
                    format!(
                        "海马体尖波涟漪重放 {} 条经验，行为记忆调制损失 {:.4} -> {:.4}，对照候选 v{}",
                        mp_batch.len(),
                        loss_before,
                        loss_after,
                        self.memory_policy.model_version
                    )
                } else {
                    "行为记忆 FiLM 调制网已收敛".into()
                },
            });
        }

        // 3l. 小脑节拍与异方差生物计时网睡眠巩固（混合基线先验防遗忘 + 2x 线上节拍反馈）
        if self.cerebellar_timing.online_samples.len() >= 2 {
            let mut train_mix = bootstrap_cerebellar_timing_dataset();
            let replay_set: Vec<_> = {
                let mut e = bootstrap_cerebellar_timing_dataset();
                e.extend(self.cerebellar_timing.online_samples.iter().cloned());
                e
            };
            for _ in 0..2 {
                train_mix.extend(self.cerebellar_timing.online_samples.iter().cloned());
            }
            let loss_before = self.cerebellar_timing.eval_loss(&replay_set);
            let mut cand = self.cerebellar_timing.clone();
            for _ in 0..10 {
                let _ = cand.train_epoch(&train_mix, 0.02, 2e-4);
            }
            let loss_after = cand.eval_loss(&replay_set);
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.cerebellar_timing = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_cerebellar_timing_net".into(),
                samples_used: self.cerebellar_timing.online_samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "小脑节拍异方差 KL 损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.cerebellar_timing.model_version
                    )
                } else {
                    "小脑节拍计时网已收敛".into()
                },
            });
        }

        // 3m. #27 心智理论网（TPJ ToMnet）睡眠巩固
        if self.theory_of_mind.online_samples.len() >= 2 {
            let mut train_mix = bootstrap_tom_dataset();
            let mut replay_set = bootstrap_tom_dataset();
            replay_set.extend(self.theory_of_mind.online_samples.iter().cloned());
            for _ in 0..2 {
                train_mix.extend(self.theory_of_mind.online_samples.iter().cloned());
            }
            let loss_before = self.theory_of_mind.eval_loss(&replay_set);
            let mut cand = self.theory_of_mind.clone();
            for _ in 0..10 {
                let _ = cand.train_epoch(&train_mix, 0.025, 2e-4);
            }
            let loss_after = cand.eval_loss(&replay_set);
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.theory_of_mind = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_theory_of_mind_net".into(),
                samples_used: self.theory_of_mind.online_samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "心智理论潜台词损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.theory_of_mind.model_version
                    )
                } else {
                    "心智理论网已收敛".into()
                },
            });
        }

        // 3n. #28 前扣带回情绪惯性与发后自省网睡眠巩固
        if self.mood_inertia_acc.online_acc_samples.len() >= 2 {
            let (_, base_acc) = bootstrap_mood_acc_datasets();
            let mut train_mix = base_acc.clone();
            let mut replay_set = base_acc;
            replay_set.extend(self.mood_inertia_acc.online_acc_samples.iter().cloned());
            for _ in 0..2 {
                train_mix.extend(self.mood_inertia_acc.online_acc_samples.iter().cloned());
            }
            let loss_before = self.mood_inertia_acc.eval_acc_loss(&replay_set);
            let mut cand = self.mood_inertia_acc.clone();
            for _ in 0..10 {
                let _ = cand.train_acc_epoch(&train_mix, 0.025, 2e-4);
            }
            let loss_after = cand.eval_acc_loss(&replay_set);
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.mood_inertia_acc = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_mood_inertia_acc_net".into(),
                samples_used: self.mood_inertia_acc.online_acc_samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "ACC 冲突自省损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.mood_inertia_acc.model_version
                    )
                } else {
                    "情绪惯性 ACC 网已收敛".into()
                },
            });
        }

        // 3o. #29 离线自传体连续生活流网睡眠巩固
        if self.autobio_life.online_samples.len() >= 2 {
            let mut train_mix = bootstrap_life_dataset();
            let mut replay_set = bootstrap_life_dataset();
            replay_set.extend(self.autobio_life.online_samples.iter().cloned());
            for _ in 0..2 {
                train_mix.extend(self.autobio_life.online_samples.iter().cloned());
            }
            let loss_before = self.autobio_life.eval_loss(&replay_set);
            let mut cand = self.autobio_life.clone();
            for _ in 0..10 {
                let _ = cand.train_epoch(&train_mix, 0.025, 2e-4);
            }
            let loss_after = cand.eval_loss(&replay_set);
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.autobio_life = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_autobiographical_life_net".into(),
                samples_used: self.autobio_life.online_samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "离线自传生活流转移损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.autobio_life.model_version
                    )
                } else {
                    "离线自传生活流网已收敛".into()
                },
            });
        }

        // 3p. #30 前额叶工作记忆 PBWM 门控网睡眠巩固
        if self.wm_gate.online_samples.len() >= 2 {
            let mut train_mix = bootstrap_wm_gate_dataset();
            let mut replay_set = bootstrap_wm_gate_dataset();
            replay_set.extend(self.wm_gate.online_samples.iter().cloned());
            for _ in 0..2 {
                train_mix.extend(self.wm_gate.online_samples.iter().cloned());
            }
            let loss_before = self.wm_gate.eval_loss(&replay_set);
            let mut cand = self.wm_gate.clone();
            for _ in 0..10 {
                let _ = cand.train_epoch(&train_mix, 0.025, 2e-4);
            }
            let loss_after = cand.eval_loss(&replay_set);
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.wm_gate = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_working_memory_gate_net".into(),
                samples_used: self.wm_gate.online_samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "工作记忆门控损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.wm_gate.model_version
                    )
                } else {
                    "工作记忆门控网已收敛".into()
                },
            });
        }

        // 3q. #31 全双工感觉运动反射网睡眠巩固
        if self.sensorimotor.online_samples.len() >= 2 {
            let mut train_mix = bootstrap_sensorimotor_dataset();
            let mut replay_set = bootstrap_sensorimotor_dataset();
            replay_set.extend(self.sensorimotor.online_samples.iter().cloned());
            for _ in 0..2 {
                train_mix.extend(self.sensorimotor.online_samples.iter().cloned());
            }
            let loss_before = self.sensorimotor.eval_loss(&replay_set);
            let mut cand = self.sensorimotor.clone();
            for _ in 0..10 {
                let _ = cand.train_epoch(&train_mix, 0.025, 2e-4);
            }
            let loss_after = cand.eval_loss(&replay_set);
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.sensorimotor = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_full_duplex_sensorimotor_net".into(),
                samples_used: self.sensorimotor.online_samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "感觉运动反射损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.sensorimotor.model_version
                    )
                } else {
                    "感觉运动反射网已收敛".into()
                },
            });
        }

        // 3r. #32 全局工作空间 Transformer 总线睡眠巩固
        if self.global_workspace.online_samples.len() >= 2 {
            let mut train_mix = bootstrap_global_workspace_dataset();
            let mut replay_set = bootstrap_global_workspace_dataset();
            replay_set.extend(self.global_workspace.online_samples.iter().cloned());
            for _ in 0..2 {
                train_mix.extend(self.global_workspace.online_samples.iter().cloned());
            }
            let loss_before = self.global_workspace.eval_loss(&replay_set);
            let mut cand = self.global_workspace.clone();
            for _ in 0..10 {
                let _ = cand.train_epoch(&train_mix, 0.025, 2e-4);
            }
            let loss_after = cand.eval_loss(&replay_set);
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.global_workspace = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_global_workspace_transformer".into(),
                samples_used: self.global_workspace.online_samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "全局工作空间脑区注意力总线损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.global_workspace.model_version
                    )
                } else {
                    "全局工作空间总线已收敛".into()
                },
            });
        }

        modules
    }

    /// 在线服务只重放有逐条来源并仍获许可的样本。无来源的旧缓冲、运行记忆和
    /// 离线实验数据保留在快照中，不从它们重新构造训练样本。
    pub fn run_live_sleep_consolidation(
        &mut self,
        consent: &DistillationConsent,
        now_ms: i64,
    ) -> SleepConsolidationReport {
        let started = Instant::now();
        let mut modules = Vec::new();
        let mut draft = self.clone();
        draft.consolidate_distillation(&mut modules, Some(consent));
        self.finish_sleep(now_ms, started, modules, None, draft, Some(consent))
    }

    fn consolidate_distillation(
        &mut self,
        modules: &mut Vec<ModuleConsolidationStatus>,
        live: Option<&DistillationConsent>,
    ) {
        // 3. 神经工具路由网自蒸馏巩固（混合基线防遗忘 + 3x 真实线上样本）
        let real_samples: Vec<_> = self
            .tool_router
            .distill_buffer
            .iter()
            .filter(|s| {
                live.is_none_or(|c| s.live_space.as_ref().is_some_and(|id| c.allows_online(id)))
            })
            .cloned()
            .collect();
        if !real_samples.is_empty() {
            let mut train_mix = bootstrap_router_dataset();
            let replay_set = {
                let mut e = bootstrap_router_dataset();
                e.extend(real_samples.iter().cloned());
                e
            };
            for _ in 0..3 {
                train_mix.extend(real_samples.iter().cloned());
            }
            let acc_before = self.tool_router.eval_accuracy(&replay_set);
            let mut candidate = self.tool_router.clone();
            for _ in 0..30 {
                let _ = candidate.train_epoch(&train_mix, 0.10, 1e-4);
            }
            let acc_after = candidate.eval_accuracy(&replay_set);
            let replay_improved = acc_after.is_finite() && acc_after >= acc_before;
            if replay_improved {
                self.tool_router = candidate;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_tool_router".into(),
                samples_used: real_samples.len(),
                metric_before: acc_before,
                metric_after: acc_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "混合准确率 {:.1}% -> {:.1}%，对照候选 v{}",
                        acc_before * 100.0,
                        acc_after * 100.0,
                        self.tool_router.weights.model_version
                    )
                } else {
                    "回放准确率降低，丢弃该候选".into()
                },
            });
        } else {
            modules.push(ModuleConsolidationStatus {
                module: "neural_tool_router".into(),
                samples_used: 0,
                metric_before: 1.0,
                metric_after: 1.0,
                promoted: false,
                replay_improved: false,
                note: "暂无新增线上自蒸馏样本".into(),
            });
        }

        // 3b. 双塔开放工具路由对比自蒸馏巩固（支持任意动态新工具）
        let bi_samples: Vec<_> = self
            .bi_router
            .distill_buffer
            .iter()
            .filter(|s| {
                live.is_none_or(|c| s.live_space.as_ref().is_some_and(|id| c.allows_online(id)))
            })
            .cloned()
            .collect();
        if !bi_samples.is_empty() {
            let loss_before: f64 = bi_samples
                .iter()
                .map(|s| self.bi_router.contrastive_loss_and_grads(s).0)
                .sum::<f64>()
                / (bi_samples.len() as f64);
            let mut candidate = self.bi_router.clone();
            let mut loss_after = loss_before;
            for _ in 0..15 {
                loss_after = candidate.train_epoch(&bi_samples, 0.06, 1e-4);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                self.bi_router = candidate;
            }
            modules.push(ModuleConsolidationStatus {
                module: "bi_encoder_open_router".into(),
                samples_used: bi_samples.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "双塔开放路由对比损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.bi_router.weights.model_version
                    )
                } else {
                    "双塔路由已收敛".into()
                },
            });
        }

        // 3c. 神经自然度偏好网基于真实沉淀交互样本巩固（越用越贴合主人风格偏好）
        let pref_pairs: Vec<([f64; NATURALNESS_IN_DIM], f64)> = self
            .pref_buffer
            .records
            .iter()
            .filter(|r| {
                live.is_none_or(|c| {
                    r.live_space
                        .as_ref()
                        .is_some_and(|id| c.allows_text_training(id))
                })
            })
            .map(|r| {
                let y = if r.kind == "sft_positive" { 1.0 } else { 0.0 };
                (extract_expression_features(&r.response), y)
            })
            .collect();
        if pref_pairs.len() >= 2 {
            let loss_before: f64 = pref_pairs
                .iter()
                .map(|(x, y)| self.naturalness.loss_and_grads(x, *y).0)
                .sum::<f64>()
                / (pref_pairs.len() as f64);
            let base_ver = self.naturalness.model_version;
            let mut cand = self.naturalness.clone();
            let mut loss_after = loss_before;
            for _ in 0..12 {
                let mut sum = 0.0;
                for (x, y) in &pref_pairs {
                    sum += cand.train_step(x, *y, 0.06);
                }
                loss_after = sum / (pref_pairs.len() as f64);
            }
            let replay_improved = loss_after.is_finite() && loss_after < loss_before;
            if replay_improved {
                cand.model_version = base_ver.saturating_add(1);
                self.naturalness = cand;
            }
            modules.push(ModuleConsolidationStatus {
                module: "neural_naturalness_critic".into(),
                samples_used: pref_pairs.len(),
                metric_before: loss_before,
                metric_after: loss_after,
                promoted: false,
                replay_improved,
                note: if replay_improved {
                    format!(
                        "自然度偏好损失 {:.4} -> {:.4}，对照候选 v{}",
                        loss_before, loss_after, self.naturalness.model_version
                    )
                } else {
                    "自然度评判网已收敛".into()
                },
            });
        }
    }

    fn finish_sleep(
        &mut self,
        now_ms: i64,
        started: Instant,
        modules: Vec<ModuleConsolidationStatus>,
        open_brain_adapted: Option<OnlineAdaptationOutcome>,
        draft: Self,
        live: Option<&DistillationConsent>,
    ) -> SleepConsolidationReport {
        self.sleep_cycles = self.sleep_cycles.saturating_add(1);
        let keep = |name: &str| {
            modules
                .iter()
                .any(|m| m.module == name && m.replay_improved)
        };
        let candidates = SleepCandidates {
            cycle: self.sleep_cycles,
            base_versions: [
                self.tool_router.weights.model_version,
                self.bi_router.weights.model_version,
                self.naturalness.model_version,
                self.critic.weights.model_version,
            ],
            online_sources: live
                .map(|c| c.allowed_online_spaces.iter().cloned().collect())
                .unwrap_or_default(),
            text_sources: live
                .map(|c| {
                    c.allowed_content_spaces
                        .intersection(&c.allowed_online_spaces)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            router: keep("neural_tool_router").then_some(draft.tool_router.weights),
            bi_router: keep("bi_encoder_open_router").then_some(draft.bi_router.weights),
            naturalness: keep("neural_naturalness_critic").then_some(draft.naturalness),
            critic: keep("dopamine_critic").then_some(draft.critic.weights),
        };
        let saved = candidates.router.is_some()
            || candidates.bi_router.is_some()
            || candidates.naturalness.is_some()
            || candidates.critic.is_some();
        self.sleep_candidates = saved.then(|| Box::new(candidates));
        let summary = format!(
            "第 {} 轮回放完成，{} 组指标改善。尚无独立验收，现役权重保持不变。",
            self.sleep_cycles,
            modules.iter().filter(|m| m.replay_improved).count()
        );
        let report = SleepConsolidationReport {
            cycle_index: self.sleep_cycles,
            at_ms: now_ms,
            duration_ms: started.elapsed().as_millis() as u64,
            modules,
            open_brain_adapted,
            summary,
        };
        self.last_sleep_report = Some(report.clone());
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_consolidation_trains_and_gates_all_neural_modules() {
        let mut suite = NeuralBrainSuite::new(2026);
        assert_eq!(suite.status().total_suite_params, NEURAL_SUITE_PARAM_COUNT);

        let ctx_a = [0.3_f32; 16];
        let ctx_b = [-0.3_f32; 16];
        suite.hopfield.store_memory(
            "ops_disk",
            "清理workshop目录释放30G磁盘",
            &ctx_a,
            0.8,
            1_000,
        );
        suite.hopfield.store_memory(
            "pref_drink",
            "主人晚上喜欢喝温水不喝冰咖啡",
            &ctx_b,
            0.6,
            2_000,
        );
        suite.hopfield.store_memory(
            "rust_perf",
            "纯Rust无GC零拷贝推理微秒级",
            &ctx_a,
            0.7,
            3_000,
        );

        for i in 0..8 {
            suite.critic.observe_reward_and_step(
                &ctx_a,
                &ctx_a,
                0.75,
                0.6,
                true,
                4_000 + i * 1_000,
            );
            suite.critic.observe_reward_and_step(
                &ctx_b,
                &ctx_b,
                -0.7,
                0.1,
                false,
                4_500 + i * 1_000,
            );
        }
        suite.tool_router.record_distill_sample(
            &ctx_a,
            "帮我瞅瞅今天磁盘还剩几成",
            Some("inspect_host"),
            15_000,
        );
        suite.tool_router.record_distill_sample(
            &ctx_b,
            "搜一下最新开源模型榜单",
            Some("search_web"),
            16_000,
        );

        let before = serde_json::to_value(&suite).unwrap();
        let report = suite.run_sleep_consolidation(None, 20_000);
        assert_eq!(report.cycle_index, 1);
        assert_eq!(report.modules.len(), 3);
        assert!(report.modules.iter().all(|m| !m.promoted));
        assert!(suite.sleep_candidates.is_some());
        let after = serde_json::to_value(&suite).unwrap();
        for (key, value) in before.as_object().unwrap() {
            if key != "sleep_cycles" && key != "last_sleep_report" && key != "sleep_candidates" {
                assert_eq!(value, &after[key], "现役 {key} 被训练覆盖");
            }
        }
    }
}
