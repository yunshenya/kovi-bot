// SPDX-License-Identifier: GPL-3.0-only
//! 连续感知行动环主引擎（`ContinuousAgent`）与三层决策架构闭环。
//!
//! - **Layer 0（反射与硬规则，微秒级）**：三类反射（直呼、主人私聊、紧急停止/撤权）、
//!   事件去重、代次围栏、特权 Grant、配额/安静时段/旁白拦截，永远最先跑且不可覆盖；
//! - **Layer 1（基底节习惯网，CPU 毫秒级）**：从完整未读窗口提取结构特征，输出 6 维动作分布、
//!   自信度与熟悉度，按 4 条仲裁规则裁决自主执行或升级 Layer 2，并对 5%–10% 随机抽检做漂移复评；
//! - **Layer 2（前额叶深思，大模型）**：支持真正“先内部认知（0–2 步）回填证据，再产出外部动作（0–1 步）”
//!   的同步/异步微循环，并通过空间事件版本围栏作废长耗时思考期间产生的过时提案。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use yunxi_contracts::identity::{
    AgentId, GenerationFence, GrantLedger, PlatformKind, Principal, PrincipalId, PrincipalRole,
    RelationshipStore, Space, SpaceId, SpaceKind,
};

use super::action::{
    CognitiveExecutor, CognitiveStep, DispatchContext, DispatchOutcome, DispatchRejection,
    EvidenceItem, ExternalAction, HardConstraintConfig, HardConstraintDispatcher,
    InMemoryCognitiveExecutor, InternalAction, MAX_INTERNAL_ACTIONS_PER_THOUGHT, ThoughtProposal,
};
use super::habit::{
    ArbitrationConfig, ArbitrationDecision, AuditSampler, CalibratedRuleHabit, DistillationConsent,
    DistillationFeedback, DistillationSource, EscalationReason, HABIT_ACTION_COUNT,
    HABIT_FEATURE_DIM, HabitAction, HabitAuditRecord, HabitAuditStats, HabitFeatures, HabitOutput,
    HabitPolicy, HabitTrustState, ProceduralCacheConfig, ProceduralKind, ProceduralMemoryCache,
    SelfDistillationBuffer, TURN_TOKEN_DIM, arbitrate_with_trust,
};
use super::scheduler::{
    PerceptionEvent, ReflexKind, SchedulerConfig, SpaceRuntimeState, TriggerReason,
};
use super::self_state::{AttentionFocus, GlobalSelfState, SelfEvent};
use super::situation_card::{CardInput, MemoryBlurb, SituationCard, render_situation_card};

const MAX_DEDUP_ENTRIES: usize = 128;
const MAX_AUDIT_LOG_ENTRIES: usize = 256;
const MAX_TRACE_ENTRIES: usize = 256;
const MAX_REFLEX_SAMPLES: usize = 256;
const PREVIEW_CHARS: usize = 192;

/// 标记每条执行轨迹由哪一层决策架构产出。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionLayer {
    Layer0Reflex,
    Layer1Habit,
    Layer2Deliberation,
}

/// 同步单步思考器接口：兼容离线脚本回放与基础测试。
pub trait Thinker {
    fn think(
        &mut self,
        card: &SituationCard,
        space: &Space,
        trigger: &TriggerReason,
    ) -> ThoughtProposal;
}

/// 真正「先查后说」的同步多步思考器：先执行 0–2 步内部认知拿到 `EvidenceItem`，再决定外部动作。
pub trait MultiStepThinker {
    fn next_step(
        &mut self,
        card: &SituationCard,
        space: &Space,
        trigger: &TriggerReason,
        evidence: &[EvidenceItem],
        step_index: usize,
    ) -> CognitiveStep;
}

/// 异步多步思考器接口（纯 `std::future::Future`，不引入重型异步运行时依赖）。
pub trait AsyncMultiStepThinker {
    fn next_step_async<'a>(
        &'a mut self,
        card: &'a SituationCard,
        space: &'a Space,
        trigger: &'a TriggerReason,
        evidence: &'a [EvidenceItem],
        step_index: usize,
    ) -> impl Future<Output = CognitiveStep> + 'a;
}

/// 测试与回放用脚本化思考器：按顺序返回预设提案，用完默认沉默。
#[derive(Default)]
pub struct ScriptedThinker {
    queue: VecDeque<ThoughtProposal>,
}

impl ScriptedThinker {
    pub fn new(proposals: Vec<ThoughtProposal>) -> Self {
        Self {
            queue: proposals.into(),
        }
    }

    pub fn push(&mut self, proposal: ThoughtProposal) {
        self.queue.push_back(proposal);
    }
}

impl Thinker for ScriptedThinker {
    fn think(
        &mut self,
        _card: &SituationCard,
        _space: &Space,
        _trigger: &TriggerReason,
    ) -> ThoughtProposal {
        self.queue.pop_front().unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContinuousConfig {
    /// 使用真实平台时，动作到达目标平台后才累计发言、冷落和学习证据。
    #[serde(default)]
    pub ack_platform: Option<PlatformKind>,
    #[serde(default)]
    pub ack_outreach: bool,
    pub scheduler: SchedulerConfig,
    pub constraints: HardConstraintConfig,
    pub arbitration: ArbitrationConfig,
    pub procedural_cache: ProceduralCacheConfig,
    pub distillation_source: DistillationSource,
    pub distillation_consent: DistillationConsent,
    /// 主人明确纠正后该空间自主习惯立即失效的冷却时长（默认 30 分钟）。
    pub owner_correction_cooldown_ms: i64,
    /// Layer 0 事件去重时间窗（毫秒），拦截网关重推的完全相同消息。
    pub dedup_window_ms: i64,
    /// 异步/长耗时思考期间，若非直呼群聊新增消息数达到该阈值，则将旧提案作废重评。
    pub stale_burst_threshold: u64,
}

impl Default for ContinuousConfig {
    fn default() -> Self {
        Self {
            scheduler: SchedulerConfig::default(),
            ack_platform: None,
            ack_outreach: false,
            constraints: HardConstraintConfig::default(),
            arbitration: ArbitrationConfig::default(),
            procedural_cache: ProceduralCacheConfig::default(),
            distillation_source: DistillationSource::SyntheticOrShadow,
            distillation_consent: DistillationConsent::default(),
            owner_correction_cooldown_ms: 30 * 60_000,
            dedup_window_ms: 5_000,
            stale_burst_threshold: 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoopTraceEntry {
    pub at_ms: i64,
    pub space_id: SpaceId,
    pub decision_layer: DecisionLayer,
    pub trigger: TriggerReason,
    pub card_chars: usize,
    pub card_preview: String,
    pub evidence_used: Vec<EvidenceItem>,
    pub outcome: DispatchOutcome,
    pub reflex_latency_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LoopMetrics {
    pub events_observed: u64,
    pub dedup_dropped: u64,
    pub layer1_evaluations: u64,
    pub layer1_autonomous: u64,
    pub layer1_reacts: u64,
    pub layer1_cached_acks: u64,
    pub layer1_recalls: u64,
    pub habit_invalidations: u64,
    pub distillation_samples_recorded: u64,
    pub distillation_feedback_backfilled: u64,
    pub rule1_escalations: u64,
    pub rule2_escalations: u64,
    pub rule3_escalations: u64,
    #[serde(default, alias = "rule4_audit_escalations")]
    pub rule4_audit_samples: u64,
    pub glances_ignored: u64,
    pub glances_waited: u64,
    pub thoughts_run: u64,
    pub external_speaks: u64,
    pub external_reacts: u64,
    pub external_domain_tools: u64,
    pub internal_actions_executed: u64,
    pub hard_rejections: u64,
    pub stale_thoughts_superseded: u64,
    pub max_card_chars: usize,
    /// 最近的精确值供小样本影子回放使用。长期分布只记桶，不保留原始序列。
    pub reflex_latencies_ms: VecDeque<i64>,
    #[serde(default)]
    pub reflex_latency: super::latency::LatencyHistogram,
}

impl LoopMetrics {
    fn record_reflex(&mut self, latency_ms: i64) {
        let latency_ms = latency_ms.max(0);
        if self.reflex_latencies_ms.len() >= MAX_REFLEX_SAMPLES {
            self.reflex_latencies_ms.pop_front();
        }
        self.reflex_latencies_ms.push_back(latency_ms);
        self.reflex_latency
            .record_us((latency_ms as u64).saturating_mul(1_000));
    }

    /// Layer 1 自主消化比例（衡量省去大模型调用的效率）。
    pub fn layer1_offload_rate(&self) -> f64 {
        if self.layer1_evaluations == 0 {
            0.0
        } else {
            self.layer1_autonomous as f64 / self.layer1_evaluations as f64
        }
    }
}

/// 规则 4 抽检复评所需的上下文快照。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingAuditContext {
    pub space_id: SpaceId,
    pub at_ms: i64,
    pub proposed_action: HabitAction,
    pub habit_confidence: f64,
    pub habit_familiarity: f64,
    pub feature_vector: [f32; HABIT_FEATURE_DIM],
}

/// 已通过 Layer 0 / Layer 1 排期仲裁、可移出会话锁交由 Layer 2 异步执行的思考工单。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PreparedThought {
    pub generation: u64,
    pub space_id: SpaceId,
    pub space: Space,
    pub last_actor: Option<Principal>,
    pub started_event_version: u64,
    /// 与工单一起冻结。提交水位不得覆盖锁外推理期间新到的消息。
    #[serde(default)]
    pub through_seq: u64,
    #[serde(default)]
    pub input_text: String,
    pub started_at_ms: i64,
    pub trigger: TriggerReason,
    pub card: SituationCard,
    pub feature_vector: [f32; HABIT_FEATURE_DIM],
    #[serde(default)]
    pub turn_sequence: Vec<[f32; TURN_TOKEN_DIM]>,
    pub layer1_probs: Option<[f64; HABIT_ACTION_COUNT]>,
    /// 仅用于记录本轮私聊的判断。不能替代原始的身份和触发器。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_turn_reason: Option<String>,
    pub cue_tag: Option<String>,
}

/// 跨越平台回执边界的最小上下文。不保存情境卡、证据、正文或模型草稿。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeliveryEvidence {
    actor: Option<PrincipalId>,
    version: u64,
    cue_tag: Option<String>,
    sample: Option<DeliverySample>,
}

impl DeliveryEvidence {
    pub fn revoke_sample(&mut self) -> bool {
        self.sample.take().is_some()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DeliverySample {
    feature_vector: [f32; HABIT_FEATURE_DIM],
    sequence: Vec<[f32; TURN_TOKEN_DIM]>,
    probs: Option<[f64; HABIT_ACTION_COUNT]>,
    action: HabitAction,
}

pub struct ContinuousAgent<P: HabitPolicy = CalibratedRuleHabit> {
    pub agent_id: AgentId,
    pub generation: u64,
    pub fence: GenerationFence,
    pub grants: GrantLedger,
    pub self_state: GlobalSelfState,
    pub relationships: RelationshipStore,
    pub spaces: BTreeMap<SpaceId, SpaceRuntimeState>,
    pub memories: BTreeMap<SpaceId, Vec<MemoryBlurb>>,
    pub cfg: ContinuousConfig,
    pub dispatcher: HardConstraintDispatcher,
    pub habit_policy: P,
    pub procedural_cache: ProceduralMemoryCache,
    pub habit_trust: HabitTrustState,
    pub distillation: SelfDistillationBuffer,
    pub audit_sampler: AuditSampler,
    pub audit_stats: HabitAuditStats,
    pub audit_log: VecDeque<HabitAuditRecord>,
    // 临时队列至多 32 条，只含匿名结构特征。绝不加入业务快照、记忆、训练或恢复重试。
    pending_audits: VecDeque<PendingAuditContext>,
    pub halted: bool,
    pub halt_reason: Option<String>,
    /// 短期诊断副本，返回给决策调用者的原始轨迹不受裁剪。
    pub trace: VecDeque<LoopTraceEntry>,
    pub metrics: LoopMetrics,
    /// Layer 0 事件去重窗口 `(fnv64_fingerprint, occurred_at_ms)`。
    recent_event_fingerprints: VecDeque<(u64, i64)>,
    /// 记录最后一次直呼事件的时间，用于统计反射首答时延。
    last_reflex_event_ms: BTreeMap<SpaceId, i64>,
}

impl ContinuousAgent<CalibratedRuleHabit> {
    pub fn new(agent_id: AgentId, generation: u64, now_ms: i64, cfg: ContinuousConfig) -> Self {
        Self::with_habit(
            agent_id,
            generation,
            now_ms,
            cfg,
            CalibratedRuleHabit::default(),
        )
    }
}

impl<P: HabitPolicy> ContinuousAgent<P> {
    pub fn with_habit(
        agent_id: AgentId,
        generation: u64,
        now_ms: i64,
        cfg: ContinuousConfig,
        habit_policy: P,
    ) -> Self {
        let fence = GenerationFence::new(agent_id.clone(), generation);
        let dispatcher = HardConstraintDispatcher::new(cfg.constraints.clone());
        let audit_sampler = AuditSampler::new(cfg.arbitration.audit_rng_seed);
        Self {
            agent_id,
            generation,
            fence,
            grants: GrantLedger::default(),
            self_state: GlobalSelfState::new(now_ms),
            relationships: RelationshipStore::default(),
            spaces: BTreeMap::new(),
            memories: BTreeMap::new(),
            cfg,
            dispatcher,
            habit_policy,
            procedural_cache: ProceduralMemoryCache::default(),
            habit_trust: HabitTrustState::default(),
            distillation: SelfDistillationBuffer::default(),
            audit_sampler,
            audit_stats: HabitAuditStats::default(),
            audit_log: VecDeque::new(),
            pending_audits: VecDeque::new(),
            halted: false,
            halt_reason: None,
            trace: VecDeque::new(),
            metrics: LoopMetrics::default(),
            recent_event_fingerprints: VecDeque::new(),
            last_reflex_event_ms: BTreeMap::new(),
        }
    }

    fn record_trace(&mut self, entry: &LoopTraceEntry) {
        fn clip(s: &mut String) {
            if let Some((end, _)) = s.char_indices().nth(PREVIEW_CHARS) {
                *s = s[..end].to_owned();
            }
        }
        if self.trace.len() >= MAX_TRACE_ENTRIES {
            self.trace.pop_front();
        }
        let mut recent = entry.clone();
        clip(&mut recent.card_preview);
        // 调试记录不保留检索正文和工具负载。投递与监督仍然使用原始 entry。
        recent.evidence_used.clear();
        match &mut recent.trigger {
            TriggerReason::GlanceEngaged(s)
            | TriggerReason::McStateDiff(s)
            | TriggerReason::GoalDue(s)
            | TriggerReason::ActionReceipt(s)
            | TriggerReason::HabitEscalated { detail: s, .. } => clip(s),
            TriggerReason::Reflex(_) | TriggerReason::IdleOpenGoal => {}
        }
        for action in &mut recent.outcome.accepted_internal {
            match action {
                InternalAction::JotNote { text: s, .. }
                | InternalAction::RecallMemory { query: s }
                | InternalAction::SearchInfo { query: s } => clip(s),
                InternalAction::ResolveNote { .. } => {}
            }
        }
        match &mut recent.outcome.accepted_external {
            ExternalAction::Say { text, .. } => clip(text),
            ExternalAction::React { detail, .. } => clip(detail),
            ExternalAction::Wait { reason, .. } => clip(reason),
            ExternalAction::DomainTool { tool, payload, .. } => {
                clip(tool);
                *payload = String::new();
            }
            ExternalAction::Silent => {}
        }
        self.trace.push_back(recent);
    }

    pub fn awaits_receipt(&self, space: &Space, trigger: &TriggerReason) -> bool {
        self.cfg.ack_platform == Some(space.platform)
            || (self.cfg.ack_outreach
                && space.kind == SpaceKind::DirectMessage
                && matches!(
                    trigger,
                    TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
                ))
    }

    pub fn delivery_evidence(
        &self,
        prep: &PreparedThought,
        proposal: &ThoughtProposal,
    ) -> Option<DeliveryEvidence> {
        if !self.awaits_receipt(&prep.space, &prep.trigger)
            || !matches!(
                proposal.external,
                ExternalAction::Say { .. } | ExternalAction::React { .. }
            )
        {
            return None;
        }
        let allowed = self
            .cfg
            .distillation_consent
            .allows(self.cfg.distillation_source, &prep.space_id);
        Some(DeliveryEvidence {
            actor: prep.last_actor.as_ref().map(|a| a.id.clone()),
            version: prep.started_event_version,
            cue_tag: if matches!(
                prep.trigger,
                TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
            ) {
                None
            } else {
                prep.cue_tag.clone()
            },
            sample: allowed.then(|| DeliverySample {
                feature_vector: prep.feature_vector,
                sequence: prep.turn_sequence.clone(),
                probs: prep.layer1_probs,
                action: HabitAction::from_layer2_outcome(&proposal.internal, &proposal.external),
            }),
        })
    }

    /// 只由持久发件箱首次结算调用。迟到回执不接管后续轮次的等待对象或反馈样本。
    pub fn confirm_delivery(
        &mut self,
        entry: &LoopTraceEntry,
        evidence: Option<DeliveryEvidence>,
        current: bool,
    ) -> Option<u64> {
        let space = &entry.space_id;
        let st = self.spaces.get_mut(space)?;
        let now = entry.at_ms;
        let layer1 = entry.decision_layer == DecisionLayer::Layer1Habit;
        let direct = entry.trigger.is_direct_reflex();
        let current = current
            && evidence
                .as_ref()
                .is_none_or(|e| e.version == st.event_version);
        match &entry.outcome.accepted_external {
            ExternalAction::Say { text, .. } => {
                self.metrics.external_speaks += 1;
                if layer1 {
                    self.metrics.layer1_cached_acks += 1;
                }
                // 历史对账仍记入送达统计，不能当成当前对话末尾的一条新发言。
                if current {
                    st.push_line("芸汐".into(), true, text.clone(), now);
                    st.quiet_streak = 0;
                    if let Some(ev) = evidence.as_ref() {
                        st.waiting_reply_from = ev.actor.clone();
                        if let (Some(actor), Some(tag)) = (&ev.actor, &ev.cue_tag) {
                            let _ = self.procedural_cache.learn_from_self_output(
                                space,
                                actor,
                                tag,
                                ProceduralKind::ShortAck,
                                text,
                                now,
                                &self.cfg.procedural_cache,
                            );
                        }
                    }
                    if st.space.kind == SpaceKind::DirectMessage
                        && matches!(
                            entry.trigger,
                            TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
                        )
                    {
                        st.unanswered_outreach_streak =
                            st.unanswered_outreach_streak.saturating_add(1);
                    }
                    if direct && let Some(ms) = self.last_reflex_event_ms.remove(space) {
                        self.metrics.record_reflex(now.saturating_sub(ms));
                    }
                }
                if !layer1 {
                    self.self_state.apply_event(
                        SelfEvent::SpokeExternally {
                            chars: text.chars().count(),
                        },
                        st.space.platform,
                        now,
                    );
                }
            }
            ExternalAction::React { detail, .. } => {
                self.metrics.external_reacts += 1;
                if layer1 {
                    self.metrics.layer1_reacts += 1;
                }
                if current {
                    st.push_line("芸汐".into(), true, format!("[互动:{detail}]"), now);
                }
            }
            _ => return None,
        }
        st.last_self_speak_ms = Some(now);
        if st.space.kind == SpaceKind::Group && !direct {
            st.unaddressed_speak_timestamps.push_back(now);
        }
        let sample = evidence.filter(|_| current)?.sample?;
        let id = self.distillation.record_with_sequence(
            space,
            self.cfg.distillation_source,
            &self.cfg.distillation_consent,
            sample.feature_vector,
            sample.sequence,
            sample.probs,
            sample.action,
            false,
            now,
        )?;
        self.metrics.distillation_samples_recorded += 1;
        Some(id)
    }

    pub fn take_audits(&mut self) -> VecDeque<PendingAuditContext> {
        std::mem::take(&mut self.pending_audits)
    }

    /// 记录独立的动作分类，不得改变业务信任、排期、时钟或策略。
    pub fn finish_audit(&mut self, audit: PendingAuditContext, llm_action: HabitAction) {
        if !self
            .cfg
            .distillation_consent
            .allows(self.cfg.distillation_source, &audit.space_id)
            || !self.spaces.contains_key(&audit.space_id)
        {
            return;
        }
        let agreed = llm_action == audit.proposed_action;
        self.audit_stats.record(agreed);
        if self.audit_log.len() >= MAX_AUDIT_LOG_ENTRIES {
            self.audit_log.pop_front();
        }
        self.audit_log.push_back(HabitAuditRecord {
            at_ms: audit.at_ms,
            space_id: audit.space_id,
            habit_action: audit.proposed_action,
            habit_confidence: audit.habit_confidence,
            habit_familiarity: audit.habit_familiarity,
            llm_action,
            agreed,
            feature_vector: audit.feature_vector,
        });
    }

    pub fn purge_space(&mut self, id: &SpaceId) {
        self.spaces.remove(id);
        self.memories.remove(id);
        self.last_reflex_event_ms.remove(id);
        self.grants.purge_space(id);
        self.relationships.purge_space(id);
        self.self_state
            .notes
            .retain(|n| n.space_id.as_ref() != Some(id));
        self.trace.retain(|t| &t.space_id != id);
        self.audit_log.retain(|t| &t.space_id != id);
        self.pending_audits.retain(|v| &v.space_id != id);
        self.procedural_cache.purge_space(id);
        self.habit_trust.spaces.remove(id);
        self.distillation.purge_space(id);
    }

    pub fn register_space(&mut self, space: Space) {
        self.spaces
            .entry(space.id.clone())
            .or_insert_with(|| SpaceRuntimeState::new(space));
    }

    pub fn add_memory(&mut self, space_id: SpaceId, blurb: MemoryBlurb) {
        self.memories.entry(space_id).or_default().push(blurb);
    }

    pub fn set_open_goal(&mut self, space_id: &SpaceId, goal: Option<String>, now_ms: i64) {
        if let Some(st) = self.spaces.get_mut(space_id) {
            st.open_goal = goal.clone();
            if goal.is_some() && st.pending_due_at_ms.is_none() {
                st.pending_due_at_ms = Some(now_ms + st.next_idle_gap_ms(&self.cfg.scheduler));
                st.pending_trigger = Some(TriggerReason::IdleOpenGoal);
            }
        }
    }

    pub fn drift_alert(&self) -> bool {
        self.audit_stats.drift_alert(&self.cfg.arbitration)
    }

    fn is_duplicate_message(
        &mut self,
        space_id: &SpaceId,
        principal_id: &str,
        text: &str,
        mentioned_self: bool,
        quoted_self: bool,
        occurred_at_ms: i64,
    ) -> bool {
        if self.cfg.dedup_window_ms <= 0 {
            return false;
        }
        while let Some(&(_, seen_at)) = self.recent_event_fingerprints.front() {
            if occurred_at_ms.saturating_sub(seen_at) > self.cfg.dedup_window_ms {
                self.recent_event_fingerprints.pop_front();
            } else {
                break;
            }
        }
        let fp = message_fingerprint(space_id, principal_id, text, mentioned_self, quoted_self);
        let duplicate = self.recent_event_fingerprints.iter().any(|&(seen_fp, ts)| {
            seen_fp == fp && occurred_at_ms >= ts && occurred_at_ms - ts <= self.cfg.dedup_window_ms
        });
        if duplicate {
            return true;
        }
        if self.recent_event_fingerprints.len() >= MAX_DEDUP_ENTRIES {
            self.recent_event_fingerprints.pop_front();
        }
        self.recent_event_fingerprints
            .push_back((fp, occurred_at_ms));
        false
    }

    /// Layer 0 吸收一条世界观测事件：微秒级去重、即时安全反射、更新状态并按规则排期。
    pub fn observe(&mut self, event: PerceptionEvent) {
        self.metrics.events_observed += 1;
        let now_ms = event.occurred_at_ms();
        self.self_state.prune_notes(now_ms);

        match event {
            PerceptionEvent::EmergencyStop { reason, .. } => {
                // Layer 0 第三类反射：即时路径，不经模型，立即清空所有待执行排期。
                self.halted = true;
                self.halt_reason = Some(reason);
                for st in self.spaces.values_mut() {
                    st.pending_due_at_ms = None;
                    st.pending_trigger = None;
                }
            }
            PerceptionEvent::RevokeGrant {
                grant_id,
                occurred_at_ms,
            } => {
                self.grants.revoke(&grant_id, occurred_at_ms);
            }
            PerceptionEvent::OwnerCorrection {
                space_id,
                cue_tag,
                reason,
                occurred_at_ms,
            } => {
                // 主人明确纠正：立即令相关自主习惯与程序性记忆缓存失效，不等重训或攒满抽检。
                self.habit_trust.invalidate_immediately(
                    space_id.as_ref(),
                    reason,
                    self.cfg.owner_correction_cooldown_ms,
                    occurred_at_ms,
                );
                let _ = self
                    .procedural_cache
                    .invalidate(space_id.as_ref(), cue_tag.as_deref());
                self.metrics.habit_invalidations += 1;
                if let Some(sid) = &space_id {
                    let _ = self.distillation.backfill_feedback(
                        sid,
                        DistillationFeedback::OwnerCorrected,
                        occurred_at_ms,
                        self.cfg.distillation_source,
                        &self.cfg.distillation_consent,
                    );
                    self.metrics.distillation_feedback_backfilled =
                        self.distillation.feedback_backfilled_total;
                }
            }
            PerceptionEvent::Message {
                space_id,
                principal,
                text,
                mentioned_self,
                quoted_self,
                has_media,
                occurred_at_ms,
            } => {
                if self.halted {
                    return;
                }
                // Layer 0 去重：网关重推的完全相同非自身消息立即丢弃。
                if principal.role != PrincipalRole::SelfActor
                    && self.is_duplicate_message(
                        &space_id,
                        &principal.id.0,
                        &text,
                        mentioned_self,
                        quoted_self,
                        occurred_at_ms,
                    )
                {
                    self.metrics.dedup_dropped += 1;
                    return;
                }
                let Some(st) = self.spaces.get_mut(&space_id) else {
                    return;
                };
                st.quiet_streak = 0;
                st.push_line_with_address(
                    principal.callable_name.clone(),
                    principal.role == PrincipalRole::SelfActor,
                    text.clone(),
                    mentioned_self,
                    quoted_self,
                    occurred_at_ms,
                );
                if principal.role == PrincipalRole::SelfActor {
                    return;
                }
                if let Some(line) = st.recent_lines.back_mut() {
                    line.speaker_id = Some(principal.id.clone());
                    line.has_media = has_media;
                }
                st.event_version = st.event_version.saturating_add(1);
                st.note_peer(principal.clone());

                // 主人发来消息：清零主动私聊连续未回复计数，刷新全局注意力焦点。
                let is_owner_dm = st.space.kind == SpaceKind::DirectMessage
                    && principal.role == PrincipalRole::Owner;
                let is_do_not_reply = super::social_perception_net::explicit_stop_request(&text);
                let complaint = super::social_perception_net::explicit_complaint(&text);
                if is_do_not_reply {
                    st.waiting_reply_from = None;
                }
                if is_owner_dm && !is_do_not_reply && !complaint {
                    st.unanswered_outreach_streak = 0;
                    self.self_state.focus = AttentionFocus::OwnerDm {
                        until_ms: occurred_at_ms + 3 * 60_000,
                    };
                    self.self_state.apply_event(
                        SelfEvent::OwnerWarmReply,
                        PlatformKind::Qq,
                        occurred_at_ms,
                    );
                }

                // 由 804 参数 `NeuralSocialSignalNet` 识别主人纠偏与群友嫌吵（委婉表达与多语言通用，取代写死词表）。
                let social_sig = super::social_perception_net::shared_social_cortex()
                    .read()
                    .map(|c| c.predict_social_signals(&text))
                    .unwrap_or(super::social_perception_net::SocialSignalScores {
                        owner_correction: 0.0,
                        annoyed_noisy: 0.0,
                        cheer: 0.0,
                        friendly_ack: 0.0,
                        do_not_reply: 0.0,
                    });
                let is_owner_correction = principal.role == PrincipalRole::Owner
                    && complaint
                    && social_sig.owner_correction >= 0.70;
                let is_scolding = complaint && social_sig.annoyed_noisy >= 0.72;

                // 检测双向接话并更新跨空间关系熟络度（嫌吵/纠正绝不算友好接话）。
                if !is_scolding
                    && !is_owner_correction
                    && st.waiting_reply_from.as_ref() == Some(&principal.id)
                    && st
                        .last_self_speak_ms
                        .is_some_and(|t| occurred_at_ms - t <= 5 * 60_000)
                {
                    let short = !has_media && text.chars().count() <= 12;
                    let rel = self
                        .relationships
                        .get_or_create(principal.id.clone(), occurred_at_ms);
                    rel.record_reciprocal_exchange(&space_id, short, 0.14, occurred_at_ms);
                    st.waiting_reply_from = None;
                    if !is_owner_dm {
                        self.self_state.apply_event(
                            SelfEvent::FriendlyExchange,
                            st.space.platform,
                            occurred_at_ms,
                        );
                    }
                    self.habit_trust
                        .calm_volatility(&space_id, 0.85, occurred_at_ms);
                    let _ = self.distillation.backfill_feedback(
                        &space_id,
                        DistillationFeedback::PositiveReciprocal,
                        occurred_at_ms,
                        self.cfg.distillation_source,
                        &self.cfg.distillation_consent,
                    );
                    self.metrics.distillation_feedback_backfilled =
                        self.distillation.feedback_backfilled_total;
                }

                // 主人明确纠正短语 → 立即使当前空间自主习惯与程序性缓存失效，不等重训。
                if is_owner_correction {
                    st.waiting_reply_from = None;
                    self.habit_trust.invalidate_immediately(
                        Some(&space_id),
                        "主人发言明确纠正",
                        self.cfg.owner_correction_cooldown_ms,
                        occurred_at_ms,
                    );
                    let _ = self.procedural_cache.invalidate(Some(&space_id), None);
                    self.metrics.habit_invalidations += 1;
                    let _ = self.distillation.backfill_feedback(
                        &space_id,
                        DistillationFeedback::OwnerCorrected,
                        occurred_at_ms,
                        self.cfg.distillation_source,
                        &self.cfg.distillation_consent,
                    );
                    self.metrics.distillation_feedback_backfilled =
                        self.distillation.feedback_backfilled_total;
                }

                // 被明确嫌吵 → 更新情绪惯性、关系降温、拉高波动率并回填自蒸馏负反馈。
                if is_scolding {
                    st.waiting_reply_from = None;
                    self.self_state.apply_event(
                        SelfEvent::ToldTooNoisy,
                        st.space.platform,
                        occurred_at_ms,
                    );
                    let rel = self
                        .relationships
                        .get_or_create(principal.id.clone(), occurred_at_ms);
                    rel.record_cold_shoulder(0.45, occurred_at_ms);
                    self.habit_trust
                        .bump_volatility(&space_id, 0.50, occurred_at_ms);
                    let _ = self.procedural_cache.invalidate(Some(&space_id), None);
                    let _ = self.distillation.backfill_feedback(
                        &space_id,
                        DistillationFeedback::ToldTooNoisy,
                        occurred_at_ms,
                        self.cfg.distillation_source,
                        &self.cfg.distillation_consent,
                    );
                    self.metrics.distillation_feedback_backfilled =
                        self.distillation.feedback_backfilled_total;
                }

                // Layer 0 排期：前两类反射绕过最小间隔（≤1s）；
                // 若对方明确表达止话/别回复（明确祈使句，无论私聊还是群聊），
                // 或在群聊里被明确嫌吵/刷屏且非直呼追问，立即收声退让（0 次大模型调用）；
                // 若对方明显话只说了一半（如“芸汐，等一下那个路口……”且无问号），
                // 不抢跑打断，让 Layer 1 先走 WaitMore 等对方把后半句说完。
                let is_dangling_pause = super::scheduler::SemanticRuleGlance::looks_dangling(&text)
                    && !text.contains('?')
                    && !text.contains('？');
                if is_do_not_reply
                    || (is_scolding && !is_owner_dm && !mentioned_self && !quoted_self)
                {
                    st.pending_due_at_ms = None;
                    st.pending_trigger = None;
                    st.advance_watermark();
                } else if is_owner_dm && !is_dangling_pause {
                    let due = occurred_at_ms + self.cfg.scheduler.reflex_delay_ms;
                    st.pending_due_at_ms = Some(due);
                    st.pending_trigger =
                        Some(TriggerReason::Reflex(ReflexKind::OwnerDirectMessage));
                    self.last_reflex_event_ms.insert(space_id, occurred_at_ms);
                } else if (mentioned_self || quoted_self) && !is_dangling_pause {
                    let due = occurred_at_ms + self.cfg.scheduler.reflex_delay_ms;
                    st.pending_due_at_ms = Some(due);
                    st.pending_trigger = Some(TriggerReason::Reflex(ReflexKind::DirectAddress));
                    self.last_reflex_event_ms.insert(space_id, occurred_at_ms);
                } else if is_dangling_pause {
                    st.pending_due_at_ms =
                        Some(occurred_at_ms + self.cfg.scheduler.quiet_debounce_ms);
                    st.pending_trigger = None; // 交 Layer 1 触发 WaitMore 静等补完
                } else {
                    // 若已经有更急的反射待发，不降级覆盖。
                    let already_reflex = st
                        .pending_trigger
                        .as_ref()
                        .is_some_and(TriggerReason::is_direct_reflex);
                    if !already_reflex {
                        let recent_burst = st.unread_lines().len() >= 3;
                        let debounce = if recent_burst {
                            self.cfg.scheduler.active_debounce_ms
                        } else {
                            self.cfg.scheduler.quiet_debounce_ms
                        };
                        st.pending_due_at_ms = Some(occurred_at_ms + debounce);
                        st.pending_trigger = None; // 到点先走 Layer 1 基底节习惯网
                    } else {
                        // 同一发言人在反射待发前紧接着补发第二句（如“芸汐”+“帮我看下磁盘”），
                        // 顺延一小段防抖窗把连发消息自然合为一次思考与一次回复。
                        st.pending_due_at_ms =
                            Some(occurred_at_ms + self.cfg.scheduler.reflex_delay_ms.max(600));
                    }
                }
            }
            PerceptionEvent::McTick {
                space_id,
                hp,
                food,
                danger,
                summary,
                goal_progress,
                occurred_at_ms,
            } => {
                if self.halted {
                    return;
                }
                self.self_state.apply_event(
                    SelfEvent::McIncident {
                        summary: summary.clone(),
                        scary: danger || hp <= 8,
                    },
                    PlatformKind::Minecraft,
                    occurred_at_ms,
                );
                if let Some(st) = self.spaces.get_mut(&space_id) {
                    st.push_line(
                        "MC状态".into(),
                        false,
                        format!("血{hp}/20 饿{food}/20｜{summary}"),
                        occurred_at_ms,
                    );
                    st.event_version = st.event_version.saturating_add(1);
                    if let Some(gp) = goal_progress {
                        st.open_goal = Some(gp);
                    }
                    let delay = if danger { 300 } else { 1_000 };
                    st.pending_due_at_ms = Some(occurred_at_ms + delay);
                    st.pending_trigger = Some(TriggerReason::McStateDiff(summary));
                }
            }
            PerceptionEvent::PresenceChanged {
                space_id,
                summary,
                occurred_at_ms,
            } => {
                if let Some(st) = self.spaces.get_mut(&space_id) {
                    st.push_line("系统".into(), false, summary, occurred_at_ms);
                }
            }
            PerceptionEvent::ActionReceipt {
                space_id,
                detail,
                ok,
                occurred_at_ms,
                ..
            } => {
                if !ok {
                    self.self_state.apply_event(
                        SelfEvent::ColdShouldered,
                        PlatformKind::Qq,
                        occurred_at_ms,
                    );
                    self.habit_trust
                        .bump_volatility(&space_id, 0.25, occurred_at_ms);
                    let _ = self.distillation.backfill_feedback(
                        &space_id,
                        DistillationFeedback::ReceiptFailed,
                        occurred_at_ms,
                        self.cfg.distillation_source,
                        &self.cfg.distillation_consent,
                    );
                    self.metrics.distillation_feedback_backfilled =
                        self.distillation.feedback_backfilled_total;
                }
                if let Some(st) = self.spaces.get_mut(&space_id) {
                    st.push_line("回执".into(), false, detail.clone(), occurred_at_ms);
                    if !self.halted {
                        st.pending_due_at_ms = Some(occurred_at_ms + 1_000);
                        st.pending_trigger = Some(TriggerReason::ActionReceipt(detail));
                    }
                }
            }
            PerceptionEvent::GoalDue {
                space_id,
                goal_summary,
                occurred_at_ms,
            } => {
                if let Some(st) = self.spaces.get_mut(&space_id) {
                    st.open_goal = Some(goal_summary.clone());
                    if !self.halted {
                        st.pending_due_at_ms = Some(occurred_at_ms);
                        st.pending_trigger = Some(TriggerReason::GoalDue(goal_summary));
                    }
                }
            }
        }
    }

    /// 将虚拟/真实时钟推进到 `now_ms`，使用同步单步 `Thinker` 运行三层决策闭环。
    pub fn advance_to<T: Thinker>(&mut self, now_ms: i64, thinker: &mut T) -> Vec<LoopTraceEntry> {
        let executor = InMemoryCognitiveExecutor::default();
        let (mut produced, prepared) = self.prepare_due_thoughts(now_ms, &executor);
        for prep in prepared {
            let proposal = thinker.think(&prep.card, &prep.space, &prep.trigger);
            if let Some(entry) = self.commit_prepared_thought(prep, proposal, Vec::new(), now_ms) {
                produced.push(entry);
            }
        }
        produced
    }

    /// 同步多步「先查后说」推进：每步内部动作真实调用 `CognitiveExecutor` 回填 `EvidenceItem`。
    pub fn advance_to_multistep<T: MultiStepThinker, E: CognitiveExecutor>(
        &mut self,
        now_ms: i64,
        thinker: &mut T,
        executor: &E,
    ) -> Vec<LoopTraceEntry> {
        let (mut produced, prepared) = self.prepare_due_thoughts(now_ms, executor);
        for prep in prepared {
            let memories = self
                .memories
                .get(&prep.space_id)
                .map_or(&[][..], Vec::as_slice)
                .to_vec();
            let (proposal, evidence) = run_multistep_loop(&prep, thinker, executor, &memories);
            if let Some(entry) = self.commit_prepared_thought(prep, proposal, evidence, now_ms) {
                produced.push(entry);
            }
        }
        produced
    }

    /// 异步多步「先查后说」推进：使用标准 `Future`，支持在真实异步运行时中非阻塞调用大模型。
    pub async fn advance_to_async<T: AsyncMultiStepThinker, E: CognitiveExecutor>(
        &mut self,
        now_ms: i64,
        thinker: &mut T,
        executor: &E,
    ) -> Vec<LoopTraceEntry> {
        let (mut produced, prepared) = self.prepare_due_thoughts(now_ms, executor);
        for prep in prepared {
            let memories = self
                .memories
                .get(&prep.space_id)
                .map_or(&[][..], Vec::as_slice)
                .to_vec();
            let (proposal, evidence) =
                run_async_multistep_loop(&prep, thinker, executor, &memories).await;
            if let Some(entry) = self.commit_prepared_thought(prep, proposal, evidence, now_ms) {
                produced.push(entry);
            }
        }
        produced
    }

    /// 在锁内快速执行 Layer 0 排期检查与 Layer 1 基底节习惯网+4条仲裁：
    /// - 自主消化的低后果动作当场返回轨迹（0 LLM token）；
    /// - 需要 Layer 2 深思的工单以 `PreparedThought` 返回，可在锁外执行慢思考再调用 `commit_prepared_thought`。
    pub fn prepare_due_thoughts<E: CognitiveExecutor>(
        &mut self,
        now_ms: i64,
        executor: &E,
    ) -> (Vec<LoopTraceEntry>, Vec<PreparedThought>) {
        let mut layer1_entries = Vec::new();
        let mut prepared = Vec::new();
        for (_, outcome) in self.prepare_due_turns(now_ms, executor) {
            match outcome {
                DueOutcome::None | DueOutcome::Glance { .. } => {}
                DueOutcome::Layer1Executed(entry) => layer1_entries.push(*entry),
                DueOutcome::Escalate(prep) => prepared.push(*prep),
            }
        }
        (layer1_entries, prepared)
    }

    /// 保留每个空间的实际仲裁结果，包括没有外部动作的等待与沉默。
    pub fn prepare_due_turns<E: CognitiveExecutor>(
        &mut self,
        now_ms: i64,
        executor: &E,
    ) -> Vec<(SpaceId, DueOutcome)> {
        if self.halted {
            return Vec::new();
        }
        self.self_state.prune_notes(now_ms);
        let due_spaces: Vec<SpaceId> = self
            .spaces
            .iter()
            .filter_map(|(id, st)| {
                st.pending_due_at_ms
                    .filter(|&due| due <= now_ms)
                    .map(|_| id.clone())
            })
            .collect();

        due_spaces
            .into_iter()
            .map(|id| {
                let outcome = self.evaluate_due_space(&id, now_ms, executor);
                (id, outcome)
            })
            .collect()
    }

    /// 调用方已为这个房间预留执行容量。未到期或停机时不消费触发器、消息和配额。
    pub fn prepare_due_space<E: CognitiveExecutor>(
        &mut self,
        space_id: &SpaceId,
        now_ms: i64,
        executor: &E,
    ) -> Option<DueOutcome> {
        if self.halted || self.spaces.get(space_id)?.pending_due_at_ms? > now_ms {
            return None;
        }
        self.self_state.prune_notes(now_ms);
        Some(self.evaluate_due_space(space_id, now_ms, executor))
    }

    fn evaluate_due_space<E: CognitiveExecutor>(
        &mut self,
        space_id: &SpaceId,
        now_ms: i64,
        executor: &E,
    ) -> DueOutcome {
        let Some(st) = self.spaces.get_mut(space_id) else {
            return DueOutcome::None;
        };
        st.prune_hourly(now_ms);
        let mut explicit_trigger = st.pending_trigger.take();
        if explicit_trigger.is_none()
            && let Some(line) = st.unread_lines().last()
            && super::scheduler::SemanticRuleGlance::looks_dangling(&line.text)
            && now_ms.saturating_sub(line.occurred_at_ms) >= super::scheduler::FRAGMENT_WAIT_MS
        {
            if st.space.kind == SpaceKind::DirectMessage
                && st
                    .last_actor
                    .as_ref()
                    .is_some_and(|a| a.role == PrincipalRole::Owner)
            {
                explicit_trigger = Some(TriggerReason::Reflex(ReflexKind::OwnerDirectMessage));
            } else if line.mentioned_self || line.quoted_self {
                explicit_trigger = Some(TriggerReason::Reflex(ReflexKind::DirectAddress));
            }
        }
        st.pending_due_at_ms = None;

        let is_reflex = explicit_trigger
            .as_ref()
            .is_some_and(TriggerReason::is_direct_reflex);

        // Layer 0 预算与最小思考间隔硬约束（反射不受限）。
        if !is_reflex {
            if st.thinks_last_hour() >= self.cfg.scheduler.max_thinks_per_hour {
                st.advance_watermark();
                return DueOutcome::None;
            }
            let (gap_mult, _) = if st.space.kind == SpaceKind::Group {
                self.self_state.focus.casual_group_damping(now_ms)
            } else {
                (1.0, 0.0)
            };
            let mut min_gap = (self.cfg.scheduler.min_think_gap_ms as f64 * gap_mult) as i64;
            // 只在双方已接上话时采用私聊攒窗。主动目标、未确认的答复和群聊保留原间隔。
            if explicit_trigger.is_none()
                && let Some(last) = st.last_think_at_ms
                && super::peer_dm::PrivateTurn::read(st)
                    .is_some_and(|turn| turn.answered_since(last))
            {
                min_gap = min_gap.min(self.cfg.scheduler.quiet_debounce_ms);
            }
            if let Some(last) = st.last_think_at_ms
                && now_ms - last < min_gap
            {
                st.pending_due_at_ms = Some(last + min_gap);
                st.pending_trigger = explicit_trigger;
                return DueOutcome::None;
            }
        }

        // 统一提取当前窗口结构化特征（供 Layer 1 仲裁与全量 Layer 2 自蒸馏共用）。
        let cues = self.habit_policy.affinity_cues();
        let features =
            HabitFeatures::extract(st, &self.self_state, &self.relationships, now_ms, cues);
        let default_cue_tag = features
            .window_has_reactable_cheer
            .then(|| "cheer".to_string());

        // 私聊直达仍保留身份、排期与授权。共享网络只能决定留白、继续等或交还原触发器。
        // 目标、群聊反射和无可用私聊模型的直达消息不经过普通习惯策略。
        let direct_turn = if is_reflex {
            self.habit_policy.private_turn(&features, st, now_ms)
        } else {
            None
        };
        let mut layer1_probs = None;
        let mut private_turn_reason = None;
        let mut cue_tag = default_cue_tag;
        let trigger = match (explicit_trigger, direct_turn) {
            (Some(t), None) => t,
            (direct, estimate) => {
                let output = estimate.unwrap_or_else(|| {
                    self.habit_policy.evaluate(
                        &features,
                        st,
                        &self.self_state,
                        &self.relationships,
                        now_ms,
                    )
                });
                layer1_probs = Some(output.probs);
                if output.cue_tag.is_some() {
                    cue_tag = output.cue_tag.clone();
                }
                self.metrics.layer1_evaluations += 1;

                match arbitrate_with_trust(
                    output,
                    &self.cfg.arbitration,
                    &self.habit_trust,
                    space_id,
                    now_ms,
                    &mut self.audit_sampler,
                ) {
                    ArbitrationDecision::Autonomous {
                        action,
                        output,
                        audit_requested,
                    } => {
                        self.metrics.layer1_autonomous += 1;
                        let audit = (audit_requested
                            && self
                                .cfg
                                .distillation_consent
                                .allows(self.cfg.distillation_source, space_id))
                        .then(|| PendingAuditContext {
                            at_ms: now_ms,
                            space_id: space_id.clone(),
                            proposed_action: action,
                            habit_confidence: output.confidence(),
                            habit_familiarity: output.familiarity,
                            feature_vector: features.dense_vector,
                        });
                        let result = self.execute_layer1_autonomous(
                            space_id, action, output, now_ms, executor, direct,
                        );
                        if let Some(job) = audit
                            && !matches!(&result, DueOutcome::None)
                            && !matches!(&result,DueOutcome::Layer1Executed(e) if e.outcome.rejection.is_some())
                        {
                            self.metrics.rule4_audit_samples += 1;
                            if self.pending_audits.len() < 32 {
                                self.pending_audits.push_back(job);
                            }
                        }
                        return result;
                    }
                    ArbitrationDecision::Escalate { reason, output } => {
                        let rule_num = match &reason {
                            EscalationReason::Rule1NeedsSpeechOrUnderstanding => {
                                self.metrics.rule1_escalations += 1;
                                1
                            }
                            EscalationReason::Rule2UncertainOrOod { familiarity, .. } => {
                                self.metrics.rule2_escalations += 1;
                                if *familiarity < self.cfg.arbitration.min_familiarity {
                                    self.habit_trust.bump_volatility(space_id, 0.15, now_ms);
                                }
                                2
                            }
                            EscalationReason::Rule2HabitInvalidated { .. }
                            | EscalationReason::Rule2ConformalOrEpistemic { .. } => {
                                self.metrics.rule2_escalations += 1;
                                2
                            }
                            EscalationReason::Rule3ConsequenceAboveThreshold { .. } => {
                                self.metrics.rule3_escalations += 1;
                                3
                            }
                        };
                        if st.space.kind == SpaceKind::DirectMessage
                            && st.space.platform == PlatformKind::Qq
                        {
                            private_turn_reason = Some(output.rationale.clone());
                        }
                        direct.unwrap_or_else(|| TriggerReason::HabitEscalated {
                            rule: rule_num,
                            detail: format!("{}（{}）", reason.label(), output.rationale),
                        })
                    }
                }
            }
        };

        let Some(st) = self.spaces.get(space_id) else {
            return DueOutcome::None;
        };
        let remaining_thinks = self
            .cfg
            .scheduler
            .max_thinks_per_hour
            .saturating_sub(st.thinks_last_hour());
        let space = st.space.clone();
        let visible_peers = st.visible_peers.clone();
        let last_actor = st.last_actor.clone();
        let started_event_version = st.event_version;
        let memories = self.memories.get(space_id).map_or(&[][..], Vec::as_slice);
        let card = render_situation_card(&CardInput {
            space: &space,
            space_state: st,
            self_state: &self.self_state,
            relationships: &self.relationships,
            visible_peers: &visible_peers,
            memories,
            trigger: &trigger,
            remaining_hourly_thinks: remaining_thinks,
            now_ms,
        });
        self.metrics.max_card_chars = self.metrics.max_card_chars.max(card.char_count);

        DueOutcome::Escalate(Box::new(PreparedThought {
            generation: self.generation,
            space_id: space_id.clone(),
            space,
            last_actor,
            started_event_version,
            through_seq: st.next_seq.saturating_sub(1),
            input_text: match &trigger {
                TriggerReason::GoalDue(text)
                | TriggerReason::McStateDiff(text)
                | TriggerReason::ActionReceipt(text) => text.clone(),
                TriggerReason::IdleOpenGoal => st.open_goal.clone().unwrap_or_default(),
                _ => st.pending_message().0,
            },
            started_at_ms: now_ms,
            trigger,
            card,
            feature_vector: features.dense_vector,
            turn_sequence: features.turn_sequence,
            layer1_probs,
            private_turn_reason,
            cue_tag,
        }))
    }

    /// 执行 Layer 1 自主决定的低后果动作（仍受 Layer 0 硬约束分发器不可覆盖的校验）。
    fn execute_layer1_autonomous<E: CognitiveExecutor>(
        &mut self,
        space_id: &SpaceId,
        action: HabitAction,
        output: HabitOutput,
        now_ms: i64,
        executor: &E,
        resume: Option<TriggerReason>,
    ) -> DueOutcome {
        match action {
            HabitAction::Silent => {
                self.metrics.glances_ignored += 1;
                let Some(st) = self.spaces.get_mut(space_id) else {
                    return DueOutcome::None;
                };
                let text = st.pending_message().0;
                st.advance_watermark();
                DueOutcome::Glance {
                    text,
                    waiting: false,
                    rationale: output.rationale,
                }
            }
            HabitAction::WaitMore => {
                self.metrics.glances_waited += 1;
                let Some(st) = self.spaces.get_mut(space_id) else {
                    return DueOutcome::None;
                };
                let deadline = st.unread_lines().last().map_or(now_ms, |l| {
                    l.occurred_at_ms
                        .saturating_add(super::scheduler::FRAGMENT_WAIT_MS)
                });
                if now_ms >= deadline {
                    let text = st.pending_message().0;
                    st.advance_watermark();
                    return DueOutcome::Glance {
                        text,
                        waiting: false,
                        rationale: "等待补全已达上限".into(),
                    };
                }
                st.pending_due_at_ms = Some(
                    now_ms
                        .saturating_add(output.wait_ms.clamp(2_000, 30_000) as i64)
                        .min(deadline),
                );
                st.pending_trigger = resume;
                DueOutcome::Glance {
                    text: st.pending_message().0,
                    waiting: true,
                    rationale: output.rationale,
                }
            }
            HabitAction::RecallMemory => {
                self.metrics.layer1_recalls += 1;
                let query = output.recall_query.unwrap_or_default();
                let memories = self.memories.get(space_id).map_or(&[][..], Vec::as_slice);
                let evidence = executor.recall_memory(space_id, &query, memories);
                let proposal = ThoughtProposal {
                    internal: vec![InternalAction::RecallMemory { query }],
                    external: ExternalAction::Silent,
                };
                self.apply_layer1_proposal(space_id, proposal, evidence, &output.rationale, now_ms)
            }
            HabitAction::React => {
                // 已拍板（2026-12-18）：若程序性记忆中有芸汐自己过去发过的匹配短附和，且未超单群每小时上限与防重复冷却，
                // 可直接由 Layer 1 挑出（绝不生成新文本），否则回落至轻度表情；两者均必须经过 Layer 0 硬约束校验。
                if let Some(tag) = output.cue_tag.as_deref()
                    && let Some(actor) = self
                        .spaces
                        .get(space_id)
                        .and_then(|st| st.last_actor.as_ref())
                    && let Some(entry) = self.procedural_cache.pick_short_ack(
                        tag,
                        space_id,
                        &actor.id,
                        now_ms,
                        &self.cfg.procedural_cache,
                    )
                {
                    let proposal = ThoughtProposal {
                        internal: Vec::new(),
                        external: ExternalAction::Say {
                            space_id: space_id.clone(),
                            text: entry.content,
                            reply_to: None,
                        },
                    };
                    return self.apply_layer1_proposal(
                        space_id,
                        proposal,
                        Vec::new(),
                        &format!("程序性记忆缓存短附和（{}）", output.rationale),
                        now_ms,
                    );
                }
                let Some((kind, detail)) = output.react_detail else {
                    if let Some(st) = self.spaces.get_mut(space_id) {
                        st.advance_watermark();
                    }
                    return DueOutcome::None;
                };
                let proposal = ThoughtProposal {
                    internal: Vec::new(),
                    external: ExternalAction::React {
                        space_id: space_id.clone(),
                        kind,
                        detail,
                    },
                };
                self.apply_layer1_proposal(
                    space_id,
                    proposal,
                    Vec::new(),
                    &output.rationale,
                    now_ms,
                )
            }
            HabitAction::DomainTool => {
                let Some((tool, payload, required_grant)) = output.domain_tool else {
                    if let Some(st) = self.spaces.get_mut(space_id) {
                        st.advance_watermark();
                    }
                    return DueOutcome::None;
                };
                let proposal = ThoughtProposal {
                    internal: Vec::new(),
                    external: ExternalAction::DomainTool {
                        tool,
                        payload,
                        required_grant,
                    },
                };
                self.apply_layer1_proposal(
                    space_id,
                    proposal,
                    Vec::new(),
                    &output.rationale,
                    now_ms,
                )
            }
            HabitAction::NeedSpeakOrUnderstand => DueOutcome::None,
        }
    }

    fn apply_layer1_proposal(
        &mut self,
        space_id: &SpaceId,
        proposal: ThoughtProposal,
        evidence: Vec<EvidenceItem>,
        rationale: &str,
        now_ms: i64,
    ) -> DueOutcome {
        let Some(st) = self.spaces.get(space_id) else {
            return DueOutcome::None;
        };
        let space = st.space.clone();
        let last_actor = st.last_actor.clone();
        let ctx = DispatchContext {
            generation: self.generation,
            halted: self.halted,
            space: &space,
            actor: last_actor.as_ref(),
            is_direct_reflex: false,
            is_proactive_outreach: false,
            unaddressed_speaks_last_hour: st.unaddressed_speaks_last_hour(),
            unanswered_outreach_streak: st.unanswered_outreach_streak,
            now_ms,
        };
        // 即使 Layer 1 自主动作，也必须经 Layer 0 硬约束分发器校验，绝不可覆盖 Layer 0。
        let outcome = self
            .dispatcher
            .validate(proposal, &ctx, &self.fence, &self.grants);
        if outcome.rejection.is_some() {
            self.metrics.hard_rejections += 1;
        }
        let stale = matches!(
            outcome.rejection,
            Some(DispatchRejection::StaleGeneration { .. })
        );
        if !stale {
            self.metrics.internal_actions_executed += outcome.accepted_internal.len() as u64;
            if let Some(st) = self.spaces.get_mut(space_id) {
                st.advance_watermark();
                let deferred = self.cfg.ack_platform == Some(space.platform);
                match &outcome.accepted_external {
                    ExternalAction::Say { .. } | ExternalAction::React { .. } if deferred => {}
                    ExternalAction::Say { text, .. } => {
                        self.metrics.layer1_cached_acks += 1;
                        self.metrics.external_speaks += 1;
                        st.push_line("芸汐".into(), true, text.clone(), now_ms);
                        st.last_self_speak_ms = Some(now_ms);
                        if space.kind == SpaceKind::Group {
                            st.unaddressed_speak_timestamps.push_back(now_ms);
                        }
                    }
                    ExternalAction::React { detail, .. } => {
                        self.metrics.layer1_reacts += 1;
                        self.metrics.external_reacts += 1;
                        st.push_line("芸汐".into(), true, format!("[互动:{detail}]"), now_ms);
                        st.last_self_speak_ms = Some(now_ms);
                        if space.kind == SpaceKind::Group {
                            st.unaddressed_speak_timestamps.push_back(now_ms);
                        }
                    }
                    ExternalAction::DomainTool { tool, .. } => {
                        self.metrics.external_domain_tools += 1;
                        st.push_line("芸汐".into(), true, format!("[动作:{tool}]"), now_ms);
                    }
                    _ => {}
                }
            }
        }
        let entry = LoopTraceEntry {
            at_ms: now_ms,
            space_id: space_id.clone(),
            decision_layer: DecisionLayer::Layer1Habit,
            trigger: TriggerReason::GlanceEngaged(format!("Layer1自主：{rationale}")),
            card_chars: 0,
            card_preview: String::new(),
            evidence_used: evidence,
            outcome,
            reflex_latency_ms: None,
        };
        self.record_trace(&entry);
        DueOutcome::Layer1Executed(Box::new(entry))
    }

    /// 提交 Layer 2 思考提案：先查 Layer 0 停机/代次围栏/过时上下文围栏，再执行硬约束分发与状态落账。
    pub fn commit_prepared_thought(
        &mut self,
        prep: PreparedThought,
        proposal: ThoughtProposal,
        evidence_used: Vec<EvidenceItem>,
        now_ms: i64,
    ) -> Option<LoopTraceEntry> {
        self.metrics.thoughts_run += 1;

        let current_version = self
            .spaces
            .get(&prep.space_id)
            .map_or(prep.started_event_version, |st| st.event_version);

        let same_speaker_interrupted = prep.trigger.is_direct_reflex()
            && current_version > prep.started_event_version
            && self.spaces.get(&prep.space_id).is_some_and(|st| {
                match (&prep.last_actor, &st.last_actor) {
                    (Some(a), Some(b)) => a.id == b.id,
                    _ => prep.space.kind == SpaceKind::DirectMessage,
                }
            });

        // 过时思考作废检查：
        // 1. 停机时立刻作废；
        // 2. 非直呼群聊刷屏转题时作废；
        // 3. 私聊/直呼思考期间同一说话人又补发了新碎句 → 像真人一样咽回半截草稿，合并全部新句重答一次。
        let outcome = if self.halted {
            DispatchOutcome {
                accepted_internal: Vec::new(),
                dropped_internal_count: proposal.internal.len(),
                accepted_external: ExternalAction::Silent,
                rejection: Some(DispatchRejection::EmergencyHalted),
            }
        } else if same_speaker_interrupted {
            self.metrics.stale_thoughts_superseded += 1;
            if let Some(st) = self.spaces.get_mut(&prep.space_id)
                && st.pending_due_at_ms.is_none()
            {
                st.pending_due_at_ms = Some(now_ms + self.cfg.scheduler.reflex_delay_ms);
            }
            DispatchOutcome {
                accepted_internal: Vec::new(),
                dropped_internal_count: proposal.internal.len(),
                accepted_external: ExternalAction::Silent,
                rejection: Some(DispatchRejection::StaleContextSuperseded {
                    started_version: prep.started_event_version,
                    current_version,
                }),
            }
        } else if !prep.trigger.is_direct_reflex()
            && self.cfg.stale_burst_threshold > 0
            && current_version.saturating_sub(prep.started_event_version)
                >= self.cfg.stale_burst_threshold
        {
            self.metrics.stale_thoughts_superseded += 1;
            if let Some(st) = self.spaces.get_mut(&prep.space_id) {
                // 不推进水位，重新排期让 Layer 1 评估新涌入的上下文。
                st.pending_due_at_ms = Some(now_ms + self.cfg.scheduler.quiet_debounce_ms);
                st.pending_trigger = None;
            }
            DispatchOutcome {
                accepted_internal: Vec::new(),
                dropped_internal_count: proposal.internal.len(),
                accepted_external: ExternalAction::Silent,
                rejection: Some(DispatchRejection::StaleContextSuperseded {
                    started_version: prep.started_event_version,
                    current_version,
                }),
            }
        } else {
            let is_proactive_outreach = matches!(
                prep.trigger,
                TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
            ) && prep.space.kind == SpaceKind::DirectMessage;
            let (unaddressed_last_hour, unanswered_streak) =
                self.spaces.get(&prep.space_id).map_or((0, 0), |st| {
                    (
                        st.unaddressed_speaks_last_hour(),
                        st.unanswered_outreach_streak,
                    )
                });
            let ctx = DispatchContext {
                generation: prep.generation,
                halted: self.halted,
                space: &prep.space,
                actor: prep.last_actor.as_ref(),
                is_direct_reflex: prep.trigger.is_direct_reflex(),
                is_proactive_outreach,
                unaddressed_speaks_last_hour: unaddressed_last_hour,
                unanswered_outreach_streak: unanswered_streak,
                now_ms,
            };
            self.dispatcher
                .validate(proposal, &ctx, &self.fence, &self.grants)
        };

        // 统计与状态落账（旧代次/停机/过时作废拒绝时不写入业务状态）。
        let mut reflex_latency_ms = None;
        if outcome.rejection.is_some() {
            self.metrics.hard_rejections += 1;
        }
        let blocked_state_write = matches!(
            outcome.rejection,
            Some(
                DispatchRejection::StaleGeneration { .. }
                    | DispatchRejection::EmergencyHalted
                    | DispatchRejection::StaleContextSuperseded { .. }
            )
        );
        if !blocked_state_write {
            for internal in &outcome.accepted_internal {
                self.metrics.internal_actions_executed += 1;
                match internal {
                    InternalAction::JotNote {
                        text,
                        space_scoped,
                        ttl_ms,
                    } => {
                        let target = space_scoped.then(|| prep.space_id.clone());
                        self.self_state.jot_note(target, text, *ttl_ms, now_ms);
                    }
                    InternalAction::ResolveNote { note_id } => {
                        self.self_state.resolve_note(*note_id);
                    }
                    InternalAction::RecallMemory { .. } | InternalAction::SearchInfo { .. } => {}
                }
            }

            let is_proactive_outreach = matches!(
                prep.trigger,
                TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
            ) && prep.space.kind == SpaceKind::DirectMessage;

            let deferred = self.awaits_receipt(&prep.space, &prep.trigger)
                && matches!(
                    outcome.accepted_external,
                    ExternalAction::Say { .. } | ExternalAction::React { .. }
                );
            let st = self.spaces.get_mut(&prep.space_id)?;
            st.last_think_at_ms = Some(now_ms);
            st.think_timestamps.push_back(now_ms);
            st.seen_watermark = st.seen_watermark.max(prep.through_seq);

            match &outcome.accepted_external {
                ExternalAction::Say { .. } | ExternalAction::React { .. } if deferred => {}
                ExternalAction::Say { text, .. } => {
                    self.metrics.external_speaks += 1;
                    st.push_line("芸汐".into(), true, text.clone(), now_ms);
                    st.last_self_speak_ms = Some(now_ms);
                    st.quiet_streak = 0;
                    if let Some(actor) = &prep.last_actor {
                        st.waiting_reply_from = Some(actor.id.clone());
                    }
                    if prep.space.kind == SpaceKind::Group && !prep.trigger.is_direct_reflex() {
                        st.unaddressed_speak_timestamps.push_back(now_ms);
                    }
                    if is_proactive_outreach {
                        st.unanswered_outreach_streak =
                            st.unanswered_outreach_streak.saturating_add(1);
                    }
                    self.self_state.apply_event(
                        SelfEvent::SpokeExternally {
                            chars: text.chars().count(),
                        },
                        prep.space.platform,
                        now_ms,
                    );
                    if prep.trigger.is_direct_reflex()
                        && let Some(ev_ms) = self.last_reflex_event_ms.remove(&prep.space_id)
                    {
                        let lat = now_ms.saturating_sub(ev_ms).max(0);
                        reflex_latency_ms = Some(lat);
                        self.metrics.record_reflex(lat);
                    }
                }
                ExternalAction::React { detail, .. } => {
                    self.metrics.external_reacts += 1;
                    st.push_line("芸汐".into(), true, format!("[互动:{detail}]"), now_ms);
                    st.last_self_speak_ms = Some(now_ms);
                    if prep.space.kind == SpaceKind::Group && !prep.trigger.is_direct_reflex() {
                        st.unaddressed_speak_timestamps.push_back(now_ms);
                    }
                }
                ExternalAction::Wait { wait_ms, .. } => {
                    st.pending_due_at_ms = Some(now_ms + (*wait_ms as i64));
                    st.pending_trigger = None;
                }
                ExternalAction::DomainTool { tool, .. } => {
                    self.metrics.external_domain_tools += 1;
                    st.push_line("芸汐".into(), true, format!("[动作:{tool}]"), now_ms);
                }
                ExternalAction::Silent => {
                    if matches!(prep.trigger, TriggerReason::IdleOpenGoal) {
                        st.quiet_streak = st.quiet_streak.saturating_add(1);
                    }
                }
            }

            // 一次性触发的目标在成功发出回复、被安全护栏拒收或已连续静默推进 4 次后自动收束，
            // 彻底避免旧 `IdleOpenGoal` 每 30 分钟无限循环反复空转调用 LLM。
            let goal_trigger_done =
                matches!(
                    prep.trigger,
                    TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
                ) && (matches!(outcome.accepted_external, ExternalAction::Say { .. })
                    || outcome.rejection.is_some()
                    || st.quiet_streak >= 4);
            if goal_trigger_done {
                st.open_goal = None;
            }

            // 如果该空间仍有未结目标且没有新排期，自动续排下一次空闲推进。
            if st.open_goal.is_some() && st.pending_due_at_ms.is_none() {
                let gap = st.next_idle_gap_ms(&self.cfg.scheduler);
                st.pending_due_at_ms = Some(now_ms + gap);
                st.pending_trigger = Some(TriggerReason::IdleOpenGoal);
            }

            // 1) 从芸汐自己经 Layer 2 发出且通过 Layer 0 的短附和自动沉淀程序性记忆（不生成新文本）。
            if !deferred
                && let ExternalAction::Say { text, .. } = &outcome.accepted_external
                && let Some(tag) = prep.cue_tag.as_deref()
                && let Some(actor) = prep.last_actor.as_ref()
                && !matches!(
                    prep.trigger,
                    TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
                )
            {
                let _ = self.procedural_cache.learn_from_self_output(
                    &prep.space_id,
                    &actor.id,
                    tag,
                    ProceduralKind::ShortAck,
                    text,
                    now_ms,
                    &self.cfg.procedural_cache,
                );
            }

            // 2) 全量 Layer 2 自蒸馏样本记录（受逐群/合成许可门禁控制，绝不存正文与原始用户 ID）。
            let llm_action = HabitAction::from_layer2_outcome(
                &outcome.accepted_internal,
                &outcome.accepted_external,
            );
            if !deferred
                && outcome.rejection.is_none()
                && self
                    .distillation
                    .record_with_sequence(
                        &prep.space_id,
                        self.cfg.distillation_source,
                        &self.cfg.distillation_consent,
                        prep.feature_vector,
                        prep.turn_sequence,
                        prep.layer1_probs,
                        llm_action,
                        false,
                        now_ms,
                    )
                    .is_some()
            {
                self.metrics.distillation_samples_recorded += 1;
            }
        }

        let decision_layer = if blocked_state_write {
            DecisionLayer::Layer0Reflex
        } else {
            DecisionLayer::Layer2Deliberation
        };
        let entry = LoopTraceEntry {
            at_ms: now_ms,
            space_id: prep.space_id,
            decision_layer,
            trigger: prep.trigger,
            card_chars: prep.card.char_count,
            card_preview: prep.card.text,
            evidence_used,
            outcome,
            reflex_latency_ms,
        };
        self.record_trace(&entry);
        Some(entry)
    }
}

pub enum DueOutcome {
    None,
    Glance {
        text: String,
        waiting: bool,
        rationale: String,
    },
    Layer1Executed(Box<LoopTraceEntry>),
    Escalate(Box<PreparedThought>),
}

fn run_multistep_loop<T: MultiStepThinker, E: CognitiveExecutor>(
    prep: &PreparedThought,
    thinker: &mut T,
    executor: &E,
    memories: &[MemoryBlurb],
) -> (ThoughtProposal, Vec<EvidenceItem>) {
    let mut internal = Vec::new();
    let mut evidence = Vec::new();
    for step_index in 0..=MAX_INTERNAL_ACTIONS_PER_THOUGHT {
        let step = thinker.next_step(
            &prep.card,
            &prep.space,
            &prep.trigger,
            &evidence,
            step_index,
        );
        match step {
            CognitiveStep::Finalize(external) => {
                return (ThoughtProposal { internal, external }, evidence);
            }
            CognitiveStep::RunInternal(action) => {
                if internal.len() >= MAX_INTERNAL_ACTIONS_PER_THOUGHT {
                    // 超出内部预算上限时不再执行更多内部步骤，直接沉默兜底。
                    return (
                        ThoughtProposal {
                            internal,
                            external: ExternalAction::Silent,
                        },
                        evidence,
                    );
                }
                execute_internal_evidence(
                    &prep.space_id,
                    &action,
                    executor,
                    memories,
                    &mut evidence,
                );
                internal.push(action);
            }
        }
    }
    (
        ThoughtProposal {
            internal,
            external: ExternalAction::Silent,
        },
        evidence,
    )
}

async fn run_async_multistep_loop<T: AsyncMultiStepThinker, E: CognitiveExecutor>(
    prep: &PreparedThought,
    thinker: &mut T,
    executor: &E,
    memories: &[MemoryBlurb],
) -> (ThoughtProposal, Vec<EvidenceItem>) {
    let mut internal = Vec::new();
    let mut evidence = Vec::new();
    for step_index in 0..=MAX_INTERNAL_ACTIONS_PER_THOUGHT {
        let step = thinker
            .next_step_async(
                &prep.card,
                &prep.space,
                &prep.trigger,
                &evidence,
                step_index,
            )
            .await;
        match step {
            CognitiveStep::Finalize(external) => {
                return (ThoughtProposal { internal, external }, evidence);
            }
            CognitiveStep::RunInternal(action) => {
                if internal.len() >= MAX_INTERNAL_ACTIONS_PER_THOUGHT {
                    return (
                        ThoughtProposal {
                            internal,
                            external: ExternalAction::Silent,
                        },
                        evidence,
                    );
                }
                execute_internal_evidence(
                    &prep.space_id,
                    &action,
                    executor,
                    memories,
                    &mut evidence,
                );
                internal.push(action);
            }
        }
    }
    (
        ThoughtProposal {
            internal,
            external: ExternalAction::Silent,
        },
        evidence,
    )
}

fn execute_internal_evidence<E: CognitiveExecutor>(
    space_id: &SpaceId,
    action: &InternalAction,
    executor: &E,
    memories: &[MemoryBlurb],
    evidence: &mut Vec<EvidenceItem>,
) {
    match action {
        InternalAction::RecallMemory { query } => {
            evidence.extend(executor.recall_memory(space_id, query, memories));
        }
        InternalAction::SearchInfo { query } => {
            evidence.extend(executor.search_info(query));
        }
        InternalAction::JotNote { text, .. } => {
            evidence.push(EvidenceItem {
                source: "note".into(),
                query: "jot".into(),
                content: text.clone(),
            });
        }
        InternalAction::ResolveNote { note_id } => {
            evidence.push(EvidenceItem {
                source: "note".into(),
                query: "resolve".into(),
                content: format!("已结清便签 #{note_id}"),
            });
        }
    }
}

/// FNV-1a 64-bit 稳定指纹，用于 Layer 0 微秒级重复消息去重（零外部依赖）。
fn message_fingerprint(
    space_id: &SpaceId,
    principal_id: &str,
    text: &str,
    mentioned_self: bool,
    quoted_self: bool,
) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    feed(space_id.0.as_bytes());
    feed(principal_id.as_bytes());
    feed(text.trim().as_bytes());
    feed(&[u8::from(mentioned_self), u8::from(quoted_self)]);
    hash
}
