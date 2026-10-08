use super::relation_note_store::{RelationNoteDraft, RelationNoteSink};
use crate::config::MindConfig;
use chrono::{DateTime, Duration, Utc};
use kovi::tokio::sync::{Mutex as AsyncMutex, Notify, RwLock, RwLockReadGuard};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::info;
use yunxi_core::{
    AgendaItemId, AgendaOperation, AgendaSource, AgendaSubject, AgendaUpdateProposal, Belief,
    BeliefId, BeliefNature, BeliefOperation, BeliefSource, BeliefUpdateProposal, Consolidation,
    ConsolidationConfig, ConsolidationError, ConversationId, CuriosityId, CuriosityItem,
    CuriosityStatus, Episode, EpisodeId, EventId, EventPriority, EventScope, EvidenceKind,
    EvidencePolarity, EvidenceRef, Goal, GoalState, GoalStore, Interest, InterestOperation,
    InterestUpdateProposal, MEMORY_PROTECTED_IMPORTANCE, Memory, MemoryQuery, MemoryScope,
    MemoryStore, MindDecisionProjection, MindDecisionReference, MindInfluenceMode, MindReasonTag,
    MindScope, MindServices, MindSnapshot, MindSnapshotFuture, MindSnapshotProvider,
    MindSnapshotRequest, MindSnapshotStoreProvider, MindSource, OpenLoop, OpenLoopKind,
    OpenLoopStore, OpenQuestion, OpenQuestionId, OpenQuestionOperation, OpenQuestionStatus,
    OpenQuestionUpdateProposal, Owner, PlannerInput, Preference, PreferenceOperation,
    PreferenceSource, PreferenceUpdateProposal, ReflectionDepth, ReflectionEvent, ReflectionInput,
    ReflectionMemory, ReflectionProposal, ReflectionQueue, ReflectionQueueConfig,
    ReflectionTrigger, RelationStore as _, SelfEfficacyEvidence, TraceContext, WorldEvent,
    WorldEventKind,
};

const MAX_TRACKED_SCOPES: usize = 512;
const MAX_PENDING_CANDIDATES: usize = 512;
const PENDING_CANDIDATE_TTL_MINUTES: i64 = 10;
const MAX_REFLECTIONS_PER_TICK: usize = 8;
const MAX_REFLECTION_SCOPES_PER_TICK: usize = 32;
const MAX_REFLECTION_DECAYS: usize = 8;
/// 折"这段情节里的人对她有多要紧"时，一段情节最多看几个参与者。
///
/// 它是每次反思里的关系查询次数上限：情节的参与者本来就有界，但要紧程度按
/// **最亲近的那一个**算，看过几个就够定调了。
const MAX_PROMOTION_PARTICIPANTS: usize = 4;
/// 结算痕迹时往前看多久。
///
/// 比 `TraceTuning::trace_retention`（30 天）宽一截：落在窗口外的痕迹本来也快
/// 到期了，而"没被结算到"与"没成熟"是两回事，前者会让她漏掉一件本该记住的事。
const TRACE_SETTLEMENT_LOOKBACK_DAYS: i64 = 60;
/// Bound on conversations waiting for agenda/open-loop settlement.
/// One slot per conversation (latest event + coalesced count); extra
/// conversations are dropped with a warn rather than unbounded spawn.
const MAX_SETTLE_CONVERSATIONS: usize = 64;
const SETTLE_RETRY_LIMIT: u8 = 2;

/// 心智作用域 → 记忆作用域。两者描述的是同一件事，只是各自服务一套端口。
fn mind_scope_to_memory_scope(scope: MindScope) -> yunxi_core::MemoryScope {
    match scope {
        MindScope::Global => yunxi_core::MemoryScope::Global,
        MindScope::Person { person_id } => yunxi_core::MemoryScope::Person(person_id),
        MindScope::Conversation { conversation_id } => {
            yunxi_core::MemoryScope::Conversation(conversation_id)
        }
    }
}

/// 把一条升格出来的长期记忆写进库里，返回它的 id。
///
/// 失败只记日志、返回 `None`：升格是加分项，写不进去不该把这次反思一起带走。
async fn remember_trace_memory(
    memories: &dyn yunxi_core::platform::ports::MemoryStore,
    draft: &yunxi_core::MemoryDraft,
) -> Option<yunxi_core::MemoryId> {
    match yunxi_core::platform::ports::MemoryStore::remember(memories, draft).await {
        Ok(memory) => Some(memory.id()),
        Err(error) => {
            kovi::log::warn!("Yunxi trace promotion failed: {error}");
            None
        }
    }
}

/// 归纳的提示词：**只给她证据，不给她口气。**
///
/// 三条约束各对应一个已经踩过或明说过的坑：
///
/// - **要稳定事实/行为模式/关系认知，不要复述某一次具体事件**——否则归纳出来的
///   长期记忆和那条痕迹本身没区别，白花一次调用。
/// - **不许第一人称、不许"我慢慢发现"这种叙述口吻**：记忆保持中性陈述，说话的
///   语气由之后的表达阶段决定。人格一被写进记忆，几个月后念出来的就是那次归纳
///   时的口气，而不是她现在的样子。
/// - **不许"今天""最近"**：长期记忆要能长期成立，时间锚点一旦写死就会过期。
fn consolidation_messages(group: &yunxi_core::ConsolidationGroup) -> Vec<crate::model::BotMemory> {
    use crate::model::Roles;
    let evidence = group
        .evidence
        .iter()
        .map(|evidence| {
            format!(
                "- {}（{}，出现过 {} 次）",
                evidence.summary,
                evidence.last_seen.format("%Y-%m-%d"),
                evidence.reinforcements.saturating_add(1),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    vec![
        crate::model::BotMemory {
            role: Roles::System,
            content: "下面是一个人在同一类事情上的若干次经历。把它们归纳成**一条**\
                      长期记忆，只输出那一句话。\n\
                      要求：\n\
                      1. 写**稳定的事实、行为模式或关系认知**（例如「他压力大的时候会\
                      主动来找人说话」），不要复述某一次具体事件；\n\
                      2. **不要用第一人称，不要写「我慢慢发现」「我注意到」这类叙述口吻**\
                      ——记忆是中性的陈述，说话的语气由之后的表达决定；\n\
                      3. 时间上要能长期成立，不要写「今天」「最近」；\n\
                      4. 一句话，不超过 60 字。"
                .to_string(),
        },
        crate::model::BotMemory {
            role: Roles::User,
            content: format!("以下经历的类别是 `{}`：\n{evidence}", group.kind.as_str()),
        },
    ]
}
/// 一次"认真回想"里最多形成几条立场。立场越少越像人格，多了就是话痨。
const MAX_STANCE_PROPOSALS: usize = 3;
/// 一条立场最多挂几条经历作为根据。
const MAX_STANCE_EVIDENCE: usize = 3;
/// 立场形成时最多看几条记忆。
///
/// 提示词只看最近 8 条经历，再塞 16 条记忆会把经历挤出窗口。取 6：够覆盖"最近几件
/// 值得回想的事"，又不至于把那段提示词翻一倍。
const MAX_REFLECTION_MEMORIES: usize = 6;
/// 值得进立场提示词的记忆重要度下限（与 `MemoryStore` 的重要度量纲一致）。
///
/// 60 是原本就写在这里的口径（此前是行内字面量），现在给它一个名字——它决定哪些
/// 记忆能被引用为证据，改它等于改证据来源的宽度。
const MIN_MEMORY_IMPORTANCE_FOR_STANCES: u8 = 60;
/// 未结事项与目标各最多进提示词几条。
///
/// 它们只是背景（"她在等什么、在追什么"），不像记忆那样能被引用为证据，
/// 所以给得更少：多了只会把 8 条经历和已有看法挤出去。
const MAX_REFLECTION_CONTEXT_LINES: usize = 4;
/// 立场形成的输出上限（一句话级别的 JSON）。
///
/// 协议里现在有两种候选（立场 + 相处结论），输出上限跟着抬：截断的数组连 `]` 都没有，
/// 会**整批**解析失败——为省几百 token 赌上整条管道不值。
const STANCE_MAX_TOKENS: u32 = 480;
/// 重复判定的**预筛**门槛：词汇重合度到这个程度才值得细看。
///
/// 这只是预筛，不是判决——词面相似度决定不了"是不是同一个看法"。实测：
/// "我认为慢一点更好" 与 "我觉得慢一点更好" 重合 0.57（真是同一条），
/// 而 "慢一点更好" 与 "快一点更好" 重合 0.71（**意思相反**）。阈值稍微一动，
/// 要么漏掉重述，要么把她的立场抹平。
///
/// Hindsight 的做法正是如此：相似度只用来挑候选，真正拍板的是**一次聚焦检查**
/// （它的文档写明"因为检查读两边的全文，所以在数量、否定、专名上有差别的会被
/// 正确分开"）。所以这里预筛放宽，判决交给 `stance_duplicate_verdict`。
const STANCE_DUPLICATE_PREFILTER: f32 = 0.4;
/// 一次形成里最多做几次聚焦查重（每次一个很小的模型调用）。
const MAX_DUPLICATE_CHECKS: usize = 2;
/// 至少攒下这么多条经历才值得让她"想想法"。
///
/// 只有一两条平凡经历时问她是浪费——实测第一次触发就是 `events=1`，模型
/// 很正确地回了 `[]`，但那次模型调用和 6 小时冷却期都白花了。
const MIN_STANCE_EVENTS: usize = 3;
/// 两次"想自己的想法"之间的最短间隔（毫秒）。
///
/// 立场形成要调模型，而反思本身很频繁（实测 6 小时 63 次）。真正该问的不是"这次
/// 反思够不够深"，而是"距上次想这事以来，是不是又攒下了值得沉淀的经历"——线上
/// **深度反思一次都没触发过**（6 小时 0 次，全是 Light），按深度设闸等于再修一条
/// 永不触发的管道。
const STANCE_FORMATION_COOLDOWN_MS: i64 = 6 * 60 * 60 * 1000;
/// 立场形成的模型调用上限：它是后台过程，绝不能拖住别的东西。
const STANCE_MODEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);
/// 归纳那一群相关经历的输出上限。
///
/// 她要的只是**一句话**（稳定事实 / 行为模式 / 关系认知），128 个 token 绰绰有余。
/// 给多了反而会让模型顺手把证据复述一遍——那就不是归纳了。
const CONSOLIDATION_MAX_TOKENS: u32 = 128;
/// 归纳那一次模型调用的上限：与立场形成同样是后台过程，绝不能拖住别的东西。
const CONSOLIDATION_MODEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// 一次形成里最多几条"相处结论"。
///
/// 与 [`MAX_STANCE_PROPOSALS`] **分开计数**：立场与相处结论是两个出口，让 3 条立场
/// 把名额占满就把相处结论挤没了——那正是这条管道以前"接通了却一行都没有"的老毛病。
/// 条数少是因为它按人覆盖（见 `relation_note_store`），一次形成里两句话足够。
const MAX_RELATION_NOTE_PROPOSALS: usize = 2;
/// 相处结论落库的上限：它是后台记录，库慢了也不该让反思卡在模型调用的余温里。
const RELATION_NOTE_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const MAX_EPISODE_SOURCE_EVENTS: usize = 16;
const CURIOSITY_TTL_DAYS: i64 = 30;
const MAX_OUTGOING_FENCES: usize = 512;
const OUTGOING_FENCE_TTL_MINUTES: i64 = 10;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MindInterestCandidate {
    pub topic: String,
    pub novelty: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MindBeliefCandidate {
    pub proposition: String,
    pub confidence_delta: f32,
    /// 见 [`BeliefNature`]：模型没说就是立场。
    pub nature: BeliefNature,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MindPreferenceCandidate {
    pub subject: String,
    pub valence_delta: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct MindCandidates {
    pub interest: Option<MindInterestCandidate>,
    pub curiosity: Option<String>,
    pub open_question: Option<String>,
    pub agenda: Option<String>,
    pub belief: Option<MindBeliefCandidate>,
    pub preference: Option<MindPreferenceCandidate>,
}

impl MindCandidates {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.interest.is_none()
            && self.curiosity.is_none()
            && self.open_question.is_none()
            && self.agenda.is_none()
            && self.belief.is_none()
            && self.preference.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MindCandidateContext {
    person_id: yunxi_core::PersonId,
    conversation_id: yunxi_core::ConversationId,
    conversation_kind: yunxi_core::ConversationKind,
    event_id: EventId,
    occurred_at: DateTime<Utc>,
    trace: TraceContext,
}

impl MindCandidateContext {
    pub(crate) fn from_planner_input(input: &PlannerInput) -> Option<Self> {
        let WorldEventKind::MessageReceived(message) = input.event.kind() else {
            return None;
        };
        Some(Self {
            person_id: message.sender,
            conversation_id: message.conversation_id,
            conversation_kind: message.conversation_kind,
            event_id: input.event.id(),
            occurred_at: input.event.occurred_at(),
            trace: input.event.trace(),
        })
    }

    const fn scoped_state(self) -> MindScope {
        if matches!(self.conversation_kind, yunxi_core::ConversationKind::Direct) {
            MindScope::Person {
                person_id: self.person_id,
            }
        } else {
            MindScope::Conversation {
                conversation_id: self.conversation_id,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MindProactiveReference {
    Curiosity(CuriosityId),
    OpenQuestion(OpenQuestionId),
    Agenda(AgendaItemId),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MindProactiveSignals {
    pub salience: u8,
    pub topic: Option<String>,
    pub reference: Option<MindProactiveReference>,
    /// 这次投影里**未解问题 / 开放好奇**的最大强度（0..=100）。
    ///
    /// 单独暴露它是为了让主动打分能分清"她一贯好奇"（人设，对所有候选人相同、
    /// 没有分辨力）和"她此刻对这件事还留着疑问"（情境，per-person）。后者才是
    /// "该不该因为好奇开口"的判据。
    ///
    /// 作用域与 `salience` 一致（Global + 这个人），所以全局的未解问题也会计入
    /// ——那是她的疑问，只是不确定落在谁身上。
    pub open_curiosity_salience: u8,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MindMetricsSnapshot {
    pub events_observed: u64,
    pub candidates_registered: u64,
    pub candidates_applied: u64,
    pub candidates_rejected: u64,
    pub reflections: u64,
    pub reflection_failures: u64,
    pub belief_updates: u64,
    pub preference_updates: u64,
    pub interest_updates: u64,
    pub agenda_updates: u64,
    pub proactive_uses: u64,
    pub erasures: u64,
    pub blocked_snapshots: u64,
    pub snapshot_requests: u64,
    pub snapshot_latency_total_micros: u64,
    pub snapshot_latency_max_micros: u64,
    pub snapshot_latency_last_micros: u64,
    pub decision_observations: u64,
    pub shadow_decision_deltas: u64,
    pub active_decision_deltas: u64,
    pub estimated_extra_prompt_tokens: u64,
    pub outgoing_fences_registered: u64,
    pub outgoing_fences_rejected: u64,
    pub outgoing_fences_stale: u64,
    pub last_reflection_unix_ms: i64,
}

#[derive(Debug, Default)]
struct MindMetrics {
    events_observed: AtomicU64,
    candidates_registered: AtomicU64,
    candidates_applied: AtomicU64,
    candidates_rejected: AtomicU64,
    reflections: AtomicU64,
    reflection_failures: AtomicU64,
    belief_updates: AtomicU64,
    preference_updates: AtomicU64,
    interest_updates: AtomicU64,
    agenda_updates: AtomicU64,
    proactive_uses: AtomicU64,
    erasures: AtomicU64,
    blocked_snapshots: AtomicU64,
    snapshot_requests: AtomicU64,
    snapshot_latency_total_micros: AtomicU64,
    snapshot_latency_max_micros: AtomicU64,
    snapshot_latency_last_micros: AtomicU64,
    decision_observations: AtomicU64,
    shadow_decision_deltas: AtomicU64,
    active_decision_deltas: AtomicU64,
    estimated_extra_prompt_tokens: AtomicU64,
    outgoing_fences_registered: AtomicU64,
    outgoing_fences_rejected: AtomicU64,
    outgoing_fences_stale: AtomicU64,
    last_reflection_unix_ms: AtomicI64,
}

impl MindMetrics {
    fn snapshot(&self) -> MindMetricsSnapshot {
        MindMetricsSnapshot {
            events_observed: self.events_observed.load(Ordering::Relaxed),
            candidates_registered: self.candidates_registered.load(Ordering::Relaxed),
            candidates_applied: self.candidates_applied.load(Ordering::Relaxed),
            candidates_rejected: self.candidates_rejected.load(Ordering::Relaxed),
            reflections: self.reflections.load(Ordering::Relaxed),
            reflection_failures: self.reflection_failures.load(Ordering::Relaxed),
            belief_updates: self.belief_updates.load(Ordering::Relaxed),
            preference_updates: self.preference_updates.load(Ordering::Relaxed),
            interest_updates: self.interest_updates.load(Ordering::Relaxed),
            agenda_updates: self.agenda_updates.load(Ordering::Relaxed),
            proactive_uses: self.proactive_uses.load(Ordering::Relaxed),
            erasures: self.erasures.load(Ordering::Relaxed),
            blocked_snapshots: self.blocked_snapshots.load(Ordering::Relaxed),
            snapshot_requests: self.snapshot_requests.load(Ordering::Relaxed),
            snapshot_latency_total_micros: self
                .snapshot_latency_total_micros
                .load(Ordering::Relaxed),
            snapshot_latency_max_micros: self.snapshot_latency_max_micros.load(Ordering::Relaxed),
            snapshot_latency_last_micros: self.snapshot_latency_last_micros.load(Ordering::Relaxed),
            decision_observations: self.decision_observations.load(Ordering::Relaxed),
            shadow_decision_deltas: self.shadow_decision_deltas.load(Ordering::Relaxed),
            active_decision_deltas: self.active_decision_deltas.load(Ordering::Relaxed),
            estimated_extra_prompt_tokens: self
                .estimated_extra_prompt_tokens
                .load(Ordering::Relaxed),
            outgoing_fences_registered: self.outgoing_fences_registered.load(Ordering::Relaxed),
            outgoing_fences_rejected: self.outgoing_fences_rejected.load(Ordering::Relaxed),
            outgoing_fences_stale: self.outgoing_fences_stale.load(Ordering::Relaxed),
            last_reflection_unix_ms: self.last_reflection_unix_ms.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MindReasonSnapshot {
    pub last_disposition: Option<yunxi_core::DecisionDisposition>,
    pub last_decision_reasons: Vec<MindReasonTag>,
    pub last_agenda_source: Option<AgendaSource>,
    pub last_belief_source: Option<BeliefSource>,
    pub last_proactive_kind: Option<yunxi_core::AgendaItemKind>,
}

#[derive(Debug, Clone)]
struct PendingMindFence {
    idempotency_key: String,
    request: MindSnapshotRequest,
    expected_signature: [u8; 32],
    projection: MindDecisionProjection,
    erasure_epoch: u64,
    registered_at: DateTime<Utc>,
}

#[derive(Debug)]
pub(crate) struct MindDeliveryPermit<'a> {
    _barrier: Option<RwLockReadGuard<'a, BarrierState>>,
}

impl MindDeliveryPermit<'_> {
    #[must_use]
    pub(crate) const fn untracked() -> Self {
        Self { _barrier: None }
    }
}

#[derive(Clone)]
pub(crate) struct MindContextServices {
    memory: Arc<dyn MemoryStore>,
    open_loops: Arc<dyn OpenLoopStore>,
    goals: Arc<dyn GoalStore>,
}

impl std::fmt::Debug for MindContextServices {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MindContextServices")
            .finish_non_exhaustive()
    }
}

impl MindContextServices {
    #[must_use]
    pub(crate) fn new(
        memory: Arc<dyn MemoryStore>,
        open_loops: Arc<dyn OpenLoopStore>,
        goals: Arc<dyn GoalStore>,
    ) -> Self {
        Self {
            memory,
            open_loops,
            goals,
        }
    }
}

#[derive(Debug, Default)]
struct V1MindContext {
    memories: Vec<Memory>,
    open_loops: Vec<OpenLoop>,
    goals: Vec<Goal>,
    /// True when any backing store failed to read. A degraded context carries
    /// no authoritative "empty" meaning and must not be used to refresh or
    /// narrate internal state, so callers skip instead of acting on a torn read.
    degraded: bool,
}

#[derive(Debug, Default)]
struct BarrierState {
    epoch: u64,
    persons: HashMap<yunxi_core::PersonId, usize>,
    conversations: HashMap<yunxi_core::ConversationId, usize>,
}

impl BarrierState {
    fn blocks_origin(
        &self,
        person_id: Option<yunxi_core::PersonId>,
        conversation_id: Option<yunxi_core::ConversationId>,
    ) -> bool {
        person_id.is_some_and(|id| self.persons.contains_key(&id))
            || conversation_id.is_some_and(|id| self.conversations.contains_key(&id))
    }

    fn blocks_scope(&self, scope: MindScope) -> bool {
        match scope {
            MindScope::Global => false,
            MindScope::Person { person_id } => self.persons.contains_key(&person_id),
            MindScope::Conversation { conversation_id } => {
                self.conversations.contains_key(&conversation_id)
            }
        }
    }

    fn add(
        &mut self,
        person_id: Option<yunxi_core::PersonId>,
        conversation_ids: &[yunxi_core::ConversationId],
    ) {
        self.epoch = self.epoch.wrapping_add(1).max(1);
        if let Some(person_id) = person_id {
            *self.persons.entry(person_id).or_default() += 1;
        }
        for conversation_id in conversation_ids {
            *self.conversations.entry(*conversation_id).or_default() += 1;
        }
    }

    fn remove(
        &mut self,
        person_id: Option<yunxi_core::PersonId>,
        conversation_ids: &[yunxi_core::ConversationId],
    ) {
        if let Some(person_id) = person_id {
            decrement_count(&mut self.persons, person_id);
        }
        for conversation_id in conversation_ids {
            decrement_count(&mut self.conversations, *conversation_id);
        }
    }
}

fn decrement_count<K: std::hash::Hash + Eq + Copy>(values: &mut HashMap<K, usize>, key: K) {
    let remove = values.get_mut(&key).is_some_and(|count| {
        *count = count.saturating_sub(1);
        *count == 0
    });
    if remove {
        values.remove(&key);
    }
}

#[derive(Debug, Clone)]
struct PendingCandidates {
    idempotency_key: String,
    context: MindCandidateContext,
    candidates: MindCandidates,
    erasure_epoch: u64,
    registered_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct ObservedReflectionEvent {
    event: ReflectionEvent,
    trace: TraceContext,
}

#[derive(Debug, Default)]
struct RecentEvents {
    by_scope: HashMap<MindScope, VecDeque<ObservedReflectionEvent>>,
}

impl RecentEvents {
    fn push(&mut self, observed: ObservedReflectionEvent, limit: usize) {
        if !self.by_scope.contains_key(&observed.event.scope)
            && self.by_scope.len() >= MAX_TRACKED_SCOPES
            && let Some(oldest) = self
                .by_scope
                .iter()
                .min_by_key(|(_, events)| events.back().map(|event| event.event.occurred_at))
                .map(|(scope, _)| *scope)
        {
            self.by_scope.remove(&oldest);
        }
        let events = self.by_scope.entry(observed.event.scope).or_default();
        if events
            .back()
            .is_some_and(|stored| stored.event.event_id == observed.event.event_id)
        {
            return;
        }
        events.push_back(observed);
        while events.len() > limit {
            events.pop_front();
        }
    }

    fn scopes(&self) -> Vec<MindScope> {
        self.by_scope.keys().copied().collect()
    }

    fn for_scope(&self, scope: MindScope) -> Vec<ObservedReflectionEvent> {
        self.by_scope
            .get(&scope)
            .map(|events| events.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn remove_through(&mut self, scope: MindScope, requested_at: DateTime<Utc>) {
        let remove_scope = self.by_scope.get_mut(&scope).is_some_and(|events| {
            events.retain(|event| event.event.occurred_at > requested_at);
            events.is_empty()
        });
        if remove_scope {
            self.by_scope.remove(&scope);
        }
    }

    fn purge(&mut self, scopes: &[MindScope]) {
        for scope in scopes {
            self.by_scope.remove(scope);
        }
    }
}

/// Cross-task self-efficacy evidence, as last reported by the Core runtime.
///
/// Counters only ever move forward: the runtime's tally saturates and never
/// resets, so storing the maximum reported value keeps this monotone even if a
/// snapshot request arrives out of order.
#[derive(Debug, Default)]
struct SelfEfficacyEvidenceCell {
    unfinished_tasks: std::sync::atomic::AtomicU32,
    stuck_tasks: std::sync::atomic::AtomicU32,
}

impl SelfEfficacyEvidenceCell {
    fn observe(&self, evidence: SelfEfficacyEvidence) {
        use std::sync::atomic::Ordering;
        self.unfinished_tasks
            .fetch_max(evidence.unfinished_tasks, Ordering::Relaxed);
        self.stuck_tasks
            .fetch_max(evidence.stuck_tasks, Ordering::Relaxed);
    }

    fn snapshot(&self) -> SelfEfficacyEvidence {
        use std::sync::atomic::Ordering;
        SelfEfficacyEvidence {
            unfinished_tasks: self.unfinished_tasks.load(Ordering::Relaxed),
            stuck_tasks: self.stuck_tasks.load(Ordering::Relaxed),
        }
    }
}

struct SettleJob {
    event: WorldEvent,
    coalesced: u32,
}

#[derive(Default)]
struct SettleQueueState {
    jobs: HashMap<ConversationId, SettleJob>,
    order: VecDeque<ConversationId>,
}

impl SettleQueueState {
    fn push(&mut self, conversation_id: ConversationId, event: WorldEvent) -> u32 {
        if let Some(existing) = self.jobs.get_mut(&conversation_id) {
            existing.event = event;
            existing.coalesced = existing.coalesced.saturating_add(1);
            return existing.coalesced;
        }
        if self.jobs.len() >= MAX_SETTLE_CONVERSATIONS
            && let Some(oldest) = self.order.pop_front()
        {
            self.jobs.remove(&oldest);
            kovi::log::warn!(
                "Yunxi Mind event settle dropped a backlogged conversation (bound={MAX_SETTLE_CONVERSATIONS})"
            );
        }
        self.jobs.insert(
            conversation_id,
            SettleJob {
                event,
                coalesced: 0,
            },
        );
        self.order.push_back(conversation_id);
        0
    }

    fn take_next(&mut self) -> Option<(ConversationId, SettleJob)> {
        let conversation_id = self.order.pop_front()?;
        let job = self.jobs.remove(&conversation_id)?;
        Some((conversation_id, job))
    }

    fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }
}

struct EventSettleQueue {
    pending: Mutex<SettleQueueState>,
    notify: Notify,
    worker_started: AtomicBool,
    inflight: AtomicBool,
}

impl Default for EventSettleQueue {
    fn default() -> Self {
        Self {
            pending: Mutex::new(SettleQueueState::default()),
            notify: Notify::new(),
            worker_started: AtomicBool::new(false),
            inflight: AtomicBool::new(false),
        }
    }
}

impl std::fmt::Debug for EventSettleQueue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EventSettleQueue")
            .field(
                "pending",
                &self
                    .pending
                    .lock()
                    .map(|state| state.jobs.len())
                    .unwrap_or(0),
            )
            .field("inflight", &self.inflight.load(Ordering::Relaxed))
            .finish()
    }
}

#[derive(Debug)]
pub(crate) struct MindRuntime {
    services: MindServices,
    snapshot_provider: MindSnapshotStoreProvider,
    config: MindConfig,
    context_services: Option<MindContextServices>,
    consolidation: Consolidation,
    reflection_queue: ReflectionQueue,
    /// What her finished tasks have said about how well she finishes them.
    ///
    /// Written where the runtime hands a snapshot request over (the runtime owns
    /// the evidence), read where the self model is actually advanced. Only ever
    /// grows, so a quiet stretch cannot erase a pattern already noticed.
    self_efficacy: SelfEfficacyEvidenceCell,
    barrier: RwLock<BarrierState>,
    pending_candidates: Mutex<VecDeque<PendingCandidates>>,
    outgoing_fences: Mutex<VecDeque<PendingMindFence>>,
    recent_events: Mutex<RecentEvents>,
    last_reflections: Mutex<HashMap<MindScope, DateTime<Utc>>>,
    /// 上次让她"想自己的想法"的时间。跨作用域共享：立场是 Global 的，
    /// 三个会话同时反思也只该形成一次，否则就是三次模型调用换同一件事。
    last_stance_formation_unix_ms: AtomicI64,
    /// 相处结论的落库出口。生产留 `None`：写之前现取进程级 store（与
    /// `RELATION_STORE` 同一套 bootstrap）。测试注入替身，好验"落库失败不影响
    /// 同一批立场候选"这条分支。
    relation_note_sink: Option<Arc<dyn RelationNoteSink>>,
    reasons: Mutex<MindReasonSnapshot>,
    reflection_worker: AsyncMutex<()>,
    event_settle: EventSettleQueue,
    metrics: MindMetrics,
}

/// 查重判定的三种结果。
///
/// 为什么不是 `bool`：`false` 把「模型说不是同一个看法」与「这一趟根本没问成」
/// 压成同一档。两者的**动作**相同（都新增一条），但含义完全不同——前者是判断，
/// 后者是故障。库里两者同形，日志里若也同形，就再也分不开
/// 「她真的又形成了一条」与「查重那次没问成」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StanceDuplicateVerdict {
    /// 模型明确回答同一个看法。
    Same,
    /// 模型明确回答 different（或答了个既不是 same 也不是 different 的东西）。
    Different,
    /// 超时或模型不可用——**问不出来**。
    Unavailable,
}

/// 把模型那一次的回答归成三态。`None` = 压根没拿到可用的回答。
///
/// 抽成纯函数是为了它能被用例钉住：真正的调用要一个活的模型，
/// 而归档这件事本身不需要。
fn classify_duplicate_answer(answer: Option<&str>) -> StanceDuplicateVerdict {
    match answer {
        None => StanceDuplicateVerdict::Unavailable,
        Some(content) => {
            let normalized = content.trim().to_ascii_lowercase();
            if normalized.starts_with("same") {
                StanceDuplicateVerdict::Same
            } else {
                StanceDuplicateVerdict::Different
            }
        }
    }
}

impl MindRuntime {
    pub(crate) fn new(services: MindServices, config: MindConfig) -> anyhow::Result<Self> {
        let snapshot_provider = MindSnapshotStoreProvider::new(services.clone());
        Ok(Self {
            services,
            snapshot_provider,
            config,
            context_services: None,
            // 幅度缩放用的证据判据表来自配置（与世界模型同一份）。
            consolidation: Consolidation::new(ConsolidationConfig {
                confidence: crate::config::get().cognition().confidence_tuning(),
                ..ConsolidationConfig::default()
            })?,
            reflection_queue: ReflectionQueue::new(ReflectionQueueConfig::default())?,
            self_efficacy: SelfEfficacyEvidenceCell::default(),
            barrier: RwLock::new(BarrierState::default()),
            pending_candidates: Mutex::new(VecDeque::new()),
            outgoing_fences: Mutex::new(VecDeque::new()),
            recent_events: Mutex::new(RecentEvents::default()),
            last_reflections: Mutex::new(HashMap::new()),
            last_stance_formation_unix_ms: AtomicI64::new(0),
            relation_note_sink: None,
            reasons: Mutex::new(MindReasonSnapshot::default()),
            reflection_worker: AsyncMutex::new(()),
            event_settle: EventSettleQueue::default(),
            metrics: MindMetrics::default(),
        })
    }

    #[must_use]
    pub(crate) fn with_context_services(mut self, services: MindContextServices) -> Self {
        self.context_services = Some(services);
        self
    }

    /// 只给测试用的注入点：换掉相处结论的落库出口。
    ///
    /// 生产路径不设它——真库由 `crate::yunxi::relation_note_store()` 提供，
    /// 这样运行时不用在构造期绑定数据库（测试可以直接跑）。
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_relation_note_sink(mut self, sink: Arc<dyn RelationNoteSink>) -> Self {
        self.relation_note_sink = Some(sink);
        self
    }

    #[must_use]
    pub(crate) const fn config(&self) -> &MindConfig {
        &self.config
    }

    #[must_use]
    pub(crate) fn metrics(&self) -> MindMetricsSnapshot {
        self.metrics.snapshot()
    }

    #[must_use]
    pub(crate) fn reasons(&self) -> MindReasonSnapshot {
        self.reasons
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .clone()
    }

    pub(crate) fn observe_decision(
        &self,
        projection: MindDecisionProjection,
        estimated_extra_tokens: usize,
    ) {
        self.metrics
            .decision_observations
            .fetch_add(1, Ordering::Relaxed);
        let injected_tokens = u64::try_from(estimated_extra_tokens).unwrap_or(u64::MAX);
        self.metrics
            .estimated_extra_prompt_tokens
            .fetch_add(injected_tokens, Ordering::Relaxed);
        // 落一份到按日用量里：这就是 Hindsight 那张「获取模型」卡对应的量。
        crate::metrics::record(crate::metrics::Metric::MindInjectedTokens, injected_tokens);
        if projection.changes_baseline() {
            match self.config.influence_mode() {
                MindInfluenceMode::Shadow => {
                    self.metrics
                        .shadow_decision_deltas
                        .fetch_add(1, Ordering::Relaxed);
                }
                MindInfluenceMode::Active => {
                    self.metrics
                        .active_decision_deltas
                        .fetch_add(1, Ordering::Relaxed);
                }
                MindInfluenceMode::Disabled => {}
            }
        }
        let mut reasons = self.reasons.lock().unwrap_or_else(|lock| lock.into_inner());
        reasons.last_disposition = Some(projection.disposition());
        reasons.last_decision_reasons = projection.reason_tags().to_vec();
    }

    pub(crate) fn register_outgoing_fence(
        &self,
        idempotency_key: String,
        input: &PlannerInput,
        projection: MindDecisionProjection,
    ) -> bool {
        if self.config.influence_mode() != MindInfluenceMode::Active
            || input.mind.influence_mode() != MindInfluenceMode::Active
            || input.mind.is_empty()
            || input.mind.version() == 0
            || idempotency_key.is_empty()
        {
            self.metrics
                .outgoing_fences_rejected
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let topic = input
            .state
            .conversation
            .as_ref()
            .and_then(|conversation| conversation.current_topic.as_deref());
        let Ok(request) = MindSnapshotRequest::for_event(
            &input.event,
            topic,
            self.config.snapshot_limits(),
            MindInfluenceMode::Active,
        ) else {
            self.metrics
                .outgoing_fences_rejected
                .fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let Ok(barrier) = self.barrier.try_read() else {
            self.metrics
                .outgoing_fences_rejected
                .fetch_add(1, Ordering::Relaxed);
            return false;
        };
        if barrier.blocks_origin(request.person_id(), request.conversation_id())
            || request
                .scopes()
                .iter()
                .any(|scope| barrier.blocks_scope(*scope))
        {
            self.metrics
                .outgoing_fences_rejected
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let now = Utc::now();
        let mut fences = self
            .outgoing_fences
            .lock()
            .unwrap_or_else(|lock| lock.into_inner());
        fences.retain(|fence| {
            fence.idempotency_key != idempotency_key
                && now.signed_duration_since(fence.registered_at)
                    < Duration::minutes(OUTGOING_FENCE_TTL_MINUTES)
        });
        if fences.len() >= MAX_OUTGOING_FENCES {
            self.metrics
                .outgoing_fences_rejected
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        fences.push_back(PendingMindFence {
            idempotency_key,
            request,
            expected_signature: mind_snapshot_signature(&input.mind),
            projection,
            erasure_epoch: barrier.epoch,
            registered_at: now,
        });
        drop(fences);
        drop(barrier);
        self.metrics
            .outgoing_fences_registered
            .fetch_add(1, Ordering::Relaxed);
        true
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn pin_revalidated_outgoing_fence(
        &self,
        idempotency_key: &str,
    ) -> Option<MindDeliveryPermit<'_>> {
        self.pin_outgoing_fence(idempotency_key, false).await
    }

    /// Pin the outgoing fence. For a must-handle / addressed turn, a snapshot
    /// change refreshes the expected signature once and still delivers — the
    /// written reply must not be silently dropped.
    pub(crate) async fn pin_outgoing_fence(
        &self,
        idempotency_key: &str,
        must_handle: bool,
    ) -> Option<MindDeliveryPermit<'_>> {
        let fence = self
            .outgoing_fences
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .iter()
            .find(|fence| fence.idempotency_key == idempotency_key)
            .cloned();
        let Some(fence) = fence else {
            return Some(MindDeliveryPermit::untracked());
        };
        if Utc::now().signed_duration_since(fence.registered_at)
            >= Duration::minutes(OUTGOING_FENCE_TTL_MINUTES)
        {
            self.discard_outgoing_fence(idempotency_key);
            self.metrics
                .outgoing_fences_stale
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let barrier = self.barrier.read().await;
        if barrier.epoch != fence.erasure_epoch
            || barrier.blocks_origin(fence.request.person_id(), fence.request.conversation_id())
            || fence
                .request
                .scopes()
                .iter()
                .any(|scope| barrier.blocks_scope(*scope))
        {
            self.discard_outgoing_fence(idempotency_key);
            self.metrics
                .outgoing_fences_stale
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let current = self.snapshot_provider.snapshot(&fence.request).await;
        match current {
            Ok(snapshot)
                if !snapshot.is_empty()
                    && mind_snapshot_signature(&snapshot) == fence.expected_signature =>
            {
                Some(MindDeliveryPermit {
                    _barrier: Some(barrier),
                })
            }
            Ok(snapshot) if must_handle && !snapshot.is_empty() => {
                let refreshed = mind_snapshot_signature(&snapshot);
                {
                    let mut fences = self
                        .outgoing_fences
                        .lock()
                        .unwrap_or_else(|lock| lock.into_inner());
                    if let Some(pending) = fences
                        .iter_mut()
                        .find(|pending| pending.idempotency_key == idempotency_key)
                    {
                        pending.expected_signature = refreshed;
                    }
                }
                kovi::log::warn!(
                    "Yunxi Mind outgoing fence refreshed for must-handle delivery: key={} disposition={:?} reasons={:?}",
                    idempotency_key,
                    fence.projection.disposition(),
                    fence.projection.reason_tags(),
                );
                crate::metrics::record_named("mind_fence_must_handle_refresh", 1);
                Some(MindDeliveryPermit {
                    _barrier: Some(barrier),
                })
            }
            _ => {
                self.discard_outgoing_fence(idempotency_key);
                self.metrics
                    .outgoing_fences_stale
                    .fetch_add(1, Ordering::Relaxed);
                kovi::log::info!(
                    "Yunxi Mind outgoing fence rejected: key={} disposition={:?} reasons={:?}",
                    idempotency_key,
                    fence.projection.disposition(),
                    fence.projection.reason_tags(),
                );
                None
            }
        }
    }

    pub(crate) fn discard_outgoing_fence(&self, idempotency_key: &str) {
        self.pending_candidates
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .retain(|pending| pending.idempotency_key != idempotency_key);
        self.outgoing_fences
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .retain(|fence| fence.idempotency_key != idempotency_key);
    }

    pub(crate) fn register_candidates(
        &self,
        idempotency_key: String,
        context: MindCandidateContext,
        candidates: MindCandidates,
    ) -> bool {
        if !self.config.enabled() || candidates.is_empty() || idempotency_key.is_empty() {
            return false;
        }
        let Ok(barrier) = self.barrier.try_read() else {
            self.metrics
                .candidates_rejected
                .fetch_add(1, Ordering::Relaxed);
            return false;
        };
        if barrier.blocks_origin(Some(context.person_id), Some(context.conversation_id)) {
            self.metrics
                .candidates_rejected
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let now = Utc::now();
        let mut pending = self
            .pending_candidates
            .lock()
            .unwrap_or_else(|lock| lock.into_inner());
        pending.retain(|item| {
            item.idempotency_key != idempotency_key
                && now.signed_duration_since(item.registered_at)
                    < Duration::minutes(PENDING_CANDIDATE_TTL_MINUTES)
        });
        pending.push_back(PendingCandidates {
            idempotency_key,
            context,
            candidates,
            erasure_epoch: barrier.epoch,
            registered_at: now,
        });
        while pending.len() > MAX_PENDING_CANDIDATES {
            pending.pop_front();
            self.metrics
                .candidates_rejected
                .fetch_add(1, Ordering::Relaxed);
        }
        self.metrics
            .candidates_registered
            .fetch_add(1, Ordering::Relaxed);
        drop(pending);
        drop(barrier);
        true
    }

    pub(crate) fn commit_candidates(self: &Arc<Self>, idempotency_key: &str) {
        let pending = {
            let mut queue = self
                .pending_candidates
                .lock()
                .unwrap_or_else(|lock| lock.into_inner());
            queue
                .iter()
                .position(|item| item.idempotency_key == idempotency_key)
                .and_then(|index| queue.remove(index))
        };
        let fence = {
            let mut fences = self
                .outgoing_fences
                .lock()
                .unwrap_or_else(|lock| lock.into_inner());
            fences
                .iter()
                .position(|item| item.idempotency_key == idempotency_key)
                .and_then(|index| fences.remove(index))
        };
        if pending.is_none() && fence.is_none() {
            return;
        }
        let runtime = Arc::clone(self);
        kovi::tokio::spawn(async move {
            if let Some(fence) = fence
                && let Some(reference) = fence.projection.reference()
                && let Err(error) = runtime.mark_decision_used_inner(reference).await
            {
                kovi::log::warn!("Yunxi Mind decision cooldown update failed: {error}");
            }
            if let Some(pending) = pending
                && let Err(error) = runtime.persist_candidates(pending).await
            {
                runtime
                    .metrics
                    .candidates_rejected
                    .fetch_add(1, Ordering::Relaxed);
                kovi::log::warn!("Yunxi Mind candidate consolidation failed: {error}");
            }
        });
    }

    fn message_mind_scopes(message: &yunxi_core::MessageReceivedEvent) -> Vec<MindScope> {
        if message.conversation_kind == yunxi_core::ConversationKind::Direct {
            vec![
                MindScope::Person {
                    person_id: message.sender,
                },
                MindScope::Conversation {
                    conversation_id: message.conversation_id,
                },
            ]
        } else {
            vec![MindScope::Conversation {
                conversation_id: message.conversation_id,
            }]
        }
    }

    /// Push `recent_events` (microseconds, must stay on the inbound path) and
    /// return whether agenda / open-loop settlement still needs to run.
    ///
    /// Collision observations only touch the in-memory window. Message
    /// settlement used to await `recall` under `lock_memory_read` with a 150ms
    /// budget and timed out on almost every inbound (`Yunxi Mind event update
    /// timed out and failed soft`), dropping agenda refresh. That work now
    /// belongs on [`Self::observe_inbound`].
    fn record_recent_event(&self, event: &WorldEvent) -> bool {
        if !self.config.enabled() {
            return false;
        }
        let Some(evidence_source) = experience_source_for(event.kind()) else {
            return false;
        };
        if let WorldEventKind::MessageCollisionDetected(collision) = event.kind() {
            let scope = MindScope::Conversation {
                conversation_id: collision.conversation_id,
            };
            let blocked = match self.barrier.try_read() {
                Ok(barrier) => barrier.blocks_scope(scope),
                Err(_) => true,
            };
            if blocked {
                return false;
            }
            self.metrics.events_observed.fetch_add(1, Ordering::Relaxed);
            self.recent_events
                .lock()
                .unwrap_or_else(|lock| lock.into_inner())
                .push(
                    ObservedReflectionEvent {
                        event: ReflectionEvent {
                            event_id: event.id(),
                            scope,
                            summary: "message collision changed pending outgoing".to_string(),
                            salience: 0.45,
                            occurred_at: event.occurred_at(),
                            evidence_kind: EvidenceKind::Event(event.id()),
                            evidence_source,
                        },
                        trace: event.trace(),
                    },
                    self.config.reflection_max_events(),
                );
            return false;
        }
        let WorldEventKind::MessageReceived(message) = event.kind() else {
            return false;
        };
        let blocked = match self.barrier.try_read() {
            Ok(barrier) => {
                barrier.blocks_origin(Some(message.sender), Some(message.conversation_id))
            }
            Err(_) => true,
        };
        if blocked {
            return false;
        }
        self.metrics.events_observed.fetch_add(1, Ordering::Relaxed);
        let scopes = Self::message_mind_scopes(message);
        let summary = bounded_summary(message.content.as_text());
        let salience = message_salience(message);
        {
            let mut recent = self
                .recent_events
                .lock()
                .unwrap_or_else(|lock| lock.into_inner());
            for scope in &scopes {
                recent.push(
                    ObservedReflectionEvent {
                        event: ReflectionEvent {
                            event_id: event.id(),
                            scope: *scope,
                            summary: summary.clone(),
                            salience,
                            occurred_at: event.occurred_at(),
                            evidence_kind: EvidenceKind::Message(message.message_id),
                            evidence_source,
                        },
                        trace: event.trace(),
                    },
                    self.config.reflection_max_events(),
                );
            }
        }
        true
    }

    async fn settle_observed_event(&self, event: &WorldEvent) -> anyhow::Result<()> {
        let WorldEventKind::MessageReceived(message) = event.kind() else {
            return Ok(());
        };
        let scopes = Self::message_mind_scopes(message);
        self.resolve_answered_state(event, &scopes).await?;
        self.refresh_agenda_for_scopes(
            &scopes,
            message.content.as_text(),
            event.occurred_at(),
            event.trace(),
        )
        .await?;
        Ok(())
    }

    async fn settle_observed_event_with_retry(&self, event: &WorldEvent, coalesced: u32) {
        let started = Instant::now();
        let mut last_error = None;
        for _attempt in 1..=SETTLE_RETRY_LIMIT {
            match self.settle_observed_event(event).await {
                Ok(()) => {
                    let elapsed_ms = started.elapsed().as_millis();
                    if coalesced > 0 || elapsed_ms >= 200 {
                        kovi::log::info!(
                            "Yunxi Mind event settle finished elapsed_ms={elapsed_ms} coalesced={coalesced}"
                        );
                    } else {
                        kovi::log::debug!(
                            "Yunxi Mind event settle finished elapsed_ms={elapsed_ms} coalesced={coalesced}"
                        );
                    }
                    return;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let elapsed_ms = started.elapsed().as_millis();
        if let Some(error) = last_error {
            kovi::log::warn!(
                "Yunxi Mind event settle failed after {SETTLE_RETRY_LIMIT} attempts elapsed_ms={elapsed_ms} coalesced={coalesced}: {error}"
            );
        }
    }

    /// Tests still run settlement inline. Ingress uses [`Self::observe_inbound`]
    /// so the 150ms inbound budget is not spent here.
    #[cfg(test)]
    pub(crate) async fn observe_event(&self, event: &WorldEvent) -> anyhow::Result<()> {
        if self.record_recent_event(event) {
            self.settle_observed_event(event).await?;
        }
        Ok(())
    }

    /// Inbound hot path: record `recent_events` now, settle agenda/open-loops
    /// on a per-conversation background queue.
    ///
    /// Tradeoff: this turn's planner snapshot is the latest *completed*
    /// settlement, not the one kicked off for this message. That is the same
    /// snapshot planning already used on the 150ms timeout path; the gain is
    /// that settlement actually finishes instead of being cancelled mid-recall.
    pub(crate) fn observe_inbound(self: &Arc<Self>, event: &WorldEvent) {
        if !self.record_recent_event(event) {
            return;
        }
        let WorldEventKind::MessageReceived(message) = event.kind() else {
            return;
        };
        let conversation_id = message.conversation_id;
        let coalesced = {
            let mut pending = self
                .event_settle
                .pending
                .lock()
                .unwrap_or_else(|lock| lock.into_inner());
            pending.push(conversation_id, event.clone())
        };
        if coalesced > 0 {
            kovi::log::debug!(
                "Yunxi Mind event settle coalesced backlog={coalesced} for a conversation"
            );
        }
        self.wake_event_settle_worker();
    }

    fn wake_event_settle_worker(self: &Arc<Self>) {
        if !self
            .event_settle
            .worker_started
            .swap(true, Ordering::AcqRel)
        {
            let runtime = Arc::clone(self);
            kovi::tokio::spawn(async move {
                runtime.run_event_settle_worker().await;
            });
        }
        self.event_settle.notify.notify_one();
    }

    async fn run_event_settle_worker(self: Arc<Self>) {
        loop {
            self.event_settle.notify.notified().await;
            loop {
                let job = {
                    let mut pending = self
                        .event_settle
                        .pending
                        .lock()
                        .unwrap_or_else(|lock| lock.into_inner());
                    pending.take_next()
                };
                let Some((_conversation_id, job)) = job else {
                    self.event_settle.inflight.store(false, Ordering::Release);
                    let empty = self
                        .event_settle
                        .pending
                        .lock()
                        .unwrap_or_else(|lock| lock.into_inner())
                        .is_empty();
                    if empty {
                        break;
                    }
                    self.event_settle.inflight.store(true, Ordering::Release);
                    continue;
                };
                self.event_settle.inflight.store(true, Ordering::Release);
                self.settle_observed_event_with_retry(&job.event, job.coalesced)
                    .await;
            }
        }
    }

    #[cfg(test)]
    async fn flush_event_settles(&self) {
        for _ in 0..200 {
            let idle = !self.event_settle.inflight.load(Ordering::Acquire)
                && self
                    .event_settle
                    .pending
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .is_empty();
            if idle {
                return;
            }
            kovi::tokio::task::yield_now().await;
            kovi::tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// 一个 scope 在三个 store 里各自对应的归属键。
    ///
    /// 抽出来是因为"只读其中一个 store"的轻量路径（见 [`Self::load_v1_open_loops`]）
    /// 必须和完整读取用同一套映射，否则两条路会悄悄读成不同的 scope。
    fn scope_owners(scope: MindScope) -> (MemoryScope, Owner) {
        match scope {
            MindScope::Global => (MemoryScope::Global, Owner::Global),
            MindScope::Person { person_id } => {
                (MemoryScope::Person(person_id), Owner::Person(person_id))
            }
            MindScope::Conversation { conversation_id } => (
                MemoryScope::Conversation(conversation_id),
                Owner::Conversation(conversation_id),
            ),
        }
    }

    /// 只读 open loop 的轻量上下文：`resolve_answered_state` 只用得到这一份。
    ///
    /// 它此前走 [`Self::load_v1_context`]，于是每个 scope 都要白读一次 memory 与
    /// goal，再整份丢掉。memory 那一路不是免费查询：`recall` 会开一个事务、拿
    /// `lock_memory_read` 共享锁（`plugins/model/src/yunxi/memory_store.rs:771`），
    /// 而这些开销全部落在"消息进 Core 之前"那段固定预算里。线上 2026-09-15 的
    /// `Yunxi Mind event update timed out and failed soft` 里，这条白读是每个
    /// scope 都付一次的固定成本。
    ///
    /// 读失败与 [`Self::load_v1_context`] 同样按 fail-soft 处理：记一条 warn、
    /// 当作"这一轮没有可了结的 open loop"，不阻断入站消息。
    async fn load_v1_open_loops(&self, scope: MindScope) -> Vec<OpenLoop> {
        let Some(services) = self.context_services.as_ref() else {
            return Vec::new();
        };
        let (_, owner) = Self::scope_owners(scope);
        services
            .open_loops
            .list(&owner, 16)
            .await
            .unwrap_or_else(|error| {
                kovi::log::warn!("Yunxi Mind V1 open-loop context failed soft: {error}");
                Vec::new()
            })
    }

    async fn load_v1_context(&self, scope: MindScope, query: &str) -> V1MindContext {
        let Some(services) = self.context_services.as_ref() else {
            return V1MindContext::default();
        };
        let (memory_scope, owner) = Self::scope_owners(scope);
        let mut degraded = false;
        // 查询文本直接来自消息正文（粘贴长文、长转发都可能超过查询上限），
        // 超长时按字符边界截断——超出部分对检索没有帮助，不该让这一轮回忆整批失败。
        // Agenda only consumes importance ≥ 70, and must not hold
        // `lock_memory_read` across an embedding HTTP call — that contention
        // plus the 5-connection pool is why inbound observe_event timed out.
        let memory_query = MemoryQuery::new_truncating(memory_scope, query, 16)
            .with_min_importance(MEMORY_PROTECTED_IMPORTANCE)
            .unwrap_or_else(|_| MemoryQuery::new_truncating(memory_scope, query, 16))
            .with_lexical_only();
        let memories = services
            .memory
            .recall(&memory_query)
            .await
            .unwrap_or_else(|error| {
                kovi::log::warn!("Yunxi Mind V1 memory context failed soft: {error}");
                degraded = true;
                Vec::new()
            });
        let open_loops = services
            .open_loops
            .list(&owner, 16)
            .await
            .unwrap_or_else(|error| {
                kovi::log::warn!("Yunxi Mind V1 open-loop context failed soft: {error}");
                degraded = true;
                Vec::new()
            });
        let goals = services
            .goals
            .list(&owner, 16)
            .await
            .unwrap_or_else(|error| {
                kovi::log::warn!("Yunxi Mind V1 goal context failed soft: {error}");
                degraded = true;
                Vec::new()
            });
        V1MindContext {
            memories,
            open_loops,
            goals,
            degraded,
        }
    }

    async fn refresh_agenda_for_scopes(
        &self,
        scopes: &[MindScope],
        query: &str,
        now: DateTime<Utc>,
        trace: TraceContext,
    ) -> anyhow::Result<()> {
        if !self.config.agenda_enabled() {
            return Ok(());
        }
        for scope in scopes.iter().copied() {
            let context = self.load_v1_context(scope, query).await;
            if context.degraded {
                // A torn/partial read must not drive agenda synthesis; wait for
                // stores to recover rather than pretending the scope is empty.
                kovi::log::warn!(
                    "Yunxi Mind V1 context degraded for scope, skipping agenda refresh"
                );
                continue;
            }
            for open_loop in context
                .open_loops
                .into_iter()
                .filter(|item| !item.status().is_terminal())
            {
                let due_bonus = open_loop
                    .due_at()
                    .is_some_and(|due| due <= now + Duration::days(1));
                let salience = (f32::from(open_loop.salience()) / 100.0).max(if due_bonus {
                    0.8
                } else {
                    0.45
                });
                if self
                    .ensure_agenda(
                        scope,
                        AgendaSubject::OpenLoop(open_loop.id()),
                        AgendaSource::OpenLoop,
                        salience,
                        0.8,
                        now,
                        trace,
                    )
                    .await?
                {
                    self.record_agenda_reason(AgendaSource::OpenLoop);
                }
            }
            for goal in context
                .goals
                .into_iter()
                .filter(|goal| goal.state() == GoalState::Active)
            {
                let salience = if goal
                    .due_at()
                    .is_some_and(|due| due <= now + Duration::days(7))
                {
                    0.8
                } else {
                    0.6
                };
                if self
                    .ensure_agenda(
                        scope,
                        AgendaSubject::Goal(goal.id()),
                        AgendaSource::Goal,
                        salience,
                        0.8,
                        now,
                        trace,
                    )
                    .await?
                {
                    self.record_agenda_reason(AgendaSource::Goal);
                }
            }
            for memory in context
                .memories
                .into_iter()
                .filter(|memory| memory.importance() >= 70)
            {
                let salience = f32::from(memory.importance()) / 100.0;
                if self
                    .ensure_agenda(
                        scope,
                        AgendaSubject::SalientMemory(memory.id()),
                        AgendaSource::Memory,
                        salience,
                        0.5,
                        now,
                        trace,
                    )
                    .await?
                {
                    self.record_agenda_reason(AgendaSource::Memory);
                }
            }
        }
        if self.config.interest_enabled() {
            for interest in self.services.interests.relevant(query, 8).await? {
                let salience = interest
                    .activation()
                    .max(interest.long_term_affinity() * 0.8);
                if salience < 0.5 {
                    continue;
                }
                if self
                    .ensure_agenda(
                        MindScope::Global,
                        AgendaSubject::Interest(interest.id()),
                        AgendaSource::Interest,
                        salience,
                        0.55,
                        now,
                        trace,
                    )
                    .await?
                {
                    self.record_agenda_reason(AgendaSource::Interest);
                }
            }
        }
        Ok(())
    }

    fn record_agenda_reason(&self, source: AgendaSource) {
        self.reasons
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .last_agenda_source = Some(source);
    }

    pub(crate) async fn observe_interaction_cues(
        &self,
        person_id: yunxi_core::PersonId,
        cues: yunxi_core::InteractionCues,
    ) -> anyhow::Result<()> {
        if !self.config.enabled() || cues == yunxi_core::InteractionCues::default() {
            return Ok(());
        }
        let barrier = self.barrier.read().await;
        if barrier.blocks_origin(Some(person_id), None) {
            return Ok(());
        }
        let bonus = (cues.gratitude_strength * 0.05
            + cues.sentiment_arousal.abs() * cues.sentiment_confidence * 0.02)
            .clamp(0.0, 0.08);
        if bonus <= 0.0 {
            return Ok(());
        }
        let now = Utc::now();
        if self.config.interest_enabled()
            && let Some(interest) = self
                .services
                .interests
                .relevant("", 1)
                .await?
                .into_iter()
                .next()
        {
            let mut proposal = self
                .empty_proposal(MindScope::Global, now, TraceContext::root(EventId::new()))
                .await?;
            proposal.interest_updates.push(InterestUpdateProposal {
                operation: InterestOperation::Activate,
                interest_id: Some(interest.id()),
                expected_version: None,
                topic: interest.topic().to_owned(),
                novelty: interest.novelty(),
                source: MindSource::Conversation,
                // **走多远由证据定。** 这里的证据就是这一轮互动本身：感谢与情绪
                // 强度折出来的 `bonus` 是它有多重，来源是"在对话里发生的"。
                evidence_refs: vec![EvidenceRef::new(
                    EvidenceKind::Event(EventId::new()),
                    EvidencePolarity::Supports,
                    bonus.clamp(0.0, 1.0),
                    now,
                )?],
            });
            self.consolidate_retry(proposal).await?;
            self.metrics
                .interest_updates
                .fetch_add(1, Ordering::Relaxed);
        }
        if self.config.agenda_enabled()
            && let Some(item) = self
                .services
                .agenda
                .list_active(&[MindScope::Person { person_id }], now, 1)
                .await?
                .into_iter()
                .next()
        {
            let mut proposal = self
                .empty_proposal(item.scope(), now, TraceContext::root(EventId::new()))
                .await?;
            proposal.agenda_updates.push(AgendaUpdateProposal {
                operation: AgendaOperation::Activate,
                item_id: Some(item.id()),
                expected_version: None,
                scope: item.scope(),
                subject: item.subject().clone(),
                salience: item.salience(),
                activation: (item.activation() + bonus).clamp(0.0, 1.0),
                stability: item.stability(),
                source: item.source(),
                defer_until: None,
            });
            self.consolidate_retry(proposal).await?;
            self.metrics.agenda_updates.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    pub(crate) async fn trigger_reflection(&self, trigger: ReflectionTrigger) {
        if !self.config.reflection_enabled() {
            return;
        }
        let Ok(_worker) = self.reflection_worker.try_lock() else {
            return;
        };
        let now = Utc::now();
        let mut scopes = {
            self.recent_events
                .lock()
                .unwrap_or_else(|lock| lock.into_inner())
                .scopes()
        };
        if !scopes.contains(&MindScope::Global) {
            scopes.push(MindScope::Global);
        }
        scopes.truncate(MAX_REFLECTION_SCOPES_PER_TICK);
        let mut processed = 0;
        while processed < MAX_REFLECTIONS_PER_TICK && self.process_next_reflection().await {
            processed += 1;
        }
        for scope in scopes {
            if processed >= MAX_REFLECTIONS_PER_TICK {
                break;
            }
            if !self.reflection_due(scope, now) {
                continue;
            }
            match self.reflection_input(scope, trigger, now).await {
                Ok(Some(input)) => match self.reflection_queue.enqueue(input) {
                    Ok(_) => {
                        if self.process_next_reflection().await {
                            processed += 1;
                        }
                    }
                    Err(error) => {
                        self.metrics
                            .reflection_failures
                            .fetch_add(1, Ordering::Relaxed);
                        kovi::log::warn!("Yunxi Mind reflection enqueue rejected: {error}");
                    }
                },
                // **静默跳过要说话**（2026-09-23 加，§9.153）。
                //
                // 这一支是"这一轮到期了，但没有可反思的输入"——原来它**什么都不打**，
                // 于是"反思没跑"有三种完全不同的解释在日志里长得一样：
                // ①触发没到（节奏）；②到期但没输入（这一支）；③跑了但失败（有 warn）。
                // 真机现象：修好那条证据链之后，进程内 10 分钟里**一行 reflection 日志都没有**，
                // 而 idle tick 每 5 分钟就一次 ⇒ 分不清是②还是①。加上这一行就分得开了。
                Ok(None) => {
                    // **"不值得"也要记账。** 这一行就是那个 43 : 1,576 的修复：
                    // 不写它，`reflection_due` 下一拍（5 分钟后）还是真，而这个作用域
                    // 会连同那一记"未了结判定"的模型调用被重新评估一遍，永不停止。
                    self.record_reflection_attempt(scope, now);
                    kovi::log::info!(
                        "Yunxi Mind reflection skipped: 到期了但没有可反思的输入 scope={scope:?}"
                    )
                }
                Err(error) => {
                    self.metrics
                        .reflection_failures
                        .fetch_add(1, Ordering::Relaxed);
                    kovi::log::warn!("Yunxi Mind reflection input failed: {error}");
                }
            }
        }
    }

    async fn process_next_reflection(&self) -> bool {
        let Some(input) = self.reflection_queue.dequeue() else {
            return false;
        };
        // **记账放在「出队」这一刻，不是「跑完」那一刻。**
        //
        // `last_reflections` 是 `reflection_due` 唯一的判据，它记的是"什么时候看过
        // 这个作用域"。放在这里，成功、失败、以及 `process_reflection` 里的两个
        // **刻意**提前返回（抹除屏障 / 版本过期）就都算"看过"了。放在成功那一支的
        // 末尾时，失败那条路一拍都不记 ⇒ 每 5 分钟重跑同一条**确定性**失败——
        // 真机三天：反思跑完 43 次、失败 53 次，**失败的比成功的还多**，
        // 而每一次失败都在下一拍原样重来（产生它们的根因见评审记录 §3.2 的 K：
        // 自我看法表溢出，那条链不会自己变好）。
        //
        // 时间戳仍用 `input.requested_at`，与原来成功那一支一致：
        // 「到期点 + 间隔」，不是「跑完的时刻」。
        self.record_reflection_attempt(input.scope, input.requested_at);
        match self.process_reflection(input).await {
            Err(error) => {
                self.metrics
                    .reflection_failures
                    .fetch_add(1, Ordering::Relaxed);
                kovi::log::warn!("Yunxi Mind reflection failed: {error}");
            }
            // **成功也要留一行**（2026-09-23 加，§9.146/§9.147）：
            //
            // 原来只有失败打日志，而"成功但没东西可晋升"**一行都不打** ⇒ 修完那条
            // 证据上限的链之后，"修好了"与"根本没轮到反思"在日志里长得一模一样。
            // 这一行让两者分得开：有它 = 反思真的跑完了；连着几小时没有 = 节奏没到。
            //
            // 与 §9.147 那个修复配套：那条链修好前的判据是"失败次数降为 0"，
            // 而"失败 0 次"也可能是"一次都没跑"——所以需要这一行来把话说完整。
            Ok(()) => kovi::log::info!("Yunxi Mind reflection finished: 一轮反思走完了"),
        }
        true
    }

    pub(crate) async fn proactive_signals(
        &self,
        person_id: yunxi_core::PersonId,
    ) -> anyhow::Result<MindProactiveSignals> {
        if !self.config.enabled() || self.config.influence_mode() == MindInfluenceMode::Disabled {
            return Ok(MindProactiveSignals::default());
        }
        let barrier = self.barrier.read().await;
        if barrier.blocks_origin(Some(person_id), None) {
            return Ok(MindProactiveSignals::default());
        }
        let now = Utc::now();
        let scopes = [MindScope::Global, MindScope::Person { person_id }];
        self.refresh_agenda_for_scopes(&scopes, "", now, TraceContext::root(EventId::new()))
            .await?;
        let agenda = self.services.agenda.list_active(&scopes, now, 8).await?;
        let questions = self.services.open_questions.list_open(&scopes, 8).await?;
        let curiosities = self.services.curiosities.list_open(&scopes, now, 8).await?;
        let cooldown_boundary =
            now - Duration::minutes(self.config.question_cooldown_minutes() as i64);

        let mut best_score = 0.0_f32;
        let mut topic_score = 0.0_f32;
        let mut open_curiosity_score = 0.0_f32;
        let mut topic = None;
        let mut reference = None;

        for item in agenda {
            if matches!(
                item.subject(),
                AgendaSubject::Curiosity(_) | AgendaSubject::OpenQuestion(_)
            ) {
                continue;
            }
            let score = item.rank_score();
            best_score = best_score.max(score);
            if score >= topic_score
                && let Some(label) = self.agenda_topic(&item).await
                && safe_proactive_topic(&label)
            {
                topic_score = score;
                topic = Some(label);
                reference = Some(MindProactiveReference::Agenda(item.id()));
                self.reasons
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .last_proactive_kind = Some(item.kind());
            }
        }

        for question in questions {
            if !safe_proactive_topic(question.question())
                || question.updated_at() > cooldown_boundary
                || !self
                    .question_agenda_available(question.id(), question.scope(), now)
                    .await?
            {
                continue;
            }
            best_score = best_score.max(question.salience());
            open_curiosity_score = open_curiosity_score.max(question.salience());
            if question.salience() >= topic_score {
                topic_score = question.salience();
                topic = Some(question.question().to_owned());
                reference = Some(MindProactiveReference::OpenQuestion(question.id()));
                self.reasons
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .last_proactive_kind = Some(yunxi_core::AgendaItemKind::OpenQuestion);
            }
        }
        for curiosity in curiosities {
            if curiosity.status() != CuriosityStatus::Open
                || !safe_proactive_topic(curiosity.question())
                || curiosity.updated_at() > cooldown_boundary
                || !self
                    .curiosity_agenda_available(curiosity.id(), curiosity.scope(), now)
                    .await?
            {
                continue;
            }
            best_score = best_score.max(curiosity.salience());
            open_curiosity_score = open_curiosity_score.max(curiosity.salience());
            if curiosity.salience() >= topic_score {
                topic_score = curiosity.salience();
                topic = Some(curiosity.question().to_owned());
                reference = Some(MindProactiveReference::Curiosity(curiosity.id()));
                self.reasons
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .last_proactive_kind = Some(yunxi_core::AgendaItemKind::Curiosity);
            }
        }
        let projected = MindProactiveSignals {
            salience: (best_score.clamp(0.0, 1.0) * 100.0).round() as u8,
            topic,
            reference,
            open_curiosity_salience: (open_curiosity_score.clamp(0.0, 1.0) * 100.0).round() as u8,
        };
        if self.config.influence_mode() == MindInfluenceMode::Shadow {
            kovi::log::info!(
                "Yunxi Mind proactive shadow: person_id={} salience={} has_topic={} would_influence={}",
                person_id,
                projected.salience,
                projected.topic.is_some(),
                projected.salience > 0,
            );
            Ok(MindProactiveSignals::default())
        } else {
            Ok(projected)
        }
    }

    async fn agenda_topic(&self, item: &yunxi_core::AgendaItem) -> Option<String> {
        match item.subject() {
            AgendaSubject::OpenLoop(id) => self
                .context_services
                .as_ref()?
                .open_loops
                .get(*id)
                .await
                .ok()
                .flatten()
                .filter(|open_loop| !open_loop.status().is_terminal())
                .map(|open_loop| open_loop.summary().to_owned()),
            AgendaSubject::Goal(id) => self
                .context_services
                .as_ref()?
                .goals
                .get(*id)
                .await
                .ok()
                .flatten()
                .filter(|goal| goal.state() == GoalState::Active)
                .map(|goal| goal.title().to_owned()),
            AgendaSubject::Interest(id) => self
                .services
                .interests
                .get(*id)
                .await
                .ok()
                .flatten()
                .map(|interest| interest.topic().to_owned()),
            AgendaSubject::SalientMemory(id) => self
                .load_v1_context(item.scope(), "")
                .await
                .memories
                .into_iter()
                .find(|memory| memory.id() == *id)
                .map(|memory| memory.content().to_owned()),
            AgendaSubject::SocialMotive(label) => Some(label.clone()),
            AgendaSubject::Curiosity(_)
            | AgendaSubject::OpenQuestion(_)
            | AgendaSubject::UnresolvedConversation(_) => None,
        }
    }

    /// 这个念头此刻还成立吗。生产路径由 `yunxi::mind_proactive_reference_is_current`
    /// 调用（提交一次主动接触之前问一次）。
    pub(crate) async fn proactive_reference_current(
        &self,
        reference: MindProactiveReference,
    ) -> bool {
        self.pin_proactive_reference(reference).await.is_some()
    }

    pub(crate) async fn pin_proactive_reference(
        &self,
        reference: MindProactiveReference,
    ) -> Option<MindDeliveryPermit<'_>> {
        let barrier = self.barrier.read().await;
        let now = Utc::now();
        let current = match reference {
            MindProactiveReference::Curiosity(id) => {
                let curiosity = self
                    .services
                    .curiosities
                    .get(id)
                    .await
                    .ok()
                    .flatten()
                    .filter(|item| {
                        item.status() == CuriosityStatus::Open
                            && item.expires_at().is_none_or(|expires| expires > now)
                    })?;
                if barrier.blocks_origin(curiosity.subject(), curiosity.conversation_id()) {
                    return None;
                }
                self.curiosity_agenda_available(id, curiosity.scope(), now)
                    .await
                    .unwrap_or(false)
            }
            MindProactiveReference::OpenQuestion(id) => {
                let question = self
                    .services
                    .open_questions
                    .get(id)
                    .await
                    .ok()
                    .flatten()
                    .filter(|question| question.status() == OpenQuestionStatus::Open)?;
                if barrier.blocks_scope(question.scope()) {
                    return None;
                }
                self.question_agenda_available(id, question.scope(), now)
                    .await
                    .unwrap_or(false)
            }
            MindProactiveReference::Agenda(id) => {
                let item = self
                    .services
                    .agenda
                    .get(id)
                    .await
                    .ok()
                    .flatten()
                    .filter(|item| item.is_available_at(now))?;
                if barrier.blocks_scope(item.scope()) {
                    return None;
                }
                self.agenda_topic(&item).await.is_some()
            }
        };
        current.then_some(MindDeliveryPermit {
            _barrier: Some(barrier),
        })
    }

    pub(crate) fn mark_proactive_used(self: &Arc<Self>, reference: MindProactiveReference) {
        let runtime = Arc::clone(self);
        kovi::tokio::spawn(async move {
            if let Err(error) = runtime.mark_proactive_used_inner(reference).await {
                kovi::log::warn!("Yunxi Mind proactive state update failed: {error}");
            }
        });
    }

    pub(crate) async fn begin_erasure(
        self: &Arc<Self>,
        person_id: Option<yunxi_core::PersonId>,
        conversation_ids: &[yunxi_core::ConversationId],
    ) -> MindErasureGuard {
        let mut barrier = self.barrier.write().await;
        barrier.add(person_id, conversation_ids);
        let mut scopes = conversation_ids
            .iter()
            .copied()
            .map(|conversation_id| MindScope::Conversation { conversation_id })
            .collect::<Vec<_>>();
        if let Some(person_id) = person_id {
            scopes.push(MindScope::Person { person_id });
        }
        self.reflection_queue.purge_scopes(&scopes);
        self.recent_events
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .purge(&scopes);
        self.last_reflections
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .retain(|scope, _| !scopes.contains(scope));
        self.pending_candidates
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .retain(|pending| {
                person_id != Some(pending.context.person_id)
                    && !conversation_ids.contains(&pending.context.conversation_id)
            });
        self.metrics.erasures.fetch_add(1, Ordering::Relaxed);
        drop(barrier);
        MindErasureGuard {
            runtime: Arc::clone(self),
            person_id,
            conversation_ids: conversation_ids.to_vec(),
            finished: false,
        }
    }

    async fn finish_erasure(
        &self,
        person_id: Option<yunxi_core::PersonId>,
        conversation_ids: &[yunxi_core::ConversationId],
    ) {
        self.barrier
            .write()
            .await
            .remove(person_id, conversation_ids);
    }

    async fn persist_candidates(&self, pending: PendingCandidates) -> anyhow::Result<()> {
        let barrier = self.barrier.read().await;
        if barrier.epoch != pending.erasure_epoch
            || barrier.blocks_origin(
                Some(pending.context.person_id),
                Some(pending.context.conversation_id),
            )
        {
            return Ok(());
        }
        let now = Utc::now().max(pending.context.occurred_at);
        let mut applied = 0_u64;
        let interest_agenda_topic = pending
            .candidates
            .interest
            .as_ref()
            .map(|candidate| candidate.topic.clone());

        let mut global = self
            .empty_proposal(MindScope::Global, now, pending.context.trace)
            .await?;
        // 候选被安全过滤丢掉时必须留痕：这条管道曾经整条静默——线上 0 行立场，
        // 却没有任何一处日志能说明"是没人提，还是提了被丢"。
        let belief_candidate = match pending.candidates.belief {
            Some(candidate) => {
                match global_state_text_rejection_async(&candidate.proposition).await {
                    Some(reason) => {
                        println!(
                            "[INFO] 立场候选被安全过滤丢弃（{reason}）：{}",
                            candidate_preview(&candidate.proposition)
                        );
                        None
                    }
                    None => Some(candidate),
                }
            }
            None => None,
        };
        // 容量是**兜底**不是控制手段：真正让立场数量保持有意义的是合并与退休
        // （见 `form_stances` 的去重与 `Belief::retired_at`）。但这道兜底绝不能
        // 静默——原来它拒了连一行日志都没有，线上表现为"候选提了就是没进去"。
        let belief_allowed = match belief_candidate {
            Some(candidate) => {
                let allowed = self.can_upsert_belief(&candidate.proposition, now).await?;
                if !allowed {
                    println!(
                        "[INFO] 立场候选被容量兜底挡下（{} 条已满，且这条与已有看法都不重复）：{}",
                        self.config.max_learned_beliefs_per_scope(),
                        candidate_preview(&candidate.proposition)
                    );
                }
                allowed.then_some(candidate)
            }
            None => None,
        };
        if self.config.belief_enabled()
            && let Some(candidate) = belief_allowed
        {
            let confidence_delta = candidate.confidence_delta.clamp(-0.2, 0.2);
            let polarity = if confidence_delta < 0.0 {
                EvidencePolarity::Contradicts
            } else {
                EvidencePolarity::Supports
            };
            // **可靠度按来源取，不再写死。** 这条证据是模型从对话里推断出来的
            // （`BeliefSource::Inference`），与"用户当面说的"不是一回事；
            // 唯一的那张表在 `mind::belief::reliability_of`。
            let evidence = EvidenceRef::new(
                EvidenceKind::Event(pending.context.event_id),
                polarity,
                yunxi_core::reliability_of(BeliefSource::Inference),
                pending.context.occurred_at,
            )?;
            global.belief_updates.push(BeliefUpdateProposal {
                operation: BeliefOperation::Upsert,
                belief_id: None,
                expected_version: None,
                scope: MindScope::Global,
                proposition: candidate.proposition,
                confidence_delta,
                stability_delta: 0.02,
                source: BeliefSource::Inference,
                evidence_refs: vec![evidence],
                valid_until: None,
                nature: candidate.nature,
            });
        }
        let preference_candidate = match pending.candidates.preference {
            Some(candidate) => match global_state_text_rejection_async(&candidate.subject).await {
                Some(reason) => {
                    println!(
                        "[INFO] 偏好候选被安全过滤丢弃（{reason}）：{}",
                        candidate_preview(&candidate.subject)
                    );
                    None
                }
                None => Some(candidate),
            },
            None => None,
        };
        if self.config.preference_enabled()
            && let Some(candidate) = preference_candidate
            && self.can_upsert_preference(&candidate.subject, now).await?
        {
            global.preference_updates.push(PreferenceUpdateProposal {
                operation: PreferenceOperation::Upsert,
                preference_id: None,
                expected_version: None,
                subject: candidate.subject,
                valence_delta: candidate.valence_delta.clamp(-0.1, 0.1),
                source: PreferenceSource::Experience,
                // **凭什么这么觉得**：这条候选是模型从这一批经历里读出来的，
                // 可靠度按来源取（`reliability_of`），走多远由 Core 按证据质量算。
                evidence_refs: vec![EvidenceRef::new(
                    EvidenceKind::Event(pending.context.event_id),
                    if candidate.valence_delta < 0.0 {
                        EvidencePolarity::Contradicts
                    } else {
                        EvidencePolarity::Supports
                    },
                    yunxi_core::reliability_of(BeliefSource::Inference),
                    pending.context.occurred_at,
                )?],
            });
        }
        let interest_candidate = match pending.candidates.interest {
            Some(candidate) => match global_state_text_rejection_async(&candidate.topic).await {
                Some(reason) => {
                    println!(
                        "[INFO] 兴趣候选被安全过滤丢弃（{reason}）：{}",
                        candidate_preview(&candidate.topic)
                    );
                    None
                }
                None => Some(candidate),
            },
            None => None,
        };
        if self.config.interest_enabled()
            && let Some(candidate) = interest_candidate
            && self.can_upsert_interest(&candidate.topic, now).await?
        {
            global.interest_updates.push(InterestUpdateProposal {
                operation: InterestOperation::Upsert,
                interest_id: None,
                expected_version: None,
                topic: candidate.topic,
                novelty: candidate.novelty,
                source: MindSource::Inference,
                evidence_refs: vec![EvidenceRef::new(
                    EvidenceKind::Event(pending.context.event_id),
                    EvidencePolarity::Supports,
                    yunxi_core::reliability_of(BeliefSource::Inference),
                    pending.context.occurred_at,
                )?],
            });
        }
        if !proposal_is_empty(&global) {
            let belief_count = global.belief_updates.len() as u64;
            let preference_count = global.preference_updates.len() as u64;
            let interest_count = global.interest_updates.len() as u64;
            self.consolidate_retry(global).await?;
            self.metrics
                .belief_updates
                .fetch_add(belief_count, Ordering::Relaxed);
            self.metrics
                .preference_updates
                .fetch_add(preference_count, Ordering::Relaxed);
            self.metrics
                .interest_updates
                .fetch_add(interest_count, Ordering::Relaxed);
            if belief_count > 0 {
                self.reasons
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .last_belief_source = Some(BeliefSource::Inference);
            }
            applied += belief_count + preference_count + interest_count;
        }
        if self.config.agenda_enabled()
            && let Some(topic) = interest_agenda_topic
            && let Some(interest) = self
                .services
                .interests
                .relevant(&topic, 4)
                .await?
                .into_iter()
                .find(|interest| interest.topic().eq_ignore_ascii_case(topic.trim()))
            && self
                .ensure_agenda(
                    MindScope::Global,
                    AgendaSubject::Interest(interest.id()),
                    AgendaSource::Interest,
                    interest
                        .activation()
                        .max(interest.long_term_affinity() * 0.8),
                    0.55,
                    now,
                    pending.context.trace,
                )
                .await?
        {
            self.record_agenda_reason(AgendaSource::Interest);
            applied += 1;
        }

        let scope = pending.context.scoped_state();
        let question = take_safe_question_text(pending.candidates.open_question).await;
        let curiosity = if question.is_none() {
            take_safe_question_text(pending.candidates.curiosity).await
        } else {
            None
        };
        if self.config.curiosity_enabled()
            && let Some(question) = curiosity
            && let Some(curiosity) = self
                .create_curiosity(scope, pending.context.person_id, question, now)
                .await?
        {
            applied += 1;
            if self.config.agenda_enabled()
                && self
                    .ensure_agenda(
                        scope,
                        AgendaSubject::Curiosity(curiosity.id()),
                        AgendaSource::Curiosity,
                        curiosity.salience(),
                        0.35,
                        now,
                        pending.context.trace,
                    )
                    .await?
            {
                applied += 1;
            }
        }
        if self.config.curiosity_enabled()
            && let Some(question) = question
            && let Some(open_question) = self
                .create_open_question(scope, question, now, pending.context.trace)
                .await?
        {
            applied += 1;
            if self.config.agenda_enabled()
                && self
                    .ensure_agenda(
                        scope,
                        AgendaSubject::OpenQuestion(open_question.id()),
                        AgendaSource::OpenQuestion,
                        open_question.salience(),
                        0.4,
                        now,
                        pending.context.trace,
                    )
                    .await?
            {
                applied += 1;
            }
        }
        if self.config.agenda_enabled()
            && let Some(label) = take_safe_question_text(pending.candidates.agenda).await
            && self
                .ensure_agenda(
                    scope,
                    AgendaSubject::SocialMotive(label),
                    AgendaSource::Interaction,
                    0.55,
                    0.3,
                    now,
                    pending.context.trace,
                )
                .await?
        {
            applied += 1;
        }

        if applied > 0 {
            self.metrics
                .candidates_applied
                .fetch_add(1, Ordering::Relaxed);
        } else {
            self.metrics
                .candidates_rejected
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn resolve_answered_state(
        &self,
        event: &WorldEvent,
        scopes: &[MindScope],
    ) -> anyhow::Result<()> {
        let WorldEventKind::MessageReceived(message) = event.kind() else {
            return Ok(());
        };
        let answer = message.content.as_text();
        if looks_like_question(answer) {
            return Ok(());
        }
        let now = Utc::now().max(event.occurred_at());
        let mut resolved_open_loops = Vec::new();
        if let Some(context_services) = self.context_services.as_ref() {
            for scope in scopes.iter().copied() {
                let open_loops = self.load_v1_open_loops(scope).await;
                for open_loop in open_loops.into_iter().filter(|item| {
                    !item.status().is_terminal()
                        && matches!(
                            item.kind(),
                            OpenLoopKind::FollowUp
                                | OpenLoopKind::AwaitingOutcome
                                | OpenLoopKind::PendingQuestion
                        )
                        && answer_matches_question(item.summary(), answer)
                }) {
                    match context_services
                        .open_loops
                        .resolve(open_loop.id(), now)
                        .await
                    {
                        Ok(_) => resolved_open_loops.push(open_loop.id()),
                        Err(error) => {
                            let already_terminal = context_services
                                .open_loops
                                .get(open_loop.id())
                                .await
                                .ok()
                                .flatten()
                                .is_some_and(|current| current.status().is_terminal());
                            if already_terminal {
                                resolved_open_loops.push(open_loop.id());
                            } else {
                                kovi::log::warn!(
                                    "Yunxi Mind answered open-loop resolution failed soft: {error}"
                                );
                            }
                        }
                    }
                }
            }
        }
        let mut resolved_curiosities = Vec::new();
        for curiosity in self.services.curiosities.list_open(scopes, now, 16).await? {
            if answer_matches_question(curiosity.question(), answer)
                && let Ok(updated) = curiosity.transition(CuriosityStatus::Resolved, now)
                && self
                    .services
                    .curiosities
                    .put(&updated, Some(curiosity.version()))
                    .await
                    .is_ok()
            {
                resolved_curiosities.push(curiosity.id());
            }
        }

        let questions = self.services.open_questions.list_open(scopes, 16).await?;
        let agenda = self
            .services
            .agenda
            .list_active(scopes, DateTime::<Utc>::MAX_UTC, 32)
            .await?;
        let mut updates: HashMap<MindScope, ReflectionProposal> = HashMap::new();
        let mut resolved_questions = Vec::new();
        for question in questions {
            if !answer_matches_question(question.question(), answer) {
                continue;
            }
            resolved_questions.push(question.id());
            let proposal = updates.entry(question.scope()).or_insert(
                self.empty_proposal(question.scope(), now, event.trace())
                    .await?,
            );
            proposal
                .open_question_updates
                .push(OpenQuestionUpdateProposal {
                    operation: OpenQuestionOperation::Resolve,
                    question_id: Some(question.id()),
                    expected_version: None,
                    scope: question.scope(),
                    question: question.question().to_owned(),
                    related_beliefs: question.related_beliefs().to_vec(),
                    salience: question.salience(),
                });
        }
        for item in agenda {
            let resolved = match item.subject() {
                AgendaSubject::OpenLoop(id) => resolved_open_loops.contains(id),
                AgendaSubject::Curiosity(id) => resolved_curiosities.contains(id),
                AgendaSubject::OpenQuestion(id) => resolved_questions.contains(id),
                _ => false,
            };
            if !resolved {
                continue;
            }
            let proposal = updates.entry(item.scope()).or_insert(
                self.empty_proposal(item.scope(), now, event.trace())
                    .await?,
            );
            proposal.agenda_updates.push(AgendaUpdateProposal {
                operation: AgendaOperation::Resolve,
                item_id: Some(item.id()),
                expected_version: None,
                scope: item.scope(),
                subject: item.subject().clone(),
                salience: item.salience(),
                activation: item.activation(),
                stability: item.stability(),
                source: item.source(),
                defer_until: None,
            });
        }
        for proposal in updates.into_values() {
            let agenda_count = proposal.agenda_updates.len() as u64;
            self.consolidate_retry(proposal).await?;
            self.metrics
                .agenda_updates
                .fetch_add(agenda_count, Ordering::Relaxed);
        }
        if !resolved_open_loops.is_empty() {
            self.record_agenda_reason(AgendaSource::OpenLoop);
        }
        Ok(())
    }

    async fn reflection_input(
        &self,
        scope: MindScope,
        trigger: ReflectionTrigger,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<ReflectionInput>> {
        let barrier = self.barrier.read().await;
        if barrier.blocks_scope(scope) {
            return Ok(None);
        }
        let observed = self
            .recent_events
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .for_scope(scope);
        let context = self.load_v1_context(scope, "").await;
        self.refresh_agenda_for_scopes(&[scope], "", now, TraceContext::root(EventId::new()))
            .await?;
        let synthetic_scope = match scope {
            MindScope::Global => EventScope::Global,
            MindScope::Person { person_id } => EventScope::Person { person_id },
            MindScope::Conversation { conversation_id } => {
                EventScope::Conversation { conversation_id }
            }
        };
        let event = WorldEvent::new(
            now,
            synthetic_scope,
            EventPriority::Low,
            if trigger == ReflectionTrigger::Idle {
                WorldEventKind::IdleTick
            } else {
                WorldEventKind::MaintenanceTick
            },
        );
        let request = MindSnapshotRequest::for_event(
            &event,
            None,
            self.config.snapshot_limits(),
            self.config.influence_mode(),
        )?;
        let mind = self.snapshot_provider.snapshot(&request).await?;
        let effective_trigger = if trigger == ReflectionTrigger::Idle
            && observed.last().is_some_and(|item| {
                now.signed_duration_since(item.event.occurred_at)
                    >= Duration::minutes(self.config.conversation_end_idle_minutes() as i64)
            }) {
            ReflectionTrigger::ConversationLikelyEnded
        } else {
            trigger
        };
        let collision_count = observed
            .iter()
            .filter(|item| {
                item.event
                    .summary
                    .starts_with("message collision changed pending outgoing")
            })
            .count();
        let deep = observed.iter().any(|item| item.event.salience >= 0.85)
            || collision_count >= 2
            || matches!(
                effective_trigger,
                ReflectionTrigger::HighSalienceEvent
                    | ReflectionTrigger::MemoryPressure
                    | ReflectionTrigger::AgendaPressure
                    | ReflectionTrigger::DayBoundary
            );
        let input = ReflectionInput {
            trigger: effective_trigger,
            depth: if deep {
                ReflectionDepth::Deep
            } else {
                ReflectionDepth::Light
            },
            scope,
            recent_events: observed.iter().map(|item| item.event.clone()).collect(),
            // **带 id 与来源，所以这些记忆可以被引用为证据。** 只投影正文的话，
            // "这条立场凭的是哪几条记忆"永远追溯不回去，上面那三次召回也就白读。
            salient_memories: context
                .memories
                .iter()
                .filter(|memory| memory.importance() >= MIN_MEMORY_IMPORTANCE_FOR_STANCES)
                .take(MAX_REFLECTION_MEMORIES)
                .map(|memory| ReflectionMemory {
                    memory_id: memory.id(),
                    summary: bounded_summary(memory.content()),
                    source: memory.source(),
                })
                .collect(),
            open_loop_summaries: context
                .open_loops
                .iter()
                .filter(|item| !item.status().is_terminal())
                .take(16)
                .map(|item| bounded_summary(item.summary()))
                .collect(),
            goal_summaries: context
                .goals
                .iter()
                .filter(|goal| goal.state() == GoalState::Active)
                .take(16)
                .map(|goal| bounded_summary(goal.title()))
                .collect(),
            mind,
            requested_at: now,
            trace: observed.last().map_or(event.trace(), |item| item.trace),
        };
        input.validate()?;
        drop(barrier);
        // **跳过时把三条判据打出来**（只增日志，§9.162 那条链要这一格）：
        // "反思没跑"有多种原因，而它们在日志里长得一样。
        // **点名类型**：`ci-check-wired.sh` 按"有没有别的模块引用这个名字"记账，
        // 只读字段不算引用——而往基线里塞一笔不如让它真的被引到（§9.170）。
        // **"这里面有没有没了结的事"要在这里问——闸门之前，而不是反思跑完之后。**
        // 为什么：这句话问出来的东西正是"未结之事"，而闸门关着（未结之事为空）的时候
        // 恰恰最需要它。接在反思之后等于"要反思先有未结之事、要未结之事先有反思"，
        // 闭环打不开（2026-09-23 真机实测：接在后面时一次都没被走到，12:48 那次 tick
        // 仍打 `未结之事=false` ⇒ 反思被跳过 ⇒ 探针根本没机会跑）。
        // **节流不必另加，但它依赖下面那一行 `record_reflection_attempt`。**
        //
        // 本函数只在 `reflection_due` 之后被调用，而 `reflection_due` 读的是
        // `last_reflections`——它现在**评估过就写**（`Ok(None)` 那一支）。
        // 这两处是一对：只改一处就等于没改。
        // 曾经这里写的是"每作用域每小时一次"，而当时 `last_reflections` 只在反思
        // **跑完**时才写 ⇒ 稳态下这里每 5 分钟就发一次模型调用（真机三天 686 次）。
        if let yunxi_core::MindScope::Conversation { conversation_id } = input.scope {
            let experience = input
                .recent_events
                .iter()
                .rev()
                .take(super::reflection_unresolved::MAX_RECENT_EVENTS)
                .map(|event| event.summary.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if super::reflection_unresolved::should_judge(true, &experience) {
                super::reflection_unresolved::spawn_unresolved_judgement(
                    input.scope,
                    conversation_id,
                    experience,
                );
            }
        }
        let worth: yunxi_core::ReflectionWorthiness = input.reflection_worthiness();
        if !worth.worth_it() {
            kovi::log::info!(
                "Yunxi Mind reflection not worth it: 高显著度={} 未结之事={} 该反思的trigger={} scope={scope:?}",
                worth.high_salience,
                worth.unresolved,
                worth.urgent_trigger,
            );
        } else {
            // **闸门开的时候也要打一行**（2026-09-23 补）：此前只在"不值得"时打，
            // 于是"未结之事=true 第一次出现"这条判据**看不见**——只能靠
            // "没有那行"+后面有 `reflection finished` 去反推（§9.201 那次就是这么推的）。
            // 判定要能被直接读到，不能靠推断。
            kovi::log::info!(
                "Yunxi Mind reflection worth it: 高显著度={} 未结之事={} 该反思的trigger={} scope={scope:?}",
                worth.high_salience,
                worth.unresolved,
                worth.urgent_trigger,
            );
        }
        Ok(worth.worth_it().then_some(input))
    }

    async fn process_reflection(&self, input: ReflectionInput) -> anyhow::Result<()> {
        let barrier = self.barrier.read().await;
        if barrier.blocks_scope(input.scope) {
            return Ok(());
        }
        let current_version = self.services.consolidation.current_version().await?;
        if current_version != input.mind.version() {
            kovi::log::info!(
                "Yunxi Mind stale reflection discarded: scope={:?} expected_version={} actual_version={}",
                input.scope,
                input.mind.version(),
                current_version,
            );
            return Ok(());
        }
        let mut proposal = ReflectionProposal::empty(&input);
        proposal
            .reason_tags
            .push(MindReasonTag::ReflectionConsolidation);
        let max_event_salience = input
            .recent_events
            .iter()
            .map(|event| event.salience)
            .fold(0.0_f32, f32::max);
        let should_create_episode = !input.recent_events.is_empty()
            && (input.depth == ReflectionDepth::Deep
                || max_event_salience >= 0.7
                || input.recent_events.len() >= 2);
        if should_create_episode {
            let summary_event_limit = if input.depth == ReflectionDepth::Deep {
                6
            } else {
                3
            };
            let source_events = input
                .recent_events
                .iter()
                .map(|event| event.event_id)
                .take(if input.depth == ReflectionDepth::Deep {
                    MAX_EPISODE_SOURCE_EVENTS
                } else {
                    MAX_EPISODE_SOURCE_EVENTS / 2
                })
                .collect::<Vec<_>>();
            let summary = bounded_summary(
                &input
                    .recent_events
                    .iter()
                    .rev()
                    .take(summary_event_limit)
                    .map(|event| event.summary.as_str())
                    .collect::<Vec<_>>()
                    .join(" | "),
            );
            let participants = input.scope.person_id().into_iter().collect::<Vec<_>>();
            proposal.episodes.push(Episode::new(
                EpisodeId::new(),
                input.scope,
                participants,
                source_events,
                summary,
                max_event_salience,
                0.0,
                !input.mind.open_questions().is_empty()
                    || !input.mind.agenda().is_empty()
                    || !input.open_loop_summaries.is_empty()
                    || !input.goal_summaries.is_empty(),
                MindSource::Reflection,
                input
                    .recent_events
                    .last()
                    .map_or(input.requested_at, |event| event.occurred_at),
                input.requested_at,
            )?);
        }
        if self.config.interest_enabled() {
            let decay_limit = if input.depth == ReflectionDepth::Deep {
                MAX_REFLECTION_DECAYS
            } else {
                MAX_REFLECTION_DECAYS / 2
            };
            for interest in input.mind.interests().iter().take(decay_limit) {
                proposal.interest_updates.push(InterestUpdateProposal {
                    operation: InterestOperation::Decay,
                    interest_id: Some(interest.id),
                    expected_version: Some(interest.version),
                    topic: interest.topic.clone(),
                    novelty: interest.novelty,
                    source: MindSource::Reflection,
                    // 衰减是时间做的，不需要证据。
                    evidence_refs: Vec::new(),
                });
            }
        }
        if !proposal_is_empty(&proposal) {
            self.consolidate_retry(proposal.clone()).await?;
        }
        if self.config.agenda_enabled() {
            let half_life = self.config.agenda_half_life_hours() as f64 * 60.0 * 60.0;
            for item in self
                .services
                .agenda
                .list_active(&[input.scope], input.requested_at, MAX_REFLECTION_DECAYS)
                .await?
            {
                // 批次时间可能早于这条议程项上次更新的时间，按"不早于已存状态"取。
                let decayed = item.decay(item.operation_time(input.requested_at), half_life)?;
                self.services
                    .agenda
                    .put(&decayed, Some(item.version()))
                    .await?;
            }
        }
        // After a real batch of experience, let the self model consolidate
        // (settle) so it is no longer a frozen, never-updated biography.
        if should_create_episode {
            self.consolidate_self_model(&input).await?;
        }
        // 让她在"认真回想"时自己长立场。这是她自己的内部过程：输入是她的经历，
        // 输出是她自己的判断——不摆到对话里，也不靠用户灌输。
        // 失败只记日志：立场形成不该拖垮一次反思。
        // 立场形成要调模型（上限 25 秒），绝不能攥着 barrier 的读锁——数据擦除要拿写锁，
        // 会被我们拖住整整一次模型调用。Global 作用域本来也不在 barrier 的拦截范围内
        // （见 `BarrierState::blocks_scope`），放开它是安全的。
        drop(barrier);
        let mut extra_model_calls = 0_usize;
        if should_create_episode
            && input.recent_events.len() >= MIN_STANCE_EVENTS
            && self.stance_formation_due(input.requested_at)
        {
            match self.form_stances(&input).await {
                Ok(called) => {
                    extra_model_calls = usize::from(called);
                    if called {
                        self.last_stance_formation_unix_ms
                            .store(input.requested_at.timestamp_millis(), Ordering::Relaxed);
                    }
                }
                Err(error) => kovi::log::warn!("Yunxi Mind stance formation failed: {error}"),
            }
        }
        self.metrics.reflections.fetch_add(1, Ordering::Relaxed);
        // 按日用量：一次真正跑完的反思。
        crate::metrics::record(crate::metrics::Metric::ReflectionCalls, 1);
        self.metrics
            .last_reflection_unix_ms
            .store(input.requested_at.timestamp_millis(), Ordering::Relaxed);
        self.recent_events
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .remove_through(input.scope, input.requested_at);
        kovi::log::info!(
            "Yunxi Mind reflection: scope={:?} trigger={:?} depth={:?} events={} memories={} open_loops={} goals={} episodes={} extra_model_calls={}",
            input.scope,
            input.trigger,
            input.depth,
            input.recent_events.len(),
            input.salient_memories.len(),
            input.open_loop_summaries.len(),
            input.goal_summaries.len(),
            proposal.episodes.len(),
            extra_model_calls,
        );
        Ok(())
    }

    /// 现在该不该让她想想法。
    ///
    /// 判据是"隔了足够久"，不是"这次反思够不够深"：深度反思在线上从未触发过
    /// （见 [`STANCE_FORMATION_COOLDOWN_MS`] 的说明），而反思本身很频繁。
    /// 冷却期跨作用域共享——立场是 Global 的，三个会话同时反思也只该形成一次。
    fn stance_formation_due(&self, now: DateTime<Utc>) -> bool {
        let last = self.last_stance_formation_unix_ms.load(Ordering::Relaxed);
        last == 0 || now.timestamp_millis() - last >= STANCE_FORMATION_COOLDOWN_MS
    }

    /// 聚焦查重：这两句是不是同一个看法？
    ///
    /// 词面相似度决定不了这件事（见 `STANCE_DUPLICATE_PREFILTER` 的说明），所以
    /// 挑出候选之后**读两边的全文**再拍板——这正是 Hindsight 用一次聚焦检查而不是
    /// 单看相似度阈值的原因。判定不确定时按"不是同一看法"处理：宁可多留一条，
    /// 也不要把她的两条立场抹平成一条。
    async fn stance_duplicate_verdict(
        &self,
        existing: &str,
        candidate: &str,
    ) -> anyhow::Result<bool> {
        use crate::model::Roles;
        let mut messages = vec![
            crate::model::BotMemory {
                role: Roles::System,
                content: "判断下面两句话是不是**同一个看法**（同一个主张的两种说法）。\n\
                         只在完全同义时回答 same；只要主张有实质差别——意思相反、程度不同、\
                         对象不同、多了一个限定——就回答 different。只输出 same 或 different。"
                    .to_string(),
            },
            crate::model::BotMemory {
                role: Roles::User,
                content: format!("A：{existing}\nB：{candidate}"),
            },
        ];
        let response = crate::model::llm_trace::with_purpose(
            "stance_dedup",
            kovi::tokio::time::timeout(
                STANCE_MODEL_TIMEOUT,
                crate::model::utils::params_model_with_plain_style_context(
                    &mut messages,
                    Some(8),
                    &[],
                    None,
                    None,
                ),
            ),
        )
        .await;
        let answer = match response {
            Ok(response) if !crate::model::utils::is_model_error_response(&response.content) => {
                Some(response.content)
            }
            _ => None,
        };
        let verdict = classify_duplicate_answer(answer.as_deref());
        if verdict == StanceDuplicateVerdict::Unavailable {
            // **问不出来 ≠ 模型说 different。**
            //
            // 两者都落到"新增一条立场"，但它们的含义完全不同：前者说明查重那一趟
            // 没跑成（超时或模型不可用），后者是模型的判断。库里两者同形，日志里若
            // 也同形，事后就答不出"她真的又形成了一条"还是"那次没问成"。
            // 策略不变（宁可多留一条，也不要把她的两条立场抹平成一条），
            // 只是把它如实说出来。
            kovi::log::warn!(
                "Yunxi Mind stance duplicate check produced no verdict（超时或模型不可用）\
                 ——按「不是同一看法」处理，这一条会新增"
            );
        }
        Ok(verdict == StanceDuplicateVerdict::Same)
    }

    /// 让她在"认真回想"时自己形成、强化或动摇看法。
    ///
    /// 这条路径存在的理由：立场原来只能靠模型在**聊天回复里顺手带一个可选字段**，
    /// 而线上提示词里连那个协议都没写，于是 `yunxi_beliefs` 长期 0 行——那是彩票，
    /// 不是管道。现在是"每次深度反思必然问她一次"，形成变成必然发生的事。
    ///
    /// 三条设计约束：
    /// - **她自己的判断**：提示词明确禁止把别人说的话抄成她的看法，也禁止写关于
    ///   具体人的判断（那是记忆，不是立场）。
    /// - **一律 Global 作用域**：立场是"她怎么看世界"，与正在反思的 scope 无关。
    /// - **fail-soft**：模型调用失败、输出解析失败、目标对不上，都只记日志跳过，
    ///   绝不影响这次反思里其它确定性的部分。
    async fn form_stances(&self, input: &ReflectionInput) -> anyhow::Result<bool> {
        if !self.config.belief_enabled() || input.recent_events.is_empty() {
            return Ok(false);
        }
        let now = input.requested_at;
        let existing = self
            .services
            .beliefs
            .relevant(
                &[MindScope::Global],
                "",
                now,
                self.config.max_learned_beliefs_per_scope(),
            )
            .await?;
        let mut messages = stance_formation_messages(input, &existing);
        let response = crate::model::llm_trace::with_purpose(
            "stance_formation",
            kovi::tokio::time::timeout(
                STANCE_MODEL_TIMEOUT,
                crate::model::utils::params_model_with_plain_style_context(
                    &mut messages,
                    Some(STANCE_MAX_TOKENS),
                    &[],
                    None,
                    None,
                ),
            ),
        )
        .await;
        let response = match response {
            Ok(response) => response,
            Err(_) => {
                kovi::log::warn!("Yunxi Mind stance formation timed out");
                return Ok(true);
            }
        };
        if crate::model::utils::is_model_error_response(&response.content) {
            kovi::log::warn!("Yunxi Mind stance formation model error");
            return Ok(true);
        }
        let candidates = parse_stance_candidates(&response.content);
        // 预筛（词面）→ 聚焦检查（读全文）→ 判决只用于 form 候选。
        let mut duplicates: std::collections::HashMap<usize, String> =
            std::collections::HashMap::new();
        let mut checks = 0_usize;
        for (index, candidate) in candidates.iter().enumerate() {
            if candidate.kind != StanceKind::Form || checks >= MAX_DUPLICATE_CHECKS {
                continue;
            }
            let Some(prefiltered) = nearest_stance(&candidate.proposition, &existing) else {
                continue;
            };
            checks += 1;
            match self
                .stance_duplicate_verdict(prefiltered.proposition(), &candidate.proposition)
                .await
            {
                Ok(true) => {
                    duplicates.insert(index, prefiltered.proposition().to_string());
                }
                Ok(false) => {}
                Err(error) => {
                    kovi::log::warn!("Yunxi Mind stance duplicate check failed: {error}");
                }
            }
        }
        if candidates.is_empty() {
            // 模型主动说"没什么值得留下的"也要留痕：否则从日志上分不清它是
            // 放弃了，还是输出了一堆解析不了的垃圾——那正是这条管道以前的老毛病。
            // 把她当时看到的经历也记下来：否则"模型说什么都不留"没法判断是
            // 材料本来就不值得（发了几张图），还是提示词把她卡住了。
            let material = input
                .recent_events
                .iter()
                .rev()
                .take(4)
                .map(|event| candidate_preview(&event.summary))
                .collect::<Vec<_>>()
                .join(" / ");
            println!(
                "[INFO] Yunxi Mind 立场形成：模型没有提出看法（回复 {} 字：{}；经历 {} 条：{}）",
                response.content.chars().count(),
                candidate_preview(&response.content),
                input.recent_events.len(),
                material
            );
            return Ok(true);
        }
        let updates = stance_updates(
            &candidates,
            &existing,
            &input.recent_events,
            &input.salient_memories,
            now,
            &duplicates,
        );
        // 相处结论与立场**同一个模型调用**产出，共用同一份冷却与超时：这里不再调模型。
        // 先于 belief 的两个提前返回落库——"这批判立场全被丢弃"不等于"相处结论也该丢"，
        // 两者是不同的出口。
        let relation_notes =
            relation_note_drafts(&candidates, input.scope, &input.recent_events, now);
        if !relation_notes.is_empty() {
            self.persist_relation_notes(&relation_notes).await;
        }
        if updates.is_empty() {
            println!(
                "[INFO] Yunxi Mind 立场形成：{} 条候选全部被校验丢弃",
                candidates.len()
            );
            return Ok(true);
        }
        let mut proposal = self
            .empty_proposal(MindScope::Global, now, input.trace)
            .await?;
        proposal
            .reason_tags
            .push(MindReasonTag::ReflectionConsolidation);
        proposal.belief_updates = updates;
        let applied = proposal.belief_updates.len();
        self.consolidate_retry(proposal).await?;
        info!("Yunxi Mind 形成立场候选 {applied} 条（深度反思，作用域 Global）");
        Ok(true)
    }

    /// 相处结论的出口：测试注入替身，生产取进程级 store。
    fn resolve_relation_note_sink(&self) -> Option<Arc<dyn RelationNoteSink>> {
        self.relation_note_sink.clone().or_else(|| {
            crate::yunxi::relation_note_store().map(|store| store as Arc<dyn RelationNoteSink>)
        })
    }

    /// 把相处结论写进 `relation_note_store`；失败、超时、store 没起来都只记日志。
    ///
    /// 不返回错误是**故意的**：模型已经调过了，同一批立场候选还在手上，一条记录写不
    /// 进去不该连带丢掉它们。也**绝不**把结果回灌给调用方做判断——这些结论不参与
    /// 门控，回不回由关系张力阈值决定（见 `silence_gate_plan`）。
    async fn persist_relation_notes(&self, notes: &[RelationNoteDraft]) {
        let Some(sink) = self.resolve_relation_note_sink() else {
            println!(
                "[INFO] Yunxi Mind 相处结论未落库：store 尚未初始化（{} 条）",
                notes.len()
            );
            return;
        };
        match kovi::tokio::time::timeout(RELATION_NOTE_WRITE_TIMEOUT, sink.upsert_notes(notes))
            .await
        {
            // 只记条数、不记正文：这是私事，systemd 日志里留个计数就够追溯了
            // （与 `candidate_preview` 的理由一致）。
            Ok(Ok(written)) => {
                println!(
                    "[INFO] Yunxi Mind 记下相处结论 {written} 条（候选 {} 条）",
                    notes.len()
                )
            }
            Ok(Err(error)) => kovi::log::warn!("Yunxi Mind 相处结论落库失败：{error}"),
            Err(_) => kovi::log::warn!(
                "Yunxi Mind 相处结论落库超时（{:?}），本批 {} 条丢弃",
                RELATION_NOTE_WRITE_TIMEOUT,
                notes.len()
            ),
        }
    }

    /// Advance the (global) self model after a real batch of observed
    /// experience, applying a small bounded, versioned consolidation. This keeps
    /// the persona anchored but no longer frozen: it settles a little each time
    /// reflection sees meaningful events.
    async fn consolidate_self_model(&self, input: &ReflectionInput) -> anyhow::Result<()> {
        let Some(current) = self.services.self_model.get().await? else {
            return Ok(());
        };
        let weight = (input.recent_events.len() as f32 / 8.0).clamp(0.0, 1.0);
        // 标定账本在这里读：`advance_self_model` 是同步的（好让它能被单测直接驱动），
        // 而读库要 await，所以加载放在这一层。
        let mut calibration =
            yunxi_core::CalibrationLedger::new(yunxi_core::CalibrationTuning::default());
        if let Some(store) = super::calibration_store()
            && let Ok(records) = yunxi_core::CalibrationStore::load(store.as_ref()).await
        {
            calibration.restore(records);
        }
        let consolidated = advance_self_model(
            &current,
            self.self_efficacy.snapshot(),
            &calibration,
            input.requested_at,
            weight,
        )?;
        match self
            .services
            .self_model
            .put(&consolidated, Some(current.version()))
            .await
        {
            Ok(_) => kovi::log::info!(
                "Yunxi Mind self model consolidated: events={} version={}->{}",
                input.recent_events.len(),
                current.version(),
                consolidated.version(),
            ),
            Err(error) => {
                // Optimistic concurrency: another reflection advanced the self
                // model first; a later reflection consolidates again.
                kovi::log::debug!("Yunxi Mind self model consolidation skipped: {error}");
            }
        }
        Ok(())
    }

    fn reflection_due(&self, scope: MindScope, now: DateTime<Utc>) -> bool {
        self.last_reflections
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .get(&scope)
            .is_none_or(|last| {
                now.signed_duration_since(*last)
                    >= Duration::minutes(self.config.reflection_min_interval_minutes() as i64)
            })
    }

    /// 记一次**反思评估**——不论结论是"值得"、"不值得"，还是中途失败。
    ///
    /// `reflection_due` 读的就是这张表，所以**写它的时机就是节流的全部内容**。
    ///
    /// 两个调用点各管一半：
    /// - `trigger_reflection` 的 `Ok(None)` 那一支（"到期了但没有可反思的输入"——
    ///   这条根本没进队列）；
    /// - `process_next_reflection` 的**出队那一刻**（进了队列的都算"看过"，
    ///   于是成功、失败、刻意的提前返回不再各写各的）。
    ///
    /// **为什么不是"只在跑完时写"**：原实现只在反思真的跑完时写，于是"不值得"这条
    /// 稳态路径永远不写 ⇒ `reflection_due` 恒为真 ⇒ 每个 idle 拍（`[proactive]
    /// check_interval_secs = 300`）都把同一个作用域重新评估一遍。而评估的过程里
    /// **会先发出一记"未了结判定"的模型调用**（`reflection_input` 里那句 spawn
    /// 在闸门**之前**），所以这不是空转，是真花钱。
    ///
    /// 真机三天（2026-09-22~24）的读数：
    ///
    /// | | 次数 |
    /// |---|---|
    /// | 反思真的跑完 | **43** |
    /// | 判定"不值得"被跳过 | **1,576** |
    /// | 网关调用里 `purpose=reflection_unresolved` | **686**（占全部调用 31%）|
    ///
    /// 43 : 1,576 就是那个洞的大小。改成"评估过就写"之后，
    /// `reflection_min_interval_minutes`（默认 60）才真的等于"每个作用域每小时最多
    /// 评估一次"——也就是它一直被写成、而从来没有真正成立过的那个意思。
    fn record_reflection_attempt(&self, scope: MindScope, at: DateTime<Utc>) {
        let mut reflections = self
            .last_reflections
            .lock()
            .unwrap_or_else(|lock| lock.into_inner());
        if !reflections.contains_key(&scope)
            && reflections.len() >= MAX_TRACKED_SCOPES
            && let Some(oldest) = reflections
                .iter()
                .min_by_key(|(_, reflected_at)| **reflected_at)
                .map(|(scope, _)| *scope)
        {
            reflections.remove(&oldest);
        }
        reflections.insert(scope, at);
    }

    async fn empty_proposal(
        &self,
        scope: MindScope,
        proposed_at: DateTime<Utc>,
        trace: TraceContext,
    ) -> Result<ReflectionProposal, yunxi_core::MindStoreError> {
        Ok(ReflectionProposal {
            base_snapshot_version: self.services.consolidation.current_version().await?,
            scope,
            episodes: Vec::new(),
            belief_updates: Vec::new(),
            preference_updates: Vec::new(),
            interest_updates: Vec::new(),
            open_question_updates: Vec::new(),
            agenda_updates: Vec::new(),
            reason_tags: Vec::new(),
            proposed_at,
            trace,
        })
    }

    async fn consolidate_retry(
        &self,
        mut proposal: ReflectionProposal,
    ) -> Result<(), ConsolidationError> {
        let episodes = proposal.episodes.clone();
        for attempt in 0..2 {
            match self
                .consolidation
                .consolidate(&self.services, &proposal)
                .await
            {
                Ok(_) => {
                    // **固化**：把这一批情节里最值得的那几条升格成长期记忆。
                    // `Consolidation` 只把情节写进 `EpisodeStore`，而情节永远不会
                    // 自己变成她能回忆起来的东西——这一步是"经历 → 记忆"那条链
                    // 的最后一环。放在这里而不是别处，是因为"哪一批情节属于同一次
                    // 反思"只有这里知道。
                    self.promote_reflected_episodes(&episodes).await;
                    // 痕迹那本账在**同一个节拍**上结算：成熟的那几片各自变成
                    // 一条长期记忆。放在这里而不是每条消息的热路径上，是因为
                    // 写记忆是有代价的动作（见 `yunxi_core::memory_trace`）。
                    self.settle_memory_traces().await;
                    return Ok(());
                }
                Err(ConsolidationError::StaleSnapshot { .. }) if attempt == 0 => {
                    proposal.base_snapshot_version =
                        self.services.consolidation.current_version().await?;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("bounded consolidation retry returns from each branch")
    }

    /// 把刚固化的那批情节升格成长期记忆。
    ///
    /// 判据（记什么、记多重、几条）全部在 Core 里算好
    /// （[`yunxi_core::promote_episodes`]），这里只做两件宿主才知道的事：
    /// 从关系状态折出"这段情节里的人对她有多要紧"，以及落库的时机。
    ///
    /// 失败只记日志、不影响这次反思：升格是**加分项**，它挂掉不该把已经成功的
    /// 固化一起带走。
    async fn promote_reflected_episodes(&self, episodes: &[Episode]) {
        if episodes.is_empty() {
            return;
        }
        let Some(store) = crate::yunxi::memory_store() else {
            return;
        };
        let context = match self.promotion_relationship_weight(episodes).await {
            Ok(weight) => weight,
            Err(error) => {
                kovi::log::debug!("Yunxi Memory promotion weight unavailable: {error}");
                yunxi_core::EpisodePromotionContext::default()
            }
        };
        match yunxi_core::promote_episodes_into(
            episodes,
            store.as_ref(),
            context,
            yunxi_core::EncodingTuning::default(),
            yunxi_core::MAX_EPISODE_PROMOTIONS,
        )
        .await
        {
            Ok(promoted) if !promoted.is_empty() => kovi::log::info!(
                "Yunxi Memory promotion: {} of {} episodes became long-term memories (weight={:.2})",
                promoted.len(),
                episodes.len(),
                context.relationship_weight,
            ),
            Ok(_) => {}
            Err(error) => {
                kovi::log::warn!("Yunxi Memory promotion failed: {error}");
            }
        }
    }

    /// **结算痕迹：成熟的那几片变成长期记忆。**
    ///
    /// 这是 `Event → Trace → Accumulation → Reflection → Consolidation →
    /// Long-term Memory` 的最后一跳。判据（哪几片成熟、谁和谁相关、继承多强的
    /// 强度、覆盖到哪几条）全在 Core 里算好（`yunxi_core::plan_consolidations`），
    /// 这里只做宿主才知道的三件事：列哪些作用域的痕迹、给归纳**组织语言**、
    /// 落库并把指向记回痕迹上。
    ///
    /// # 分两支，为的就是省一次模型调用
    ///
    /// - [`yunxi_core::MemoryConsolidation::Direct`]：**单片成熟痕迹直接用那句话
    ///   落库，不调用模型**。它的 `activation` 到门槛本身就意味着"同一件事多次
    ///   发生"——重复已经由累加表达过了，摘要就是这件事真实出现时的那句话。
    /// - [`yunxi_core::MemoryConsolidation::Group`]：同作用域同类别的多条相关痕迹
    ///   **归纳成一条**，为这一群调用**一次**模型（`memory_consolidation`）。
    ///   "他老是这样"这种稳定事实，单看任何一条经历都读不出来。
    ///
    /// # 证据链
    ///
    /// 归纳是一次语言压缩，压错了要能回到原始那句话去核对，否则长期记忆就成了
    /// 无法追溯的"模型幻觉事实"。所以：提示词里给的是痕迹自己的原始措辞，落库后
    /// **`group.members` 里的每一条痕迹都被记上这条记忆的 id**（包括因为预算没进
    /// 提示词的那些——漏掉一条，它下一拍又成熟、又独立成组，同一次归纳会被写第二
    /// 遍）。之后用 `yunxi_core::source_traces` 就能反向查出这条记忆的全部来源。
    ///
    /// 失败只记日志：升格是加分项，不该把已经成功的反思一起带走。
    async fn settle_memory_traces(&self) {
        let (Some(traces), Some(memories)) = (
            crate::yunxi::memory_trace_store(),
            crate::yunxi::memory_store(),
        ) else {
            return;
        };
        let now = Utc::now();
        let tuning = yunxi_core::TraceTuning::default();
        // 最近动过的那些；结算本身不关心它是哪个作用域的。
        //
        // 写入面在 2026-09-24 变宽了一次：`last_reflections` 从"反思跑完"改成
        // "评估过就写"（见 `record_reflection_attempt`）。所以现在这里也包含
        // "评估了但判定不值得"的会话——按上一句的口径那更准确（她确实看过这个会话），
        // 但它是一个**顺带的**行为变化，不是这次改动的目的。
        let scopes = self
            .last_reflections
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .keys()
            .copied()
            .map(mind_scope_to_memory_scope)
            .collect::<Vec<_>>();
        if scopes.is_empty() {
            return;
        }
        let listed = match yunxi_core::MemoryTraceStore::list(
            traces.as_ref(),
            &scopes,
            now - chrono::Duration::days(TRACE_SETTLEMENT_LOOKBACK_DAYS),
            yunxi_core::MAX_MEMORY_TRACE_LIST,
        )
        .await
        {
            Ok(listed) => listed,
            Err(error) => {
                kovi::log::debug!("Yunxi memory traces unavailable: {error}");
                return;
            }
        };
        // 先清掉早就没动静、又一直没成熟的那几条。这一步不写任何记忆。
        for trace in &listed {
            if matches!(
                yunxi_core::settle(trace, now, tuning),
                Some(yunxi_core::TraceSettlement::Dropped)
            ) {
                let _ = yunxi_core::MemoryTraceStore::delete(
                    traces.as_ref(),
                    trace.scope(),
                    trace.key(),
                )
                .await;
            }
        }

        let plan = yunxi_core::plan_consolidations(&listed, now, tuning);
        let mut promoted = 0usize;
        let mut consolidated = 0usize;
        for step in &plan {
            match step {
                yunxi_core::MemoryConsolidation::Direct { trace } => {
                    let Ok(draft) =
                        yunxi_core::promoted_draft(trace, trace.summary(), trace.last_seen())
                    else {
                        continue;
                    };
                    let Some(memory_id) = remember_trace_memory(memories.as_ref(), &draft).await
                    else {
                        continue;
                    };
                    // 指向记回去：下一次同类事走的是强化，不是再写一条。
                    let marked = trace.marked_promoted(memory_id);
                    let _ = yunxi_core::MemoryTraceStore::upsert(traces.as_ref(), &marked).await;
                    promoted += 1;
                }
                yunxi_core::MemoryConsolidation::Group(group) => {
                    // **模型给的先校验，不行就用确定性兜底。** 成熟痕迹不能因为
                    // 一次模型故障、一次超时，或一句不中性的归纳就停在原地——它们
                    // 已经攒够了分量，只是这一拍没人替它们组织语言。四道判据
                    // （非空/超长、第一人称与叙述口吻、相对时间、具体事实必须有
                    // 出处）与兜底都在 Core 里，这里只负责落库。
                    let proposed = self.consolidate_group(group).await;
                    let (content, source) =
                        yunxi_core::resolve_consolidation_content(group, proposed.as_deref());
                    if source == yunxi_core::ConsolidationSource::Fallback {
                        kovi::log::warn!(
                            "Yunxi memory consolidation fell back to the strongest experience \
                             (scope={:?} kind={} proposed={})",
                            group.scope,
                            group.kind.as_str(),
                            proposed.is_some(),
                        );
                    }
                    let Ok(draft) = yunxi_core::consolidated_draft(group, &content) else {
                        continue;
                    };
                    let Some(memory_id) = remember_trace_memory(memories.as_ref(), &draft).await
                    else {
                        continue;
                    };
                    // 覆盖到的每一条都指回同一条记忆——**包括没进提示词的那些**。
                    for key in &group.members {
                        let Some(trace) = listed
                            .iter()
                            .find(|trace| trace.key() == key && trace.scope() == group.scope)
                        else {
                            continue;
                        };
                        let _ = yunxi_core::MemoryTraceStore::upsert(
                            traces.as_ref(),
                            &trace.marked_promoted(memory_id),
                        )
                        .await;
                    }
                    promoted += 1;
                    consolidated += 1;
                }
            }
        }
        if promoted > 0 {
            kovi::log::info!(
                "Yunxi trace promotion: {promoted} of {} traces became long-term memories \
                 ({consolidated} of them consolidated from several experiences)",
                listed.len(),
            );
        }
    }

    /// 把一群相关经历归纳成**一句**长期记忆。**一次归纳只调用一次模型。**
    ///
    /// fail-soft：调用失败、超时、模型报错、空输出，一律返回 `None` 让调用方跳过
    /// 这一群——归纳是加分项，不该把这次反思里其它确定性的部分一起带走。
    async fn consolidate_group(&self, group: &yunxi_core::ConsolidationGroup) -> Option<String> {
        let mut messages = consolidation_messages(group);
        let response = crate::model::llm_trace::with_purpose(
            "memory_consolidation",
            kovi::tokio::time::timeout(
                CONSOLIDATION_MODEL_TIMEOUT,
                crate::model::utils::params_model_with_plain_style_context(
                    &mut messages,
                    Some(CONSOLIDATION_MAX_TOKENS),
                    &[],
                    None,
                    None,
                ),
            ),
        )
        .await
        .ok()?;
        if crate::model::utils::is_model_error_response(&response.content) {
            return None;
        }
        let content = response.content.trim();
        if content.is_empty() {
            return None;
        }
        Some(content.to_owned())
    }

    /// 这批情节里的人对她有多要紧——取其中**最亲近**的那一个。
    ///
    /// 取最大而不是平均：一段情节里只要有一个她在意的人，它就比一段全是生人的
    /// 情节更值得记住；平均会被"顺便在场的陌生人"稀释掉。
    async fn promotion_relationship_weight(
        &self,
        episodes: &[Episode],
    ) -> anyhow::Result<yunxi_core::EpisodePromotionContext> {
        let Some(store) = crate::yunxi::relation_store() else {
            return Ok(yunxi_core::EpisodePromotionContext::default());
        };
        let mut weight: f32 = 0.0;
        for episode in episodes {
            for person_id in episode
                .participants()
                .iter()
                .take(MAX_PROMOTION_PARTICIPANTS)
            {
                let Ok(Some(relation)) = store.get(*person_id).await else {
                    continue;
                };
                let closeness = (relation.familiarity + relation.affinity + relation.trust) / 3.0;
                weight = weight.max(closeness.clamp(0.0, 1.0));
            }
        }
        Ok(yunxi_core::EpisodePromotionContext::new(weight)?)
    }

    async fn can_upsert_belief(
        &self,
        proposition: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let draft = Belief::new(
            BeliefId::new(),
            MindScope::Global,
            proposition,
            0.5,
            0.25,
            BeliefSource::Inference,
            Vec::new(),
            None,
            now,
        )?;
        if self
            .services
            .beliefs
            .find_by_key(MindScope::Global, draft.proposition_key())
            .await?
            .is_some()
        {
            return Ok(true);
        }
        Ok(self
            .services
            .beliefs
            .relevant(
                &[MindScope::Global],
                "",
                now,
                self.config.max_learned_beliefs_per_scope(),
            )
            .await?
            .len()
            < self.config.max_learned_beliefs_per_scope())
    }

    async fn can_upsert_preference(
        &self,
        subject: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let draft = Preference::new(
            yunxi_core::PreferenceId::new(),
            subject,
            0.0,
            0.1,
            0.4,
            0.25,
            PreferenceSource::Experience,
            now,
        )?;
        if self
            .services
            .preferences
            .find_by_key(draft.subject_key())
            .await?
            .is_some()
        {
            return Ok(true);
        }
        Ok(self
            .services
            .preferences
            .relevant("", self.config.max_preferences())
            .await?
            .len()
            < self.config.max_preferences())
    }

    async fn can_upsert_interest(&self, topic: &str, now: DateTime<Utc>) -> anyhow::Result<bool> {
        let draft = Interest::new(
            yunxi_core::InterestId::new(),
            topic,
            0.2,
            0.03,
            0.5,
            MindSource::Inference,
            now,
        )?;
        if self
            .services
            .interests
            .find_by_key(draft.topic_key())
            .await?
            .is_some()
        {
            return Ok(true);
        }
        Ok(self
            .services
            .interests
            .relevant("", self.config.max_interests())
            .await?
            .len()
            < self.config.max_interests())
    }

    async fn create_curiosity(
        &self,
        scope: MindScope,
        person_id: yunxi_core::PersonId,
        question: String,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<CuriosityItem>> {
        let (subject, conversation_id) = match scope {
            MindScope::Person { .. } => (Some(person_id), None),
            MindScope::Conversation { conversation_id } => (None, Some(conversation_id)),
            MindScope::Global => (None, None),
        };
        let draft = CuriosityItem::new(
            CuriosityId::new(),
            question,
            subject,
            conversation_id,
            0.55,
            now,
            Some(now + Duration::days(CURIOSITY_TTL_DAYS)),
        )?;
        if let Some(existing) = self
            .services
            .curiosities
            .find_open_by_key(scope, draft.question_key())
            .await?
        {
            return Ok(Some(existing));
        }
        let open = self
            .services
            .curiosities
            .list_open(&[scope], now, self.config.max_curiosity_per_person())
            .await?;
        if open.len() >= self.config.max_curiosity_per_person()
            || open.iter().any(|item| {
                now.signed_duration_since(item.updated_at())
                    < Duration::minutes(self.config.question_cooldown_minutes() as i64)
            })
        {
            return Ok(None);
        }
        let stored = self.services.curiosities.put(&draft, None).await?;
        Ok(Some(stored))
    }

    async fn create_open_question(
        &self,
        scope: MindScope,
        question: String,
        now: DateTime<Utc>,
        trace: TraceContext,
    ) -> anyhow::Result<Option<OpenQuestion>> {
        let draft =
            OpenQuestion::new(OpenQuestionId::new(), scope, question, Vec::new(), 0.6, now)?;
        if let Some(existing) = self
            .services
            .open_questions
            .find_open_by_key(scope, draft.question_key())
            .await?
        {
            return Ok(Some(existing));
        }
        let open = self
            .services
            .open_questions
            .list_open(&[scope], self.config.max_open_questions_per_scope())
            .await?;
        if open.len() >= self.config.max_open_questions_per_scope()
            || open.iter().any(|item| {
                now.signed_duration_since(item.updated_at())
                    < Duration::minutes(self.config.question_cooldown_minutes() as i64)
            })
        {
            return Ok(None);
        }
        let mut proposal = self.empty_proposal(scope, now, trace).await?;
        proposal
            .open_question_updates
            .push(OpenQuestionUpdateProposal {
                operation: OpenQuestionOperation::Upsert,
                question_id: None,
                expected_version: None,
                scope,
                question: draft.question().to_owned(),
                related_beliefs: Vec::new(),
                salience: draft.salience(),
            });
        self.consolidate_retry(proposal).await?;
        self.services
            .open_questions
            .find_open_by_key(scope, draft.question_key())
            .await
            .map_err(Into::into)
    }

    /// **把"这件事还没了结"落成一条未结之事**（`reflection_unresolved` 问出来的结论）。
    ///
    /// 这是"未结之事"这条链上**唯一一个以"一段经历"为键**的入口：别的调用点都要
    /// "已经存在的实体"（未结线索/目标/兴趣/重要记忆），而它只要一次反思问出的结论。
    ///
    /// `what` 只进日志：`UnresolvedConversation` 的身份是**会话**（键是会话 id），
    /// 那件事的具体说法由这条日志留痕。
    pub(crate) async fn note_unresolved_experience(
        &self,
        scope: yunxi_core::MindScope,
        conversation_id: yunxi_core::ConversationId,
        what: &str,
    ) -> anyhow::Result<()> {
        let created = self
            .ensure_agenda(
                scope,
                yunxi_core::AgendaSubject::UnresolvedConversation(conversation_id),
                yunxi_core::AgendaSource::Reflection,
                // 她自己反思里认出来的事：摆上台面（0.6），但初期不稳（0.4，可以随时间沉下去）。
                0.6,
                0.4,
                chrono::Utc::now(),
                TraceContext::root(EventId::new()),
            )
            .await?;
        if created {
            kovi::log::info!("[UNRESOLVED] 建了一条未结之事：{what}");
        } else {
            // **去重命中也要留一行**（2026-09-24 补）：`ensure_agenda` 按 `dedupe_key` 去重，
            // 同一个会话里"还没了结的那件事"只会有一条 ⇒ 之后每次问出同一件事都是"已存在"。
            // 此前这一支**什么都不打**，于是真机上出现过"187 次调用 / 1 行判定 / 0 行建了"——
            // 看上去像"探针空转"，实际是**问出了同一件事、被正确去重**。
            // 一次静默背后可能是几件不同的事（§9.198 / §9.179 同族），这一格补上。
            kovi::log::info!("[UNRESOLVED] 已有同一条未结之事（去重命中）：{what}");
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_agenda(
        &self,
        scope: MindScope,
        subject: AgendaSubject,
        source: AgendaSource,
        salience: f32,
        stability: f32,
        now: DateTime<Utc>,
        trace: TraceContext,
    ) -> anyhow::Result<bool> {
        if self
            .services
            .agenda
            .find_active_by_key(scope, &subject.dedupe_key())
            .await?
            .is_some()
        {
            return Ok(false);
        }
        if self
            .services
            .agenda
            .list_active(
                &[scope],
                DateTime::<Utc>::MAX_UTC,
                self.config.max_agenda_for_scope(scope),
            )
            .await?
            .len()
            >= self.config.max_agenda_for_scope(scope)
        {
            return Ok(false);
        }
        let mut proposal = self.empty_proposal(scope, now, trace).await?;
        proposal.agenda_updates.push(AgendaUpdateProposal {
            operation: AgendaOperation::Activate,
            item_id: None,
            expected_version: None,
            scope,
            subject,
            salience,
            activation: salience,
            stability,
            source,
            defer_until: None,
        });
        self.consolidate_retry(proposal).await?;
        self.metrics.agenda_updates.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    async fn question_agenda_available(
        &self,
        question_id: OpenQuestionId,
        scope: MindScope,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        Ok(self
            .services
            .agenda
            .find_active_by_key(
                scope,
                &AgendaSubject::OpenQuestion(question_id).dedupe_key(),
            )
            .await?
            .is_some_and(|item| item.is_available_at(now)))
    }

    async fn curiosity_agenda_available(
        &self,
        curiosity_id: CuriosityId,
        scope: MindScope,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        Ok(self
            .services
            .agenda
            .find_active_by_key(scope, &AgendaSubject::Curiosity(curiosity_id).dedupe_key())
            .await?
            .is_some_and(|item| item.is_available_at(now)))
    }

    async fn mark_proactive_used_inner(
        &self,
        reference: MindProactiveReference,
    ) -> anyhow::Result<()> {
        let now = Utc::now();
        // Pin the erasure epoch through the read and write. If deletion has
        // already started, the stored barrier rejects the late delivery
        // callback; if deletion starts later, it waits and then removes this
        // update with the rest of the scope.
        let barrier = self.barrier.read().await;
        match reference {
            MindProactiveReference::Curiosity(id) => {
                if let Some(item) = self.services.curiosities.get(id).await?
                    && item.status() == CuriosityStatus::Open
                    && !barrier.blocks_origin(item.subject(), item.conversation_id())
                {
                    let updated = item.transition(CuriosityStatus::Asked, now)?;
                    self.services
                        .curiosities
                        .put(&updated, Some(item.version()))
                        .await?;
                }
            }
            MindProactiveReference::OpenQuestion(id) => {
                let Some(question) = self.services.open_questions.get(id).await? else {
                    return Ok(());
                };
                if barrier.blocks_scope(question.scope()) {
                    return Ok(());
                }
                let key = AgendaSubject::OpenQuestion(id).dedupe_key();
                if let Some(item) = self
                    .services
                    .agenda
                    .find_active_by_key(question.scope(), &key)
                    .await?
                {
                    let updated = item.with_cooldown(
                        Some(
                            now + Duration::minutes(self.config.question_cooldown_minutes() as i64),
                        ),
                        now,
                    )?;
                    self.services
                        .agenda
                        .put(&updated, Some(item.version()))
                        .await?;
                }
            }
            MindProactiveReference::Agenda(id) => {
                if let Some(item) = self.services.agenda.get(id).await?
                    && !item.status().is_terminal()
                {
                    if barrier.blocks_scope(item.scope()) {
                        return Ok(());
                    }
                    let updated = item.with_cooldown(
                        Some(
                            now + Duration::minutes(self.config.question_cooldown_minutes() as i64),
                        ),
                        now,
                    )?;
                    self.services
                        .agenda
                        .put(&updated, Some(item.version()))
                        .await?;
                }
            }
        }
        self.metrics.proactive_uses.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn mark_decision_used_inner(
        &self,
        reference: MindDecisionReference,
    ) -> anyhow::Result<()> {
        match reference {
            MindDecisionReference::Agenda(id) => {
                self.mark_proactive_used_inner(MindProactiveReference::Agenda(id))
                    .await
            }
            MindDecisionReference::OpenQuestion(id) => {
                self.mark_proactive_used_inner(MindProactiveReference::OpenQuestion(id))
                    .await
            }
            MindDecisionReference::Interest(id) => {
                let now = Utc::now();
                let barrier = self.barrier.read().await;
                let subject = AgendaSubject::Interest(id);
                if let Some(item) = self
                    .services
                    .agenda
                    .find_active_by_key(MindScope::Global, &subject.dedupe_key())
                    .await?
                    && !barrier.blocks_scope(item.scope())
                {
                    let updated = item.with_cooldown(
                        Some(
                            now + Duration::minutes(self.config.question_cooldown_minutes() as i64),
                        ),
                        now,
                    )?;
                    self.services
                        .agenda
                        .put(&updated, Some(item.version()))
                        .await?;
                }
                Ok(())
            }
        }
    }
}

impl MindSnapshotProvider for MindRuntime {
    fn snapshot<'a>(&'a self, request: &'a MindSnapshotRequest) -> MindSnapshotFuture<'a> {
        Box::pin(async move {
            // The runtime owns this tally and hands it over on every request;
            // keep it for the moment consolidation advances the self model.
            self.self_efficacy.observe(request.self_efficacy());
            let barrier = self.barrier.read().await;
            if barrier.blocks_origin(request.person_id(), request.conversation_id())
                || request
                    .scopes()
                    .iter()
                    .any(|scope| barrier.blocks_scope(*scope))
            {
                self.metrics
                    .blocked_snapshots
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(MindSnapshot::empty());
            }
            let started = Instant::now();
            let result = self.snapshot_provider.snapshot(request).await;
            let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            self.metrics
                .snapshot_requests
                .fetch_add(1, Ordering::Relaxed);
            self.metrics
                .snapshot_latency_total_micros
                .fetch_add(elapsed, Ordering::Relaxed);
            self.metrics
                .snapshot_latency_max_micros
                .fetch_max(elapsed, Ordering::Relaxed);
            self.metrics
                .snapshot_latency_last_micros
                .store(elapsed, Ordering::Relaxed);
            result
        })
    }
}

#[derive(Debug)]
pub(crate) struct MindErasureGuard {
    runtime: Arc<MindRuntime>,
    person_id: Option<yunxi_core::PersonId>,
    conversation_ids: Vec<yunxi_core::ConversationId>,
    finished: bool,
}

impl MindErasureGuard {
    pub(crate) async fn finish(mut self) {
        self.runtime
            .finish_erasure(self.person_id, &self.conversation_ids)
            .await;
        self.finished = true;
    }
}

impl Drop for MindErasureGuard {
    fn drop(&mut self) {
        if !self.finished {
            kovi::log::warn!(
                "Yunxi Mind erasure guard dropped unfinished; affected scopes remain fail-closed"
            );
        }
    }
}

fn proposal_is_empty(proposal: &ReflectionProposal) -> bool {
    proposal.episodes.is_empty()
        && proposal.belief_updates.is_empty()
        && proposal.preference_updates.is_empty()
        && proposal.interest_updates.is_empty()
        && proposal.open_question_updates.is_empty()
        && proposal.agenda_updates.is_empty()
}

/// Advances the self model with what reflection just observed and what her own
/// finished tasks have said about her.
///
/// The one place experience turns into self-knowledge: consolidation nudges the
/// traits and values, and a pattern of unfinished work becomes a limitation she
/// can act on. Split out from the store plumbing so the rule itself is testable.
fn advance_self_model(
    current: &yunxi_core::SelfModel,
    evidence: SelfEfficacyEvidence,
    calibration: &yunxi_core::CalibrationLedger,
    now: chrono::DateTime<chrono::Utc>,
    weight: f32,
) -> Result<yunxi_core::SelfModel, yunxi_core::MindValidationError> {
    // **一次修订、一次版本自增。** 存储的乐观并发契约是"带上去的版本必须正好是
    // 库里那个 + 1"，而两个 `with_*` 组合子各自都会 +1：串起来再存一次就变成 +2，
    // `put` 会被如实拒成 `VersionConflict`，于是自我模型永久冻结——局限永远落不
    // 进去，去重分支永不命中，自己不会好。所以走 Core 那条"一次修订"的入口。
    //
    // **自我看法那一路（2026-09-18 第 7 项）**：`SelfBelief`（"她觉得自己是什么样"）
    // 此前整条是断的——类型、校验、快照读侧全在，没有生产者。现在由
    // `self_belief_observations` 从**已经算好的读数**里折出来，**不经过模型**。
    //
    // 两路证据都在这里合起来：效能随 `evidence` 进来，标定由调用方读好传进来
    // （**"反证据压得回去"这条要求由标定那一路承担**——效能是累计计数，只增不减，
    // 只能作反对证据）。
    //
    // 观察**与巩固合进同一次修订**：`put` 要求版本正好是库里那个 + 1，
    // 每条观察各走一次 `observe_self_belief` 会各抬一版，串起来就成了 +N。
    let observations = yunxi_core::self_belief_observations(
        calibration,
        evidence,
        now,
        yunxi_core::SelfEvidenceTuning::default(),
    );
    current.with_consolidated_limitations_and_beliefs(
        now,
        weight,
        learned_limitations(evidence),
        &observations,
        yunxi_core::ConfidenceTuning::default(),
    )
}

/// How a tally of unfinished work turns into something she knows about herself.
///
/// Only patterns become limitations, and only ones she can act on: "I run out of
/// steps on things that need several of them" changes how she should behave
/// (say so earlier, ask before promising), while "a tool errored" would not.
/// The wording lives here rather than in Core because it is her voice.
fn learned_limitations(evidence: SelfEfficacyEvidence) -> Vec<&'static str> {
    let mut learned = Vec::new();
    if evidence.unfinished_tasks >= yunxi_core::MIN_UNFINISHED_TASKS_FOR_LIMITATION {
        learned.push("我在需要连着好几步才能办成的事情上，有时步数用光了也还没给出答复。");
    }
    if evidence.stuck_tasks >= yunxi_core::MIN_UNFINISHED_TASKS_FOR_LIMITATION {
        learned.push("我在需要外部资料的时候，容易反复试同一条走不通的路。");
    }
    learned
}

fn mind_snapshot_signature(snapshot: &MindSnapshot) -> [u8; 32] {
    let mut entries = Vec::new();
    if let Some(model) = snapshot.self_model() {
        entries.push(format!("self:{}", model.version()));
    }
    entries.extend(
        snapshot
            .beliefs()
            .iter()
            .map(|item| format!("belief:{}:{}", item.id, item.version)),
    );
    entries.extend(
        snapshot
            .preferences()
            .iter()
            .map(|item| format!("preference:{}:{}", item.id, item.version)),
    );
    entries.extend(
        snapshot
            .interests()
            .iter()
            .map(|item| format!("interest:{}:{}", item.id, item.version)),
    );
    entries.extend(
        snapshot
            .open_questions()
            .iter()
            .map(|item| format!("question:{}:{}", item.id, item.version)),
    );
    entries.extend(
        snapshot
            .agenda()
            .iter()
            .map(|item| format!("agenda:{}:{}", item.id, item.version)),
    );
    entries.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update(format!("mode:{:?}", snapshot.influence_mode()));
    for entry in entries {
        hasher.update([0]);
        hasher.update(entry.as_bytes());
    }
    hasher.finalize().into()
}

fn message_salience(message: &yunxi_core::MessageReceivedEvent) -> f32 {
    if message.stop_requested {
        1.0
    } else if message.explicit_request || message.replies_to_agent {
        0.8
    } else if message.addressed_to_agent {
        0.7
    } else {
        0.35
    }
}

fn bounded_summary(value: &str) -> String {
    let value = value.trim();
    let mut summary = value.chars().take(512).collect::<String>();
    if summary.is_empty() {
        summary.push_str("non-text conversation event");
    }
    summary
}

/// 模型对一条立场提案的说法。解析失败的整条丢弃，不猜。
#[derive(Debug, Clone, PartialEq)]
struct StanceCandidate {
    kind: StanceKind,
    proposition: String,
    target: Option<String>,
    /// 只有 `relation` 用：她观察到的"这个人怎么对她"。
    ///
    /// 为什么不塞进 `proposition`：相处结论**不是**她的立场（进 `yunxi_beliefs`
    /// 会被 `global_state_text_rejection` 拒掉），它落自己的表，且明确不参与门控。
    /// 两个出口分开，以后才不会有人顺手把两者混在一起。
    note: Option<String>,
    confidence_milli: i32,
    /// 这条新命题是评价性立场还是**事实性判断**（可被证据判真伪）。
    ///
    /// 只有 `form` / `change` 用得上：它们造新看法。`reinforce` / `challenge` /
    /// `retract` 打在已有看法上，nature 一律以已存的那条为准
    /// （`Consolidation::prepare_belief`），模型在这几条上说什么都不作数。
    nature: BeliefNature,
    /// 这条看法凭的是**哪几条记得的事**：`【你还记得的事】`里的编号，已转成 0 基。
    ///
    /// 空 = 模型没指明根据，此时退回"按最近的经历算"（也就是一直以来的行为）。
    /// 越界或重复的编号在解析时就被清掉，解析不了不丢整条候选——看法本身仍然有效，
    /// 只是证据退回经历那一路。
    basis: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StanceKind {
    /// 这段经历让她形成了新看法。
    Form,
    /// 已有看法被再次印证。
    Reinforce,
    /// 有人不同意某条已有看法——**只是有人不同意，不代表她改变看法**。
    Challenge,
    /// 她自己真的改主意了。
    Change,
    /// 与某个具体的人相处下来的结论（**可读记录，不参与门控**）。
    ///
    /// 原来这里写的是"不写关于具体人的判断——那是记忆，不是看法"。那句话对**立场**
    /// 依然成立（`form` 里写人就该被拒），但结论本身不该没有出口：张力只说得出
    /// "有人对她持续不友好"，说不出"她怎么看他"。所以给它一种候选、一张自己的表。
    Relation,
}

/// 立场形成的提示词：给她的经历，让她自己下判断。
///
/// 刻意把 `challenge` 和 `change` 分开写：前者是"有人不同意"，后者是"我被说服了"。
/// 混在一起就是那个经典的迎合——A 说好她说对，B 说烂她说确实。
fn stance_formation_messages(
    input: &ReflectionInput,
    existing: &[Belief],
) -> Vec<crate::model::BotMemory> {
    use crate::model::Roles;
    let mut experience = String::new();
    for event in input.recent_events.iter().rev().take(8) {
        experience.push_str(&format!("- {}\n", candidate_preview(&event.summary)));
    }
    // **三路上下文从这里开始真的有读者。** 在这之前它们被召回、被投影成字符串、
    // 然后一路没人看：每个 scope 每次反思白读三次库（见 `load_v1_context`）。
    //
    // 记忆带**编号**，模型可以按编号指明"这条看法凭的是哪几件记得的事"，于是
    // 那些记忆能作为证据落到提案上（`basis`）。未结事项与目标只是背景，不编号、
    // 也不作为证据——它们是"她在等什么、在追什么"，不是"她凭什么这么想"。
    let mut memories = String::new();
    for (index, memory) in input.salient_memories.iter().enumerate() {
        memories.push_str(&format!(
            "[{}] {}\n",
            index + 1,
            candidate_preview(&memory.summary)
        ));
    }
    let mut pending = String::new();
    for summary in input
        .open_loop_summaries
        .iter()
        .take(MAX_REFLECTION_CONTEXT_LINES)
    {
        pending.push_str(&format!("- {}\n", candidate_preview(summary)));
    }
    for title in input
        .goal_summaries
        .iter()
        .take(MAX_REFLECTION_CONTEXT_LINES)
    {
        pending.push_str(&format!("- （目标）{}\n", candidate_preview(title)));
    }
    let mut stances = String::new();
    if existing.is_empty() {
        stances.push_str("（你目前还没有形成任何看法）\n");
    } else {
        for belief in existing.iter().take(16) {
            stances.push_str(&format!(
                "- {}（置信 {:.2}，被挑战 {} 次）\n",
                belief.proposition(),
                belief.confidence(),
                belief.contradiction_count()
            ));
        }
    }
    let system = "你在独处，回想刚刚发生的事。只输出一个 JSON 数组，不要解释、不要代码块；\
立场最多 3 条，相处结论最多 2 条。\n\
每条的形式：\n\
{\"kind\":\"form\",\"proposition\":\"我认为……\",\"confidence_milli\":120}\n\
{\"kind\":\"form\",\"proposition\":\"我认为……\",\"basis\":[1,3],\"confidence_milli\":120}\n\
{\"kind\":\"form\",\"proposition\":\"……是可验证的事实\",\"nature\":\"fact\",\"confidence_milli\":120}\n\
{\"kind\":\"reinforce\",\"target\":\"某条已有看法的原文\",\"confidence_milli\":80}\n\
{\"kind\":\"challenge\",\"target\":\"某条已有看法的原文\",\"confidence_milli\":100}\n\
{\"kind\":\"change\",\"target\":\"你原来那条看法的原文\",\"proposition\":\"我认为……（以前我觉得……）\",\"confidence_milli\":150}\n\
{\"kind\":\"relation\",\"target\":\"某个人的显示名或 QQ 号\",\"note\":\"你观察到这个人怎么对你\",\"confidence_milli\":100}\n\
basis 只在 form/change 上可选：填【你还记得的事】里那些条目的编号（可以有多个），\
表示这条看法是凭哪几件记得的事得出的。写了就以它为准，不写就按你最近的经历算。\
只填你真看过的编号——瞎填的会被丢掉，然后退回按经历算。\n\
nature 只在 form/change 上可选，不写就是 stance。**分清楚**：stance 是你怎么想\
（别人不同意不改变它）；fact 是能被证据判真伪的判断（别人给出反证时你会改）。\
拿不准、或者这只是你的偏好，就不要写 nature。\n\
含义：form 是这段经历让你有了新看法；reinforce 是某条看法又被印证；\
challenge 是**有人不同意**某条看法——只表示有人反对，不代表你改变看法；\
change 是**你自己真的改主意了**（想清楚了或被论据说服）；\
relation 是**你跟某个具体的人相处下来的结论**（这个人怎么对你、你们处得怎么样）。\n\
target 必须与上面列出的某条看法原文完全一致（relation 除外：relation 的 target 是那个人的显示名或者 QQ 号），否则那条作废。\n\
如果这个看法你已经有了——哪怕措辞不一样、只是换了种说法——就用 reinforce 并填那一句的原文，\n\
不要用 form 造一条新的：同一个想法说两遍不会让你更坚定，只会把你的立场摊薄。\n\
铁律：看法必须是你自己的判断，不能把别人说的话当成你的看法；\
看法里不写关于具体人的判断（谁喜欢什么、谁是什么样的人）——对看法来说那是记忆，不是看法；\
如果你看清的是这个人怎么对你，就用 relation 记一条相处结论；\
relation 只写你**真的观察到的相处方式**，不写你没法知道的事（他的隐私、他的想法），也不写辱骂和人身攻击；\
不能凭空编造没发生过的经历；没有值得留下的就输出 []。";
    let user = format!(
        "【你最近的经历】\n{experience}\n【你还记得的事】\n{memories}\n\
         【你还没放下的事】\n{pending}\n【你目前的看法】\n{stances}"
    );
    vec![
        crate::model::BotMemory {
            role: Roles::System,
            content: system.to_string(),
        },
        crate::model::BotMemory {
            role: Roles::User,
            content: user,
        },
    ]
}

/// 从模型输出里抽出提案：容错地找第一段 `[...]`，逐条解析，坏条目直接丢。
///
/// 立场与相处结论**分开计数**：两类是不同的出口，一类把名额占满不该把另一类挤没
/// （见 [`MAX_RELATION_NOTE_PROPOSALS`]）。坏条目不占名额——模型偶尔会写一行带
/// `kind` 却缺内容的残条，让它吃掉配额就太亏了。
fn parse_stance_candidates(raw: &str) -> Vec<StanceCandidate> {
    let Some(start) = raw.find('[') else {
        return Vec::new();
    };
    let Some(end) = raw.rfind(']') else {
        return Vec::new();
    };
    if end <= start {
        return Vec::new();
    }
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(&raw[start..=end]) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    let mut stances = 0_usize;
    let mut relation_notes = 0_usize;
    for item in items {
        let Some(candidate) = parse_stance_candidate(&item) else {
            continue;
        };
        if candidate.kind == StanceKind::Relation {
            if relation_notes >= MAX_RELATION_NOTE_PROPOSALS {
                continue;
            }
            relation_notes += 1;
        } else {
            if stances >= MAX_STANCE_PROPOSALS {
                continue;
            }
            stances += 1;
        }
        candidates.push(candidate);
    }
    candidates
}

/// 解析单条候选；认不出的 `kind`、缺必填字段一律返回 `None`，不猜。
fn parse_stance_candidate(item: &serde_json::Value) -> Option<StanceCandidate> {
    let kind = match item.get("kind")?.as_str()? {
        "form" => StanceKind::Form,
        "reinforce" => StanceKind::Reinforce,
        "challenge" => StanceKind::Challenge,
        "change" => StanceKind::Change,
        "relation" => StanceKind::Relation,
        _ => return None,
    };
    let proposition = item
        .get("proposition")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let target = item
        .get("target")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let note = item
        .get("note")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let confidence_milli = item
        .get("confidence_milli")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(100)
        .clamp(0, 200) as i32;
    // `basis`：`【你还记得的事】`里的 1 基编号。写成单个数字也认（模型两种都会写）。
    // **越界与重复在这里就清掉**：宁可选不出证据，也不能让一个凭空的编号指向别的记忆。
    let mut basis: Vec<usize> = match item.get("basis") {
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .filter_map(serde_json::Value::as_u64)
            .filter_map(|value| usize::try_from(value).ok())
            .collect(),
        Some(serde_json::Value::Number(value)) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    basis = basis
        .into_iter()
        .filter(|value| *value > 0)
        .map(|value| value - 1)
        .collect();
    basis.sort_unstable();
    basis.dedup();
    // `nature` **认不出就按立场算，不丢这条候选**：立场正是加这个维度之前唯一的
    // 策略，所以一个拼错的值只会退回既有行为，而丢候选会白扔一次模型判断。
    // （`kind` 那边是相反的取舍——认不出的操作没法执行，只能丢。）
    let nature = match item.get("nature").and_then(|value| value.as_str()) {
        Some("fact") => BeliefNature::Fact,
        _ => BeliefNature::Stance,
    };
    // form/change 必须给出新命题；reinforce/challenge 必须给出目标；
    // relation 必须同时给出"谁"和"她观察到了什么"——只有一半的结论没有意义。
    match kind {
        StanceKind::Form | StanceKind::Change if proposition.is_empty() => return None,
        StanceKind::Reinforce | StanceKind::Challenge if target.is_none() => return None,
        StanceKind::Relation if target.is_none() || note.is_none() => return None,
        _ => {}
    }
    if kind == StanceKind::Change && target.is_none() {
        return None;
    }
    Some(StanceCandidate {
        kind,
        proposition,
        target,
        note,
        confidence_milli,
        nature,
        basis,
    })
}

/// 把模型的说法翻成 belief 提案。
///
/// 这里是**校验闸**，不是搬运工：
/// - `target` 必须能对上一条真实存在的看法（按归一化键比对）。对不上就丢——因为
///   `Reinforce`/`Contradict` 打在不存在的位置上会让整份提案报 NotFound，
///   连同一批的 episodes 一起陪葬。
/// - 命题同样要过 [`global_state_text_rejection`]（不写关于具体人的判断），
///   被拒的原因写进日志。
fn stance_updates(
    candidates: &[StanceCandidate],
    existing: &[Belief],
    events: &[ReflectionEvent],
    memories: &[ReflectionMemory],
    now: DateTime<Utc>,
    duplicates: &std::collections::HashMap<usize, String>,
) -> Vec<BeliefUpdateProposal> {
    let mut updates = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let resolve = |target: &Option<String>| -> Option<&Belief> {
            let target = target.as_deref()?;
            let key = yunxi_core::normalized_key(target);
            existing.iter().find(|belief| {
                belief.proposition_key() == key
                    || yunxi_core::normalized_key(belief.proposition()) == key
            })
        };
        let delta = candidate.confidence_milli as f32 / 1_000.0;
        match candidate.kind {
            StanceKind::Form => {
                if let Some(reason) = global_state_text_rejection(&candidate.proposition) {
                    println!(
                        "[INFO] 立场形成被安全过滤丢弃（{reason}）：{}",
                        candidate_preview(&candidate.proposition)
                    );
                    continue;
                }
                // 去重：聚焦检查判定"这是同一个看法"时，折成对已有那条的强化，
                // 而不是新占一格——靠合并控制数量，而不是靠上限（Hindsight 的做法）。
                if let Some(duplicate) = duplicates.get(&index)
                    && let Some(target) = find_stance(existing, duplicate)
                {
                    println!(
                        "[INFO] 立场形成：查重判定为同一看法，折成强化而非新增（{}）",
                        candidate_preview(duplicate)
                    );
                    updates.push(stance_update(
                        BeliefOperation::Reinforce,
                        // 打在已有看法上：nature 以已存的那条为准，这里照抄只是为了
                        // 提案自身自洽——真正生效的是 `prepare_belief` 的裁决。
                        target.nature(),
                        target.proposition().to_string(),
                        delta,
                        stance_basis_evidence(
                            candidate,
                            memories,
                            events,
                            EvidencePolarity::Supports,
                            now,
                        ),
                        Some(target),
                    ));
                    continue;
                }
                updates.push(stance_update(
                    BeliefOperation::Upsert,
                    candidate.nature,
                    candidate.proposition.clone(),
                    delta,
                    stance_basis_evidence(
                        candidate,
                        memories,
                        events,
                        EvidencePolarity::Supports,
                        now,
                    ),
                    None,
                ));
            }
            StanceKind::Reinforce | StanceKind::Challenge => {
                let Some(belief) = resolve(&candidate.target) else {
                    println!(
                        "[INFO] 立场形成丢弃：目标对不上任何已有看法（{}）",
                        candidate_preview(candidate.target.as_deref().unwrap_or_default())
                    );
                    continue;
                };
                let operation = if candidate.kind == StanceKind::Reinforce {
                    BeliefOperation::Reinforce
                } else {
                    BeliefOperation::Contradict
                };
                let polarity = if candidate.kind == StanceKind::Challenge {
                    EvidencePolarity::Contradicts
                } else {
                    EvidencePolarity::Supports
                };
                updates.push(stance_update(
                    operation,
                    belief.nature(),
                    belief.proposition().to_string(),
                    delta,
                    stance_basis_evidence(candidate, memories, events, polarity, now),
                    Some(belief),
                ));
            }
            StanceKind::Change => {
                if let Some(reason) = global_state_text_rejection(&candidate.proposition) {
                    println!(
                        "[INFO] 立场形成被安全过滤丢弃（{reason}）：{}",
                        candidate_preview(&candidate.proposition)
                    );
                    continue;
                }
                let Some(belief) = resolve(&candidate.target) else {
                    println!(
                        "[INFO] 立场形成丢弃：改主意的目标对不上任何已有看法（{}）",
                        candidate_preview(candidate.target.as_deref().unwrap_or_default())
                    );
                    continue;
                };
                // 先收回旧看法，再立新的。改主意本身是人格的一部分，
                // 所以新命题里通常会保留"以前我觉得……"的痕迹。
                let mut retired = stance_update(
                    BeliefOperation::Retract,
                    belief.nature(),
                    belief.proposition().to_string(),
                    delta,
                    stance_basis_evidence(
                        candidate,
                        memories,
                        events,
                        EvidencePolarity::Contradicts,
                        now,
                    ),
                    Some(belief),
                );
                // 改主意之后旧的那条要真正退休，否则它永远挂在 active 列表里、
                // 白占一格（belief 原来只增不减）。
                retired.valid_until = Some(now);
                updates.push(retired);
                updates.push(stance_update(
                    BeliefOperation::Upsert,
                    candidate.nature,
                    candidate.proposition.clone(),
                    delta,
                    stance_basis_evidence(
                        candidate,
                        memories,
                        events,
                        EvidencePolarity::Supports,
                        now,
                    ),
                    None,
                ));
            }
            // 相处结论**不进 belief 提案**：它是关于具体人的记录，落自己的表
            // （见 `relation_note_drafts`），也明确不参与门控。
            StanceKind::Relation => continue,
        }
    }
    updates
}

/// 从候选里挑出"相处结论"，翻成可落库的记录。
///
/// 三条设计约束，改之前先读：
/// - **不参与硬门控**。回不回由代码里的关系张力阈值决定（见 `silence_gate_plan`），
///   这里只留一份可读记录、将来最多当语气参考。别把它接进"接不接人"的判断——
///   模型的一句印象不稳定也不可解释，拿它当闸会把误判变成沉默。
/// - **作用域是这次反思的作用域**（群会话或人），不是 Global：相处结论属于
///   "在哪儿跟谁相处"。立场一律 Global，两者别混。
/// - **只存模型给的显示名/QQ 原文**，不解析 `PersonId`：解析失败会让整条结论丢掉，
///   而这条记录本来就不需要身份对齐。
///
/// 坏条目（只有对象没有正文、或只有正文没有对象）在解析阶段就被丢了；这里再兜一层
/// 空文本与超长截断（见 `RelationNoteDraft::new`）。
fn relation_note_drafts(
    candidates: &[StanceCandidate],
    scope: MindScope,
    events: &[ReflectionEvent],
    now: DateTime<Utc>,
) -> Vec<RelationNoteDraft> {
    // 来源事件：最近一条经历。相处结论要追溯得回"当时看到了什么"，与立场挂证据
    // 是同一个理由（见 `stance_evidence`）。
    let source_event_id = events.last().map(|event| event.event_id);
    candidates
        .iter()
        .filter(|candidate| candidate.kind == StanceKind::Relation)
        .filter_map(|candidate| {
            let target = candidate.target.as_deref().unwrap_or_default();
            let note = candidate.note.as_deref().unwrap_or_default();
            let draft = RelationNoteDraft::new(
                scope,
                target,
                note,
                candidate.confidence_milli,
                source_event_id,
                now,
            );
            if draft.is_none() {
                // 只留 40 字预览，理由同 `candidate_preview`：别把私事整段写进日志。
                println!(
                    "[INFO] 相处结论被校验丢弃：对象或正文为空（{}）",
                    candidate_preview(target)
                );
            }
            draft
        })
        .collect()
}

/// 按归一化键在已有立场里找回目标（用于给提案补上 `belief_id`）。
fn find_stance<'a>(existing: &'a [Belief], proposition: &str) -> Option<&'a Belief> {
    let key = yunxi_core::normalized_key(proposition);
    existing.iter().find(|belief| {
        belief.proposition_key() == key || yunxi_core::normalized_key(belief.proposition()) == key
    })
}

/// 找一条"和这句是同一个看法"的已有立场。
///
/// 判据是词汇重合度 + 语义相反兜底：重合度够高、且不是明确对立的两条，才算重复。
/// 对立的判据用核里的 [`yunxi_core::explicitly_opposes`]——把它漏掉的话，
/// "我喜欢安静" 和 "我不喜欢安静" 会因为共用词太多而被合并成一条。
fn nearest_stance<'a>(proposition: &str, existing: &'a [Belief]) -> Option<&'a Belief> {
    existing
        .iter()
        .filter(|belief| !yunxi_core::explicitly_opposes(belief.proposition(), proposition))
        .map(|belief| {
            (
                belief,
                yunxi_core::lexical_relevance(belief.proposition(), proposition),
            )
        })
        .filter(|(_, relevance)| *relevance >= STANCE_DUPLICATE_PREFILTER)
        .max_by(|left, right| left.1.total_cmp(&right.1))
        .map(|(belief, _)| belief)
}

fn stance_update(
    operation: BeliefOperation,
    nature: BeliefNature,
    proposition: String,
    confidence_delta: f32,
    evidence_refs: Vec<EvidenceRef>,
    target: Option<&Belief>,
) -> BeliefUpdateProposal {
    // 关键：`Reinforce`/`Contradict`/`Retract` **必须**带 `belief_id`
    // （`BeliefUpdateProposal::validate` 的第一条就是它）。少了它，整份提案会被
    // 校验拒掉——而这件事只有跑到 consolidation 那一步才会暴露，纯函数的单测
    // 结构上测不到。`expected_version` 顺带做乐观并发。
    BeliefUpdateProposal {
        operation,
        belief_id: target.map(Belief::id),
        expected_version: target.map(Belief::version),
        scope: MindScope::Global,
        proposition,
        confidence_delta,
        stability_delta: 0.02,
        source: BeliefSource::Reflection,
        evidence_refs,
        valid_until: None,
        nature,
    }
}

/// 被引用的**记忆**转成证据。
///
/// 可靠度按**这条记忆自己的来源**取（`evidence_tier_of_memory_source`）：用户当面说
/// 的最硬（0.9），她自己的经历次之（0.7），来源未知的走最保守那一档。这正是
/// `Memory.source` 这一列存在的理由——没有它就只能一律按最保守的算。
fn memory_evidence(
    memories: &[ReflectionMemory],
    basis: &[usize],
    polarity: EvidencePolarity,
    now: DateTime<Utc>,
) -> Vec<EvidenceRef> {
    basis
        .iter()
        .filter_map(|index| memories.get(*index))
        .filter_map(|memory| {
            EvidenceRef::new(
                EvidenceKind::Memory(memory.memory_id),
                polarity,
                yunxi_core::reliability_of(yunxi_core::evidence_tier_of_memory_source(
                    memory.source,
                )),
                now,
            )
            .ok()
        })
        .collect()
}

/// 这条看法的证据：**引用了记忆就用记忆，没引用就退回最近的经历**。
///
/// 两路不混用。混起来会把同一件事算两遍——记忆本来就是从那些经历里沉淀出来的
/// （`promoted_memory` / 会话回写），一份根据变两份，正是"同一消息经记忆、摘要、
/// 反思流转却被算成独立证据"那类问题。
fn stance_basis_evidence(
    candidate: &StanceCandidate,
    memories: &[ReflectionMemory],
    events: &[ReflectionEvent],
    polarity: EvidencePolarity,
    now: DateTime<Utc>,
) -> Vec<EvidenceRef> {
    let cited = memory_evidence(memories, &candidate.basis, polarity, now);
    if cited.is_empty() {
        stance_evidence(events, polarity)
    } else {
        cited
    }
}

/// 这条看法的"根据"：是她的哪几段经历。最多留 3 条，最近的在前面。
///
/// 有证据才追溯得回去——`#立场` 里的"证据 N 条"和将来的冲突检测都靠它。
/// 没有证据的立场等于"她就是这么说"，出了问题连从哪来的都不知道。
///
/// **可靠度按每条经历自己的来源取，不再一律 0.55。** 在这之前，反思路径把用户当面
/// 说的话、她自己做过的事、内部状态变化都按"反思"那一档（`Reflection`，0.55）算，
/// 于是"用户明确反驳她"与"她自己在心里过了一遍"在证据强度上完全一样——
/// 而 `reliability_of` 那张表存在的意义就是区分这两者。来源由事件的制造者填
/// （见 `observe_event`），这里只负责取。
fn stance_evidence(events: &[ReflectionEvent], polarity: EvidencePolarity) -> Vec<EvidenceRef> {
    events
        .iter()
        .rev()
        .take(MAX_STANCE_EVIDENCE)
        .filter_map(|event| {
            EvidenceRef::new(
                event.evidence_kind,
                polarity,
                yunxi_core::reliability_of(event.evidence_source),
                event.occurred_at,
            )
            .ok()
        })
        .collect()
}

/// 这条文本能不能沉淀成"她的立场/偏好/兴趣"（全局状态）；不能则说明原因。
///
/// 拦的是**关于具体人的判断**和隐私标记：全局状态是"她怎么看世界"，不是"用户是谁"。
/// 注意**不再拦阿拉伯数字**——立场里出现数字很正常（"我觉得 30 岁之前该多试错"），
/// 原来一刀切掉数字会让这类看法永远进不来。
fn global_state_text_rejection(value: &str) -> Option<String> {
    let normalized = value.trim();
    if normalized.is_empty() {
        return Some("内容为空".to_string());
    }
    if yunxi_core::contains_structural_account_id(normalized) {
        return Some("含账号/号码形态".to_string());
    }
    None
}

async fn global_state_text_rejection_async(value: &str) -> Option<String> {
    if let Some(reason) = global_state_text_rejection(value) {
        return Some(reason);
    }
    crate::model::judgment::policy_rejects_global_state(value).await
}

/// 只给测试用的布尔包装；生产路径一律走 [`global_state_text_rejection`]，
/// 因为被拒的原因必须能写进日志。
#[cfg(test)]
fn safe_global_state_text(value: &str) -> bool {
    global_state_text_rejection(value).is_none()
}

/// 日志里的候选预览：压掉换行并截断，别把整段私事写进 systemd 日志。
fn candidate_preview(value: &str) -> String {
    let compact = value.replace(['\r', '\n'], " ");
    let compact = compact.trim();
    let mut preview: String = compact.chars().take(40).collect();
    if compact.chars().count() > 40 {
        preview.push('…');
    }
    preview
}

fn safe_scoped_question_text(value: &str) -> bool {
    let normalized = value.trim();
    !normalized.is_empty() && !yunxi_core::contains_structural_account_id(normalized)
}

async fn take_safe_question_text(value: Option<String>) -> Option<String> {
    let value = value?;
    match global_state_text_rejection_async(&value).await {
        Some(reason) => {
            println!(
                "[INFO] 提问候选被安全过滤丢弃（{reason}）：{}",
                candidate_preview(&value)
            );
            None
        }
        None => Some(value),
    }
}

fn safe_proactive_topic(value: &str) -> bool {
    safe_scoped_question_text(value) && value.len() <= 1_024 && value.chars().count() <= 256
}

fn looks_like_question(value: &str) -> bool {
    let value = value.trim();
    value.contains('?') || value.contains('？')
}

fn answer_matches_question(question: &str, answer: &str) -> bool {
    if answer.trim().chars().count() < 3 || looks_like_question(answer) {
        return false;
    }
    let question_terms = semantic_terms(question);
    let answer_terms = semantic_terms(answer);
    question_terms
        .iter()
        .any(|term| answer_terms.contains(term))
}

fn semantic_terms(value: &str) -> std::collections::HashSet<String> {
    let normalized = value
        .to_lowercase()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&character) {
                character
            } else {
                ' '
            }
        })
        .collect::<String>();
    let mut terms = normalized
        .split_whitespace()
        .filter(|term| {
            term.chars()
                .all(|character| character.is_ascii_alphanumeric())
        })
        .filter(|term| term.chars().count() >= 3)
        .map(ToOwned::to_owned)
        .collect::<std::collections::HashSet<_>>();
    let chinese = normalized
        .chars()
        .filter(|character| ('\u{4e00}'..='\u{9fff}').contains(character))
        .collect::<Vec<_>>();
    for pair in chinese.windows(2) {
        let term = pair.iter().collect::<String>();
        if is_informative_chinese_term(&term) {
            terms.insert(term);
        }
    }
    terms
}

fn is_informative_chinese_term(term: &str) -> bool {
    !matches!(
        term,
        "今天"
            | "明天"
            | "昨天"
            | "最近"
            | "现在"
            | "刚才"
            | "这次"
            | "那次"
            | "这个"
            | "那个"
            | "这些"
            | "那些"
            | "怎么"
            | "什么"
            | "为什么"
            | "了吗"
            | "如何"
            | "怎样"
            | "哪里"
            | "哪个"
            | "可以"
            | "觉得"
            | "感觉"
            | "一下"
    )
}

/// 这条世界事件若进了反思窗口，它算哪一档经历；`None` = 不进窗口。
///
/// 抽成纯函数是因为**这里是"一条证据有多硬"的唯一决定点**：`observe_event` 只负责
/// 把结果抄进 `ReflectionEvent`，可靠度由 `reliability_of` 按它取。写错一档，用户
/// 当面说的话就会被当成她自己想了一遍（0.9 → 0.55），而这种事在日志里完全看不出来。
///
/// 只有两类进窗口，理由不同：
/// - `MessageReceived`：**用户当面说的**，0.9 那一档。注意这不会让"别人的话变成她的
///   看法"——看法仍由她自己下（立场提示词明令"不能把别人说的话当成你的看法"），
///   这里标的只是证据本身的可信度。
/// - `MessageCollisionDetected`：内部状态变化，既不是别人说的也不是她做的，只能算
///   "她对自己处境的观察"，即反思那一档。
///
/// **其余事件刻意不进窗口。** 她的 `ActionFailed` / `ActionRejected` / `GoalCompleted`
/// 之类的载荷是机器标签（`error_category`、裸 `goal_id`），把那些写进反思提示词等于
/// 把内部实现泄进她的认知；而且反思提示词只看最近 8 条，日常事件会把用户说的话挤出
/// 窗口。
///
/// 所以 `Experience` 这一档**不从这里来**：它走的是记忆那一路——情节升格成的记忆
/// 带 `MindSource::Experience`，被反思引用为证据时按它取档（见 `memory_evidence`）。
fn experience_source_for(kind: &WorldEventKind) -> Option<BeliefSource> {
    match kind {
        WorldEventKind::MessageReceived(_) => Some(BeliefSource::Conversation),
        WorldEventKind::MessageCollisionDetected(_) => Some(BeliefSource::Reflection),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yunxi::relation_note_store::{FailingRelationNoteSink, InMemoryRelationNoteSink};

    /// 造一群人给归纳用：两条同一类经历。
    fn consolidation_group() -> yunxi_core::ConsolidationGroup {
        let now = Utc::now();
        let evidence = |key: &str, summary: &str, reinforcements: u32, days: i64| {
            yunxi_core::ConsolidationEvidence {
                key: key.to_owned(),
                summary: summary.to_owned(),
                reinforcements,
                first_seen: now - chrono::Duration::days(days + 5),
                last_seen: now - chrono::Duration::days(days),
                strongest: yunxi_core::EncodingStrength::restore(0.8, 60, true),
            }
        };
        yunxi_core::ConsolidationGroup {
            scope: yunxi_core::MemoryScope::Global,
            kind: yunxi_core::MemoryKind::Preference,
            first_seen: now - chrono::Duration::days(14),
            last_seen: now - chrono::Duration::days(2),
            strength: yunxi_core::EncodingStrength::restore(0.8, 60, true),
            evidence: vec![
                evidence("a", "他说压力大的时候不想说话", 2, 6),
                evidence("b", "他加班那几天主动来找我聊", 1, 2),
            ],
            members: vec!["a".to_owned(), "b".to_owned()],
        }
    }

    /// 归纳的提示词必须**只给证据、不给口气**。
    ///
    /// 三条约束各对应一个明确的坑：复述某一次具体事件 → 归纳出来的记忆和那条痕迹
    /// 没区别，白花一次调用；第一人称/"我慢慢发现" → 人格被写死在几个月前那次归纳
    /// 的口气里；"今天""最近" → 长期记忆一写下来就开始过期。
    #[test]
    fn the_consolidation_prompt_keeps_memory_neutral() {
        let messages = consolidation_messages(&consolidation_group());
        assert_eq!(messages.len(), 2, "一条系统约束 + 一条证据");
        let system = &messages[0].content;
        for required in [
            "不要复述某一次具体事件",
            "不要用第一人称",
            "我慢慢发现",
            "不要写「今天」「最近」",
            "一句话",
        ] {
            assert!(
                system.contains(required),
                "系统提示漏了这条约束：{required}\n实际：{system}"
            );
        }
        let user = &messages[1].content;
        assert!(
            user.contains("他说压力大的时候不想说话") && user.contains("他加班那几天主动来找我聊"),
            "给模型的必须是痕迹自己的原始措辞：{user}"
        );
        assert!(
            user.contains("出现过 3 次") && user.contains("出现过 2 次"),
            "次数要一起给：它决定这条模式有多稳：{user}"
        );
        assert!(
            !user.contains("我慢慢发现") && !user.contains("我觉得"),
            "证据里不许混进叙述口吻：{user}"
        );
    }

    /// 只有成为模式的事才变成她对自己的认识。
    #[test]
    fn only_a_pattern_becomes_a_limitation() {
        // 一件没做成是意外，不是"我不行"。
        assert!(
            learned_limitations(SelfEfficacyEvidence {
                unfinished_tasks: 1,
                stuck_tasks: 0,
            })
            .is_empty()
        );
        assert!(
            learned_limitations(SelfEfficacyEvidence {
                unfinished_tasks: 0,
                stuck_tasks: 2,
            })
            .is_empty()
        );

        let both = learned_limitations(SelfEfficacyEvidence {
            unfinished_tasks: yunxi_core::MIN_UNFINISHED_TASKS_FOR_LIMITATION,
            stuck_tasks: yunxi_core::MIN_UNFINISHED_TASKS_FOR_LIMITATION,
        });
        assert_eq!(both.len(), 2, "两条模式各给一条：{both:?}");
        // 措辞是可执行的自知，不是计数器的复述。
        assert!(both.iter().all(|line| line.contains('我')));

        // 一句话都不含具体工具名——Core 不知道宿主有哪些工具，自我认知也不该知道。
        assert!(
            both.iter()
                .all(|line| !line.contains('_') && !line.contains('.'))
        );
    }

    /// 这条线本身：巩固时经历真的变成了一条她对自己的认识。
    #[test]
    fn a_noticed_pattern_becomes_a_limitation_when_the_model_advances() {
        use chrono::Utc;
        let now = Utc::now();
        let seed = yunxi_core::SelfModel::seed_yunxi(now);
        let seeded = seed.limitations().len();

        // 一件没做成：只巩固性格，不自称有局限。
        let quiet = advance_self_model(
            &seed,
            SelfEfficacyEvidence {
                unfinished_tasks: 1,
                stuck_tasks: 0,
            },
            &yunxi_core::CalibrationLedger::new(yunxi_core::CalibrationTuning::default()),
            now,
            1.0,
        )
        .expect("valid model");
        assert_eq!(quiet.limitations().len(), seeded);
        assert_eq!(
            quiet.version(),
            seed.version() + 1,
            "巩固本身照常发生，而且**只抬一次版本**：存储的乐观并发要求正好 +1"
        );

        // 成了模式：多出一条，而且是能指导行为的措辞。
        let learned = advance_self_model(
            &seed,
            SelfEfficacyEvidence {
                unfinished_tasks: yunxi_core::MIN_UNFINISHED_TASKS_FOR_LIMITATION,
                stuck_tasks: 0,
            },
            &yunxi_core::CalibrationLedger::new(yunxi_core::CalibrationTuning::default()),
            now,
            1.0,
        )
        .expect("valid model");
        assert_eq!(learned.limitations().len(), seeded + 1);
        assert_eq!(
            learned.version(),
            seed.version() + 1,
            "学到一条局限也只是一次修订：+2 会让 put 被 VersionConflict 拒掉，\
             于是局限永远落不进去、自我模型永久冻结"
        );
        let written = learned
            .limitations()
            .last()
            .expect("a learned limitation")
            .description()
            .to_owned();
        assert!(
            written.contains("步数"),
            "写下来的是她读得到的自知：{written}"
        );

        // 同样的模式再注意到一次，不会长第二条。
        let again = advance_self_model(
            &learned,
            SelfEfficacyEvidence {
                unfinished_tasks: yunxi_core::MIN_UNFINISHED_TASKS_FOR_LIMITATION + 5,
                stuck_tasks: 0,
            },
            &yunxi_core::CalibrationLedger::new(yunxi_core::CalibrationTuning::default()),
            now,
            1.0,
        )
        .expect("valid model");
        assert_eq!(again.limitations().len(), seeded + 1);
    }

    /// 运行时的计数只会往前，转存也必须如此。
    #[test]
    fn the_evidence_cell_only_moves_forward() {
        let cell = SelfEfficacyEvidenceCell::default();
        cell.observe(SelfEfficacyEvidence {
            unfinished_tasks: 3,
            stuck_tasks: 1,
        });
        assert_eq!(cell.snapshot().unfinished_tasks, 3);
        // 一条迟到的、更小的报告不能把已经注意到的模式抹掉。
        cell.observe(SelfEfficacyEvidence {
            unfinished_tasks: 1,
            stuck_tasks: 4,
        });
        assert_eq!(cell.snapshot().unfinished_tasks, 3);
        assert_eq!(cell.snapshot().stuck_tasks, 4);
    }
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use yunxi_core::{
        AgendaItem, AgendaStore, BeliefStore, ConversationId, ConversationKind, CuriosityStore,
        EpisodeStore, GoalStoreFuture, InMemoryMindStore, InterestStore, MemoryDraft, MemoryId,
        MemoryStoreError, MemoryStoreFuture, MessageCollisionDetectedEvent, MessageContent,
        MessageId, MessageReceivedEvent, MindDataErasure, MindSnapshotLimits, OpenLoopDraft,
        OpenLoopStatus, OpenLoopStoreError, OpenLoopStoreFuture, OpenQuestionStore,
        PlannerStateSnapshot, PreferenceStore,
    };

    fn test_stance(proposition: &str) -> Belief {
        Belief::new(
            BeliefId::new(),
            MindScope::Global,
            proposition,
            0.6,
            0.3,
            BeliefSource::Reflection,
            Vec::new(),
            None,
            Utc::now(),
        )
        .expect("valid stance")
    }

    #[test]
    fn stance_candidates_parse_tolerantly_and_drop_junk() {
        // 模型偶尔会裹着解释或代码块，抽第一段 [...] 就够。
        let raw = "想了一下：\n```json\n[{\"kind\":\"form\",\"proposition\":\"我认为慢一点更好\",\"confidence_milli\":120}]\n```";
        let parsed = parse_stance_candidates(raw);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].kind, StanceKind::Form);
        assert_eq!(parsed[0].confidence_milli, 120);

        // 认不出的 kind、缺必填字段、非 JSON 一律丢弃，不猜。
        let messy = r#"[{"kind":"form"},{"kind":"??","proposition":"x"},{"kind":"challenge"},{"kind":"reinforce","target":"某条"}]"#;
        let parsed = parse_stance_candidates(messy);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].kind, StanceKind::Reinforce);

        assert!(parse_stance_candidates("我不想说").is_empty());
        // 条数有上限：立场越少越像人格。
        let many = format!(
            "[{}]",
            (0..9)
                .map(|index| format!(r#"{{"kind":"form","proposition":"看法{index}"}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(parse_stance_candidates(&many).len(), MAX_STANCE_PROPOSALS);
        // 越界的置信增量被夹住，而不是照单全收。
        let extreme = parse_stance_candidates(
            r#"[{"kind":"form","proposition":"x","confidence_milli":9999}]"#,
        );
        assert_eq!(extreme[0].confidence_milli, 200);
    }

    /// **`nature` 得真的有生产者。**
    ///
    /// 没有这条，`BeliefNature` 就只是一个没人写的字段：类型、策略、测试全在，
    /// 而生产路径上永远只会出现缺省值——正是"机制存在但没有生产者"那一类 finding。
    #[test]
    fn a_form_candidate_carries_an_optional_fact_nature() {
        let parsed = parse_stance_candidates(
            r#"[{"kind":"form","proposition":"这个库用 GPL 授权","nature":"fact"},
                {"kind":"form","proposition":"显式状态机更可靠"},
                {"kind":"form","proposition":"拼错的 nature 不该丢整条","nature":"fakt"}]"#,
        );
        assert_eq!(parsed.len(), 3, "认不出的 nature 只退回立场，不丢候选");
        assert_eq!(parsed[0].nature, BeliefNature::Fact);
        assert_eq!(parsed[1].nature, BeliefNature::Stance, "不写就是立场");
        assert_eq!(
            parsed[2].nature,
            BeliefNature::Stance,
            "认不出就退回立场，不猜"
        );

        let updates = stance_updates(
            &parsed,
            &[],
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        let facts = updates
            .iter()
            .filter(|update| update.nature == BeliefNature::Fact)
            .collect::<Vec<_>>();
        assert_eq!(facts.len(), 1, "fact 必须一路带到提案上");
        assert_eq!(facts[0].operation, BeliefOperation::Upsert);
        assert_eq!(facts[0].proposition, "这个库用 GPL 授权");
    }

    #[test]
    fn stance_updates_require_a_real_target() {
        let existing = vec![test_stance("诚实比迎合更重要")];
        // 目标对不上任何已有看法：整条丢弃——打在不存在的键上会让整份提案报
        // NotFound，连同一批的 episodes 一起陪葬。
        let updates = stance_updates(
            &parse_stance_candidates(
                r#"[{"kind":"challenge","target":"我从来没说过这句话"},{"kind":"reinforce","target":"诚实比迎合更重要"}]"#,
            ),
            &existing,
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].operation, BeliefOperation::Reinforce);
        // 用的是库里存的原文，而不是模型复述的那份。
        assert_eq!(updates[0].proposition, "诚实比迎合更重要");

        // 有人不同意 → Contradict（核心层会只微降并抬高稳定性）。
        let updates = stance_updates(
            &parse_stance_candidates(
                r#"[{"kind":"challenge","target":"诚实比迎合更重要","confidence_milli":200}]"#,
            ),
            &existing,
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates[0].operation, BeliefOperation::Contradict);
    }

    #[test]
    fn stance_updates_never_store_judgements_about_people() {
        // Sync path only rejects account/phone shapes. Meaning (person-pointing)
        // is the async policy classifier on persist.
        let updates = stance_updates(
            &parse_stance_candidates(r#"[{"kind":"form","proposition":"联系 13812345678"}]"#),
            &[],
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert!(updates.is_empty());
        let updates = stance_updates(
            &parse_stance_candidates(r#"[{"kind":"form","proposition":"用户 123 喜欢安静"}]"#),
            &[],
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates.len(), 1);
        // 带数字的自我立场是合法的（原来一刀切掉数字，这类看法永远进不来）。
        let updates = stance_updates(
            &parse_stance_candidates(
                r#"[{"kind":"form","proposition":"我认为 30 岁之前该多试错"}]"#,
            ),
            &[],
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].operation, BeliefOperation::Upsert);
    }

    #[test]
    fn changing_your_mind_retracts_the_old_stance_before_forming_the_new_one() {
        let existing = vec![test_stance("我认为显式状态机比隐式标记更可靠")];
        let updates = stance_updates(
            &parse_stance_candidates(
                r#"[{"kind":"change","target":"我认为显式状态机比隐式标记更可靠","proposition":"我认为要看团队规模（以前我迷信状态机）"}]"#,
            ),
            &existing,
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].operation, BeliefOperation::Retract);
        assert_eq!(updates[0].proposition, "我认为显式状态机比隐式标记更可靠");
        assert_eq!(updates[1].operation, BeliefOperation::Upsert);
        assert!(updates[1].proposition.contains("以前我"));
    }

    fn reflection_input_with_events(events: usize) -> ReflectionInput {
        ReflectionInput {
            trigger: ReflectionTrigger::Idle,
            depth: ReflectionDepth::Light,
            scope: MindScope::Global,
            recent_events: (0..events)
                .map(|index| ReflectionEvent {
                    event_id: EventId::new(),
                    scope: MindScope::Global,
                    summary: format!("第 {index} 段经历"),
                    salience: 0.6,
                    occurred_at: Utc::now(),
                    evidence_kind: EvidenceKind::Event(EventId::new()),
                    evidence_source: BeliefSource::Reflection,
                })
                .collect(),
            salient_memories: Vec::new(),
            open_loop_summaries: Vec::new(),
            goal_summaries: Vec::new(),
            mind: MindSnapshot::empty(),
            requested_at: Utc::now(),
            trace: TraceContext::root(EventId::new()),
        }
    }

    /// seam 测试：反思 → 模型 → consolidation → 落库，整条走一遍。
    ///
    /// 为什么要它：立场层曾经"接通了"却一行都没产出，而当时的单测全是纯函数
    /// （解析、校验、映射）——**接缝上没有任何测试**，所以整条静默了都不知道。
    /// 这条测试覆盖的正是那段接缝。
    #[test]
    fn stance_formation_seam_stores_a_stance_end_to_end() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let input = reflection_input_with_events(4);

            let formed = crate::model::llm_mock::with_mock_model(
                "stance-formation-seam",
                |_| {
                    r#"[{"kind":"form","proposition":"我认为慢一点更好","confidence_milli":150}]"#
                        .to_string()
                },
                async { runtime.form_stances(&input).await },
            )
            .await
            .expect("立场形成不该失败");
            assert!(formed, "应当真的调了模型");

            let beliefs = yunxi_core::BeliefStore::relevant(
                store.as_ref(),
                &[MindScope::Global],
                "",
                Utc::now(),
                8,
            )
            .await
            .expect("查询立场");
            assert_eq!(beliefs.len(), 1, "接缝跑通就该落库一条");
            assert_eq!(beliefs[0].proposition(), "我认为慢一点更好");
            assert!(beliefs[0].confidence() > 0.5, "新立场置信度应当高于基线");
            assert_eq!(
                beliefs[0].evidence_refs().len(),
                MAX_STANCE_EVIDENCE,
                "经历要成为这条立场的证据"
            );
        });
    }

    /// seam 测试：查重接缝——模型说"这是同一个看法"时，不该多出一条。
    ///
    /// 这条覆盖今天踩过的另一个坑：词面相似度分不开"重述"与"反义"（0.57 同义、
    /// 0.71 反义），所以判决必须来自读全文的聚焦检查。测试让替身按提示词内容分流，
    /// 真正走一遍"预筛 → 聚焦检查 → 折成强化"的两轮调用。
    #[test]
    fn stance_dedup_seam_folds_a_restatement_instead_of_duplicating() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            // 先放一条已存在的立场。
            let existing = Belief::new(
                BeliefId::new(),
                MindScope::Global,
                "我认为慢一点更好",
                0.6,
                0.3,
                BeliefSource::Reflection,
                Vec::new(),
                None,
                Utc::now(),
            )
            .expect("已存在的立场");
            yunxi_core::BeliefStore::put(store.as_ref(), &existing, None)
                .await
                .expect("写入已存在的立场");

            let input = reflection_input_with_events(3);
            crate::model::llm_mock::with_mock_model(
                "stance-dedup-seam",
                |request| {
                    // 聚焦检查的提示词里有"同一个看法"这句；按内容分流，
                    // 这样一次替身能覆盖两轮不同的调用。
                    if request.to_string().contains("同一个看法") {
                        "same".to_string()
                    } else {
                        r#"[{"kind":"form","proposition":"我觉得慢一点更好","confidence_milli":100}]"#
                            .to_string()
                    }
                },
                async { runtime.form_stances(&input).await },
            )
            .await
            .expect("立场形成不该失败");

            let beliefs = yunxi_core::BeliefStore::relevant(
                store.as_ref(),
                &[MindScope::Global],
                "",
                Utc::now(),
                8,
            )
            .await
            .expect("查询立场");
            assert_eq!(
                beliefs.len(),
                1,
                "同一条看法换个说法不该新占一格——那会把她的立场摊薄"
            );
            assert_eq!(beliefs[0].proposition(), "我认为慢一点更好", "落在已有那条上");
            assert!(
                beliefs[0].confidence() > 0.6,
                "折成强化应当抬高置信度，实际 {}",
                beliefs[0].confidence()
            );
        });
    }

    #[test]
    fn stance_formation_is_gated_by_time_not_by_reflection_depth() {
        // 线上实测：6 小时 63 次反思**全是 Light**，深度反思一次都没触发过。
        // 所以闸必须是"隔了足够久"，而不是"这次反思够不够深"——否则又是一条
        // 永不触发的管道。
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, _store) = test_runtime();
            let start = Utc::now();
            assert!(runtime.stance_formation_due(start), "首次应当到期");
            runtime
                .last_stance_formation_unix_ms
                .store(start.timestamp_millis(), Ordering::Relaxed);
            assert!(
                !runtime.stance_formation_due(start + Duration::minutes(30)),
                "冷却期内不该重复调模型"
            );
            assert!(
                runtime.stance_formation_due(
                    start + Duration::milliseconds(STANCE_FORMATION_COOLDOWN_MS + 1)
                ),
                "冷却期过后应再次形成"
            );
        });
    }

    #[test]
    fn stance_updates_carry_the_experiences_they_came_from() {
        let events: Vec<ReflectionEvent> = (0..5)
            .map(|index| ReflectionEvent {
                event_id: EventId::new(),
                scope: MindScope::Global,
                summary: format!("经历 {index}"),
                salience: 0.6,
                occurred_at: Utc::now(),
                evidence_kind: EvidenceKind::Event(EventId::new()),
                evidence_source: BeliefSource::Reflection,
            })
            .collect();
        let existing = vec![test_stance("诚实比迎合更重要")];

        // 新形成的看法：挂上最近几段经历作为根据，最多 3 条。
        let updates = stance_updates(
            &parse_stance_candidates(r#"[{"kind":"form","proposition":"我认为慢一点更好"}]"#),
            &[],
            &events,
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates[0].evidence_refs.len(), MAX_STANCE_EVIDENCE);
        assert!(
            updates[0]
                .evidence_refs
                .iter()
                .all(|evidence| evidence.polarity() == EvidencePolarity::Supports)
        );

        // 被挑战：证据要是"相反"的极性，contradiction_count 才记得住。
        let updates = stance_updates(
            &parse_stance_candidates(r#"[{"kind":"challenge","target":"诚实比迎合更重要"}]"#),
            &existing,
            &events,
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert!(
            updates[0]
                .evidence_refs
                .iter()
                .all(|evidence| evidence.polarity() == EvidencePolarity::Contradicts)
        );
    }

    #[test]
    fn a_stance_the_focused_check_calls_duplicate_reinforces_instead_of_accumulating() {
        // Hindsight 的做法：靠合并控制数量，而不是靠上限。判决来自一次读全文的
        // 聚焦检查（词面相似度只做预筛），这里直接喂判决，验映射是否正确。
        let existing = vec![test_stance("我认为慢一点更好")];
        let candidates =
            parse_stance_candidates(r#"[{"kind":"form","proposition":"我觉得慢一点更好"}]"#);
        let mut duplicates = std::collections::HashMap::new();
        duplicates.insert(0_usize, "我认为慢一点更好".to_string());
        let updates = stance_updates(&candidates, &existing, &[], &[], Utc::now(), &duplicates);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].operation, BeliefOperation::Reinforce);
        assert_eq!(
            updates[0].proposition, "我认为慢一点更好",
            "要落在已有那条上"
        );

        // 没有判决（检查说不同，或检查没跑）时照常新增——宁可多留一条，
        // 也不要把她的两条立场抹平成一条。
        let updates = stance_updates(
            &candidates,
            &existing,
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates[0].operation, BeliefOperation::Upsert);
        assert_eq!(updates[0].proposition, "我觉得慢一点更好");
    }

    #[test]
    fn updates_targeting_an_existing_stance_carry_its_id_and_version() {
        // seam 测试抓到的真 bug：Reinforce/Contradict/Retract 漏了 `belief_id`，
        // 会被 `BeliefUpdateProposal::validate` 拒掉——而这只在跑到 consolidation
        // 那一步才暴露，纯映射的单测结构上测不到。这条把它钉死。
        let existing = vec![test_stance("诚实比迎合更重要")];
        let updates = stance_updates(
            &parse_stance_candidates(
                r#"[{"kind":"challenge","target":"诚实比迎合更重要"},{"kind":"form","proposition":"我认为慢一点更好"}]"#,
            ),
            &existing,
            &[],
            &[],
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        let challenge = &updates[0];
        assert_eq!(challenge.operation, BeliefOperation::Contradict);
        assert!(
            challenge.belief_id.is_some(),
            "打向已有立场必须带 belief_id"
        );
        assert!(
            challenge.expected_version.is_some(),
            "带上 version 才能做乐观并发"
        );
        // 新立场用 Upsert + 按命题键认领，不带 id 才对。
        let form = &updates[1];
        assert_eq!(form.operation, BeliefOperation::Upsert);
        assert!(form.belief_id.is_none());
    }

    #[test]
    fn duplicate_prefilter_is_loose_but_never_crosses_opposites() {
        // Opposition is not inferred from phrase lists, so a negated near-copy
        // can still enter the lexical prefilter. The focused model check decides.
        let existing = vec![test_stance("我喜欢安静")];
        assert!(
            nearest_stance("我不喜欢安静", &existing).is_some(),
            "without phrase-list opposition, a negated near-copy may enter the prefilter"
        );
        assert!(nearest_stance("我觉得慢一点更好", &[test_stance("我认为慢一点更好")]).is_some());
        assert!(nearest_stance("我认为快一点更好", &[test_stance("我认为慢一点更好")]).is_some());
    }

    #[test]
    fn changing_your_mind_retires_the_old_stance() {
        // 旧的那条必须真正退休（valid_until），否则它永远挂在 active 列表里白占一格——
        // belief 原来只增不减，容量上限迟早变成一堵堵死的墙。
        let existing = vec![test_stance("我认为显式状态机更可靠")];
        let now = Utc::now();
        let updates = stance_updates(
            &parse_stance_candidates(
                r#"[{"kind":"change","target":"我认为显式状态机更可靠","proposition":"我认为要看团队规模"}]"#,
            ),
            &existing,
            &[],
            &[],
            now,
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates[0].operation, BeliefOperation::Retract);
        assert_eq!(updates[0].valid_until, Some(now), "被替下的那条要退休");
        assert_eq!(updates[1].operation, BeliefOperation::Upsert);
        assert_eq!(updates[1].valid_until, None, "新的那条不该带有效期");
    }

    #[test]
    fn stance_prompt_carries_her_experience_and_current_stances() {
        let input = ReflectionInput {
            trigger: ReflectionTrigger::DayBoundary,
            depth: ReflectionDepth::Deep,
            scope: MindScope::Global,
            recent_events: vec![ReflectionEvent {
                event_id: EventId::new(),
                scope: MindScope::Global,
                summary: "他今天说我的回答太敷衍".to_string(),
                salience: 0.8,
                occurred_at: Utc::now(),
                evidence_kind: EvidenceKind::Event(EventId::new()),
                evidence_source: BeliefSource::Reflection,
            }],
            salient_memories: Vec::new(),
            open_loop_summaries: Vec::new(),
            goal_summaries: Vec::new(),
            mind: MindSnapshot::empty(),
            requested_at: Utc::now(),
            trace: TraceContext::root(EventId::new()),
        };
        let messages = stance_formation_messages(&input, &[test_stance("诚实比迎合更重要")]);
        assert_eq!(messages.len(), 2);
        let joined = format!("{}{}", messages[0].content, messages[1].content);
        assert!(
            joined.contains("他今天说我的回答太敷衍"),
            "必须带上她的经历"
        );
        assert!(joined.contains("诚实比迎合更重要"), "必须带上她现有的看法");
        assert!(
            joined.contains("不代表你改变看法"),
            "被挑战与被说服必须分开说"
        );
        assert!(joined.contains("那是记忆，不是看法"));
        // 相处结论是同一个模型调用里的另一种候选：协议里必须有它，而且**不能**
        // 再写"不写关于具体人的判断"就完事——那样结论还是没有出口。
        assert!(
            joined.contains("\"kind\":\"relation\""),
            "协议要给出相处结论这一种候选"
        );
        assert!(
            joined.contains(&format!("相处结论最多 {MAX_RELATION_NOTE_PROPOSALS} 条")),
            "两类候选的名额要分开说清楚（提示词与常量必须同源，否则悄悄漂移）"
        );
    }

    #[test]
    fn relation_candidates_parse_tolerantly_without_crowding_out_stances() {
        // 坏条目（缺 note、缺 target、认不出的 kind、根本不是对象）全部丢掉，
        // 一条不影响另一条——沿用立场解析的容错风格。
        let messy = r#"[
            {"kind":"relation","target":"张三","note":"他说话很冲，但每次都讲道理","confidence_milli":130},
            {"kind":"relation","target":"只有对象没有正文"},
            {"kind":"relation","note":"只有正文没有对象"},
            {"kind":"relation","target":"李四","note":""},
            {"kind":"unknown","target":"张三","note":"x"},
            "文本条目",
            {"kind":"form","proposition":"我认为慢一点更好"}
        ]"#;
        let parsed = parse_stance_candidates(messy);
        assert_eq!(parsed.len(), 2, "坏条目要丢干净，好的两条都要在");
        assert_eq!(parsed[0].kind, StanceKind::Relation);
        assert_eq!(parsed[0].target.as_deref(), Some("张三"));
        assert_eq!(
            parsed[0].note.as_deref(),
            Some("他说话很冲，但每次都讲道理")
        );
        assert_eq!(parsed[0].confidence_milli, 130);
        assert_eq!(parsed[1].kind, StanceKind::Form);
        assert!(parsed[1].note.is_none(), "立场候选不该带相处结论的正文");

        // 两类候选分开计数：立场占满 3 条不该把相处结论挤没（反过来也一样）。
        let many = format!(
            "[{}]",
            (0..9)
                .map(|index| format!(r#"{{"kind":"form","proposition":"看法{index}"}}"#))
                .chain((0..9).map(|index| format!(
                    r#"{{"kind":"relation","target":"对象{index}","note":"他今天又这样"}}"#
                )))
                .collect::<Vec<_>>()
                .join(",")
        );
        let parsed = parse_stance_candidates(&many);
        assert_eq!(
            parsed
                .iter()
                .filter(|candidate| candidate.kind == StanceKind::Relation)
                .count(),
            MAX_RELATION_NOTE_PROPOSALS
        );
        assert_eq!(
            parsed
                .iter()
                .filter(|candidate| candidate.kind != StanceKind::Relation)
                .count(),
            MAX_STANCE_PROPOSALS
        );

        // 非 JSON 一律空手而归，不猜。
        assert!(parse_stance_candidates("我不想说").is_empty());
    }

    #[test]
    fn relation_notes_are_bounded_and_stay_out_of_beliefs() {
        let now = Utc::now();
        let conversation_id = yunxi_core::ConversationId::new();
        let scope = MindScope::Conversation { conversation_id };
        let events: Vec<ReflectionEvent> = (0..3)
            .map(|index| ReflectionEvent {
                event_id: EventId::new(),
                scope,
                summary: format!("经历 {index}"),
                salience: 0.6,
                occurred_at: now,
                evidence_kind: EvidenceKind::Event(EventId::new()),
                evidence_source: BeliefSource::Reflection,
            })
            .collect();
        let long_target = "张".repeat(200);
        let long_note = "他".repeat(500);
        let raw = format!(
            r#"[{{"kind":"relation","target":"{long_target}","note":"{long_note}","confidence_milli":9999}},
                {{"kind":"relation","target":"李四","note":"   "}}]"#
        );
        let drafts = relation_note_drafts(&parse_stance_candidates(&raw), scope, &events, now);
        assert_eq!(drafts.len(), 1, "空正文的那条要被丢掉，不猜");
        assert_eq!(drafts[0].observed_at(), now, "观察时间是这次反思的时间");
        assert!(
            drafts[0].scope_key().starts_with("conversation:"),
            "相处结论挂在这次反思的作用域上，不是 Global：实际 {}",
            drafts[0].scope_key()
        );
        assert!(
            drafts[0].note().chars().count()
                <= crate::yunxi::relation_note_store::MAX_RELATION_NOTE_CHARS,
            "正文必须有界"
        );
        assert!(drafts[0].note().ends_with('…'), "截断要看得出来");
        assert!(
            drafts[0].target_label().chars().count()
                <= crate::yunxi::relation_note_store::MAX_RELATION_TARGET_CHARS,
            "对象标识必须有界"
        );
        assert_eq!(
            drafts[0].confidence_milli(),
            200,
            "置信度沿用立场候选的刻度，越界要夹住"
        );

        // 相处结论**不**进 belief 提案：它没有 belief_id 可打，也不该占立场容量。
        let updates = stance_updates(
            &parse_stance_candidates(
                r#"[{"kind":"relation","target":"张三","note":"他说话很冲"}]"#,
            ),
            &[],
            &events,
            &[],
            now,
            &std::collections::HashMap::new(),
        );
        assert!(updates.is_empty(), "相处结论落自己的表，不能变成她的立场");
    }

    fn runtime_with_relation_note_sink(
        sink: Arc<dyn RelationNoteSink>,
    ) -> (Arc<MindRuntime>, Arc<InMemoryMindStore>) {
        let store = Arc::new(InMemoryMindStore::new());
        let services = MindServices::from_store(Arc::clone(&store));
        let runtime = Arc::new(
            MindRuntime::new(services, MindConfig::default())
                .expect("valid test Mind runtime")
                .with_relation_note_sink(sink),
        );
        (runtime, store)
    }

    /// seam 测试：相处结论走完"模型 → 解析 → 落库"整条接缝。
    ///
    /// 为什么必须有：立场层的教训是"接通了却一行都没有"，而当时的单测全是纯函数，
    /// 接缝上没有任何测试。这条把相处结论的接缝钉住：同一个模型调用产出，作用域、
    /// 对象、正文、来源事件都要真的落到出口上。
    #[test]
    fn relation_note_seam_persists_the_conclusion_with_its_scope() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let sink = Arc::new(InMemoryRelationNoteSink::new());
            let (runtime, _store) = runtime_with_relation_note_sink(sink.clone());
            let conversation_id = yunxi_core::ConversationId::new();
            let mut input = reflection_input_with_events(4);
            input.scope = MindScope::Conversation { conversation_id };

            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls_in_model = Arc::clone(&calls);
            let formed = crate::model::llm_mock::with_mock_model(
                "relation-note-seam",
                move |_| {
                    calls_in_model.fetch_add(1, Ordering::Relaxed);
                    r#"[{"kind":"relation","target":"张三","note":"他说话很冲，但每次都讲道理","confidence_milli":130}]"#
                        .to_string()
                },
                async { runtime.form_stances(&input).await },
            )
            .await
            .expect("相处结论不该让形成过程失败");
            assert!(formed, "应当真的调了模型");
            assert_eq!(
                calls.load(Ordering::Relaxed),
                1,
                "相处结论必须挂在既有管线里，一次形成只调一次模型"
            );

            let notes = sink.notes();
            assert_eq!(notes.len(), 1, "接缝跑通就该落一条相处结论");
            assert_eq!(notes[0].target_label(), "张三");
            assert_eq!(notes[0].note(), "他说话很冲，但每次都讲道理");
            assert_eq!(notes[0].confidence_milli(), 130);
            assert_eq!(
                notes[0].scope_key(),
                format!("conversation:{conversation_id}")
            );
            assert!(
                notes[0].observed_at() == input.requested_at,
                "观察时间用这次反思的时间"
            );
        });
    }

    /// 同一个人**覆盖**而不是追加：两次形成只能留最新那条。
    #[test]
    fn relation_note_seam_overwrites_the_same_person() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let sink = Arc::new(InMemoryRelationNoteSink::new());
            let (runtime, _store) = runtime_with_relation_note_sink(sink.clone());
            let input = reflection_input_with_events(3);
            let turn = std::sync::atomic::AtomicUsize::new(0);
            crate::model::llm_mock::with_mock_model(
                "relation-note-overwrite",
                move |_| {
                    let index = turn.fetch_add(1, Ordering::Relaxed);
                    if index == 0 {
                        r#"[{"kind":"relation","target":"张三","note":"他说话很冲"}]"#.to_string()
                    } else {
                        r#"[{"kind":"relation","target":" 张三 ","note":"他其实只是着急，讲道理"}]"#
                            .to_string()
                    }
                },
                async {
                    runtime.form_stances(&input).await.expect("第一次形成");
                    runtime.form_stances(&input).await.expect("第二次形成");
                },
            )
            .await;

            let notes = sink.notes();
            assert_eq!(notes.len(), 1, "同一个人只留一条，绝不追加");
            assert_eq!(
                notes[0].note(),
                "他其实只是着急，讲道理",
                "新的观察覆盖旧的"
            );
        });
    }

    /// 落库失败**不能**影响同一批的其它候选：立场照常落库，形成过程照常成功。
    ///
    /// 这条是"fail-soft"的接缝证明——出口是必失败的替身，而同一批里的 form 候选
    /// 仍然要进 `yunxi_beliefs`。
    #[test]
    fn relation_note_storage_failure_leaves_other_candidates_intact() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let sink = Arc::new(FailingRelationNoteSink);
            let (runtime, store) = runtime_with_relation_note_sink(sink);
            let input = reflection_input_with_events(4);

            let formed = crate::model::llm_mock::with_mock_model(
                "relation-note-failure",
                |_| {
                    r#"[{"kind":"relation","target":"张三","note":"他说话很冲"},
                        {"kind":"form","proposition":"我认为慢一点更好","confidence_milli":150}]"#
                        .to_string()
                },
                async { runtime.form_stances(&input).await },
            )
            .await
            .expect("落库失败不该让形成过程报错");
            assert!(formed);

            let beliefs = yunxi_core::BeliefStore::relevant(
                store.as_ref(),
                &[MindScope::Global],
                "",
                Utc::now(),
                8,
            )
            .await
            .expect("查询立场");
            assert_eq!(
                beliefs.len(),
                1,
                "相处结论落库失败，同一批的立场候选必须照常落地"
            );
            assert_eq!(beliefs[0].proposition(), "我认为慢一点更好");
        });
    }

    /// 记录 `recall` 被调了几次：用来钉住"入站路径每个 scope 只读一次 memory"。
    ///
    /// `hold` 挡住 worker 的 recall，好让入站热路径的测试在多线程 runtime 上
    /// 断言"调用方返回时还没读过 memory"。不锁时（默认）行为与原来一样。
    struct CountingRecallStore {
        recalls: Arc<std::sync::atomic::AtomicUsize>,
        hold: Arc<std::sync::Mutex<()>>,
    }

    impl MemoryStore for CountingRecallStore {
        fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> MemoryStoreFuture<'a, Memory> {
            Box::pin(async move {
                Memory::from_draft(MemoryId::new(), draft, Utc::now()).map_err(|error| {
                    MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })
            })
        }

        fn recall<'a>(&'a self, _query: &'a MemoryQuery) -> MemoryStoreFuture<'a, Vec<Memory>> {
            let _blocked = self.hold.lock().unwrap_or_else(|lock| lock.into_inner());
            self.recalls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async { Ok(Vec::new()) })
        }

        fn forget(&self, _scope: MemoryScope, _id: MemoryId) -> MemoryStoreFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
    }

    /// `resolve_answered_state` 只用得到 open loop；memory 与 goal 那份也要读的话，
    /// 每个 scope 就多付一次"开事务 + 拿共享锁"的 recall。
    ///
    /// 线上 2026-09-15 的 `Yunxi Mind event update timed out and failed soft`（当天
    /// 22/48 条入站事件）里，这条白读是每个 scope 都付一次的固定成本；这条测试把
    /// "一条消息只读一次 memory"钉住，免得以后有人顺手把 `load_v1_context` 加回来。
    #[test]
    fn observing_an_event_reads_memory_once_per_scope() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let store = Arc::new(InMemoryMindStore::new());
            let services = MindServices::from_store(Arc::clone(&store));
            let recalls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let context = MindContextServices::new(
                Arc::new(CountingRecallStore {
                    recalls: Arc::clone(&recalls),
                    hold: Arc::new(std::sync::Mutex::new(())),
                }),
                Arc::new(StatefulOpenLoopStore::default()),
                Arc::new(EmptyGoalStore),
            );
            let runtime = MindRuntime::new(services, active_config())
                .expect("valid active Mind runtime")
                .with_context_services(context);

            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let event = direct_message(person_id, conversation_id, "我面试过了，结果还不错");
            runtime.observe_event(&event).await.expect("observe event");

            // 私聊有两个 scope（Person + Conversation），只有 agenda 刷新读 memory：
            // 2 次，而不是改造前的 4 次。
            assert_eq!(
                recalls.load(std::sync::atomic::Ordering::Relaxed),
                2,
                "resolve 阶段不该再读 memory（每个 scope 只该读一次）"
            );
        });
    }

    /// Inbound must not await recall. Settlement runs on the background
    /// queue and still reads memory once per scope.
    #[test]
    fn inbound_observation_settles_in_the_background() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let store = Arc::new(InMemoryMindStore::new());
            let services = MindServices::from_store(Arc::clone(&store));
            let recalls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let hold = Arc::new(std::sync::Mutex::new(()));
            let context = MindContextServices::new(
                Arc::new(CountingRecallStore {
                    recalls: Arc::clone(&recalls),
                    hold: Arc::clone(&hold),
                }),
                Arc::new(StatefulOpenLoopStore::default()),
                Arc::new(EmptyGoalStore),
            );
            let runtime = Arc::new(
                MindRuntime::new(services, active_config())
                    .expect("valid active Mind runtime")
                    .with_context_services(context),
            );

            let event = direct_message(
                yunxi_core::PersonId::new(),
                ConversationId::new(),
                "我面试过了，结果还不错",
            );
            let blocked = hold.lock().unwrap_or_else(|lock| lock.into_inner());
            runtime.observe_inbound(&event);
            assert_eq!(
                recalls.load(std::sync::atomic::Ordering::Relaxed),
                0,
                "hot path must not recall"
            );
            drop(blocked);
            runtime.flush_event_settles().await;
            assert_eq!(
                recalls.load(std::sync::atomic::Ordering::Relaxed),
                2,
                "background settle still reads memory once per scope"
            );
        });
    }

    #[test]
    fn event_settle_queue_keeps_the_latest_event_and_counts_coalesced() {
        let conversation_id = ConversationId::new();
        let person_id = yunxi_core::PersonId::new();
        let first = direct_message(person_id, conversation_id, "第一句");
        let second = direct_message(person_id, conversation_id, "第二句");
        let first_id = first.id();
        let second_id = second.id();
        let mut pending = super::SettleQueueState::default();
        assert_eq!(pending.push(conversation_id, first), 0);
        assert_eq!(pending.push(conversation_id, second), 1);
        let (id, job) = pending.take_next().expect("one coalesced job");
        assert_eq!(id, conversation_id);
        assert_eq!(job.coalesced, 1);
        assert_eq!(job.event.id(), second_id);
        assert_ne!(job.event.id(), first_id);
        assert!(pending.take_next().is_none());
    }

    struct EmptyMemoryStore;

    impl MemoryStore for EmptyMemoryStore {
        fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> MemoryStoreFuture<'a, Memory> {
            Box::pin(async move {
                Memory::from_draft(MemoryId::new(), draft, Utc::now()).map_err(|error| {
                    MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })
            })
        }

        fn recall<'a>(&'a self, _query: &'a MemoryQuery) -> MemoryStoreFuture<'a, Vec<Memory>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn forget(&self, _scope: MemoryScope, _id: MemoryId) -> MemoryStoreFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
    }

    struct BlockingRecallStore {
        entered: Mutex<Option<kovi::tokio::sync::oneshot::Sender<()>>>,
        release: Arc<kovi::tokio::sync::Semaphore>,
    }

    impl MemoryStore for BlockingRecallStore {
        fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> MemoryStoreFuture<'a, Memory> {
            Box::pin(async move {
                Memory::from_draft(MemoryId::new(), draft, Utc::now()).map_err(|error| {
                    MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })
            })
        }

        fn recall<'a>(&'a self, _query: &'a MemoryQuery) -> MemoryStoreFuture<'a, Vec<Memory>> {
            let entered = self
                .entered
                .lock()
                .unwrap_or_else(|lock| lock.into_inner())
                .take();
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                if let Some(entered) = entered {
                    let _ = entered.send(());
                    release
                        .acquire()
                        .await
                        .expect("test recall semaphore remains open")
                        .forget();
                }
                Ok(Vec::new())
            })
        }

        fn forget(&self, _scope: MemoryScope, _id: MemoryId) -> MemoryStoreFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
    }

    struct EmptyGoalStore;

    impl GoalStore for EmptyGoalStore {
        fn get(&self, _id: yunxi_core::GoalId) -> GoalStoreFuture<'_, Option<Goal>> {
            Box::pin(async { Ok(None) })
        }

        fn list<'a>(&'a self, _owner: &'a Owner, _limit: usize) -> GoalStoreFuture<'a, Vec<Goal>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[derive(Default)]
    struct StatefulOpenLoopStore {
        items: Mutex<HashMap<yunxi_core::OpenLoopId, OpenLoop>>,
    }

    impl StatefulOpenLoopStore {
        fn with_item(item: OpenLoop) -> Self {
            Self {
                items: Mutex::new(HashMap::from([(item.id(), item)])),
            }
        }

        fn transition(
            &self,
            id: yunxi_core::OpenLoopId,
            status: OpenLoopStatus,
            now: DateTime<Utc>,
        ) -> Result<OpenLoop, OpenLoopStoreError> {
            let mut items = self.items.lock().unwrap_or_else(|lock| lock.into_inner());
            let current = items
                .get(&id)
                .cloned()
                .ok_or(OpenLoopStoreError::NotFound { id })?;
            let updated = current.transition(status, now).map_err(|error| {
                OpenLoopStoreError::InvalidRequest {
                    reason: error.to_string(),
                }
            })?;
            items.insert(id, updated.clone());
            Ok(updated)
        }
    }

    impl OpenLoopStore for StatefulOpenLoopStore {
        fn create<'a>(&'a self, draft: &'a OpenLoopDraft) -> OpenLoopStoreFuture<'a, OpenLoop> {
            Box::pin(async move {
                let item = OpenLoop::from_draft(yunxi_core::OpenLoopId::new(), draft, Utc::now())
                    .map_err(|error| OpenLoopStoreError::InvalidRequest {
                    reason: error.to_string(),
                })?;
                self.items
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .insert(item.id(), item.clone());
                Ok(item)
            })
        }

        fn get<'a>(
            &'a self,
            id: yunxi_core::OpenLoopId,
        ) -> OpenLoopStoreFuture<'a, Option<OpenLoop>> {
            Box::pin(async move {
                Ok(self
                    .items
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .get(&id)
                    .cloned())
            })
        }

        fn list<'a>(
            &'a self,
            owner: &'a Owner,
            limit: usize,
        ) -> OpenLoopStoreFuture<'a, Vec<OpenLoop>> {
            Box::pin(async move {
                Ok(self
                    .items
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .values()
                    .filter(|item| item.owner() == *owner)
                    .take(limit)
                    .cloned()
                    .collect())
            })
        }

        fn claim_due(
            &self,
            _now: DateTime<Utc>,
            _limit: usize,
        ) -> OpenLoopStoreFuture<'_, Vec<OpenLoop>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn defer(
            &self,
            id: yunxi_core::OpenLoopId,
            _due_at: Option<DateTime<Utc>>,
            _now: DateTime<Utc>,
        ) -> OpenLoopStoreFuture<'_, OpenLoop> {
            Box::pin(async move {
                self.items
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .get(&id)
                    .cloned()
                    .ok_or(OpenLoopStoreError::NotFound { id })
            })
        }

        fn resolve(
            &self,
            id: yunxi_core::OpenLoopId,
            now: DateTime<Utc>,
        ) -> OpenLoopStoreFuture<'_, OpenLoop> {
            Box::pin(async move { self.transition(id, OpenLoopStatus::Resolved, now) })
        }

        fn cancel(
            &self,
            id: yunxi_core::OpenLoopId,
            now: DateTime<Utc>,
        ) -> OpenLoopStoreFuture<'_, OpenLoop> {
            Box::pin(async move { self.transition(id, OpenLoopStatus::Cancelled, now) })
        }

        fn recover_stale_triggered(
            &self,
            _now: DateTime<Utc>,
            _limit: usize,
        ) -> OpenLoopStoreFuture<'_, usize> {
            Box::pin(async { Ok(0) })
        }
    }

    fn test_runtime() -> (Arc<MindRuntime>, Arc<InMemoryMindStore>) {
        let store = Arc::new(InMemoryMindStore::new());
        let services = MindServices::from_store(Arc::clone(&store));
        let runtime = Arc::new(
            MindRuntime::new(services, MindConfig::default()).expect("valid test Mind runtime"),
        );
        (runtime, store)
    }

    fn active_config() -> MindConfig {
        serde_json::from_value(serde_json::json!({"influence_mode": "active"}))
            .expect("active Mind config")
    }

    fn active_test_runtime() -> (Arc<MindRuntime>, Arc<InMemoryMindStore>) {
        let store = Arc::new(InMemoryMindStore::new());
        let services = MindServices::from_store(Arc::clone(&store));
        let runtime = Arc::new(
            MindRuntime::new(services, active_config()).expect("valid active Mind runtime"),
        );
        (runtime, store)
    }

    fn shadow_test_runtime() -> (Arc<MindRuntime>, Arc<InMemoryMindStore>) {
        let store = Arc::new(InMemoryMindStore::new());
        let services = MindServices::from_store(Arc::clone(&store));
        let runtime = Arc::new(
            MindRuntime::new(
                services,
                serde_json::from_value(serde_json::json!({"influence_mode": "shadow"}))
                    .expect("shadow Mind config"),
            )
            .expect("valid shadow Mind runtime"),
        );
        (runtime, store)
    }

    fn active_runtime_with_open_loops(
        open_loops: Arc<StatefulOpenLoopStore>,
    ) -> (Arc<MindRuntime>, Arc<InMemoryMindStore>) {
        let store = Arc::new(InMemoryMindStore::new());
        let services = MindServices::from_store(Arc::clone(&store));
        let context = MindContextServices::new(
            Arc::new(EmptyMemoryStore),
            open_loops,
            Arc::new(EmptyGoalStore),
        );
        let runtime = Arc::new(
            MindRuntime::new(services, active_config())
                .expect("valid active Mind runtime")
                .with_context_services(context),
        );
        (runtime, store)
    }

    fn direct_message(
        person_id: yunxi_core::PersonId,
        conversation_id: ConversationId,
        content: &str,
    ) -> WorldEvent {
        WorldEvent::message_received(
            EventPriority::High,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id,
                sender: person_id,
                content: MessageContent::text(content),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Direct,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: true,
                visible_reply_allowed: true,
            },
        )
    }

    fn casual_direct_message(
        person_id: yunxi_core::PersonId,
        conversation_id: ConversationId,
        content: &str,
    ) -> WorldEvent {
        let WorldEventKind::MessageReceived(mut message) =
            direct_message(person_id, conversation_id, content)
                .kind()
                .clone()
        else {
            unreachable!()
        };
        message.addressed_to_agent = false;
        message.explicit_request = false;
        WorldEvent::message_received(EventPriority::Normal, message)
    }

    async fn active_planner_input(runtime: &MindRuntime, event: WorldEvent) -> PlannerInput {
        let request = MindSnapshotRequest::for_event(
            &event,
            None,
            runtime.config().snapshot_limits(),
            MindInfluenceMode::Active,
        )
        .expect("active snapshot request");
        let snapshot = MindSnapshotProvider::snapshot(runtime, &request)
            .await
            .expect("active snapshot");
        assert!(!snapshot.is_empty());
        assert_eq!(snapshot.influence_mode(), MindInfluenceMode::Active);
        PlannerInput::new(event, PlannerStateSnapshot::empty()).with_mind(snapshot)
    }

    fn candidate_context(event: &WorldEvent) -> MindCandidateContext {
        let WorldEventKind::MessageReceived(message) = event.kind() else {
            panic!("test event must be a message");
        };
        MindCandidateContext {
            person_id: message.sender,
            conversation_id: message.conversation_id,
            conversation_kind: message.conversation_kind,
            event_id: event.id(),
            occurred_at: event.occurred_at(),
            trace: event.trace(),
        }
    }

    #[test]
    fn answer_matching_is_conservative_but_handles_chinese_topics() {
        assert!(answer_matches_question(
            "你今天面试怎么样？",
            "我面试过了，结果还不错"
        ));
        assert!(!answer_matches_question(
            "你今天面试怎么样？",
            "你觉得面试怎么样？"
        ));
        assert!(!answer_matches_question(
            "你今天面试怎么样？",
            "今天天气很好"
        ));
    }

    /// **人设种子文案必须能过立场的词面闸。**
    ///
    /// 种子是直接写库的，不经过 `global_state_text_rejection`；一旦哪条种子含了
    /// 「你 / 他 / 她 / 用户 / qq」这类词，它就会成为**模型永远造不出来、因而
    /// `challenge` 的 target 也对不上**的看法——种子与学来的看法就成了两套互不相认
    /// 的东西。所以这道闸要在测试里对着种子清单跑一遍。
    #[test]
    fn seed_beliefs_survive_the_stance_text_guard() {
        for belief in yunxi_core::seeded_beliefs(Utc::now()) {
            if let Some(reason) = global_state_text_rejection(belief.proposition()) {
                panic!(
                    "种子文案过不了立场词面闸（{reason}）：{}",
                    belief.proposition()
                );
            }
        }
    }

    /// **证据的可靠度按每条经历自己的来源取，不再一律按"反思"算。**
    ///
    /// 在这之前，用户当面说的话与她自己心里过一遍在证据强度上完全一样（都按
    /// `Reflection` 的 0.55 算），而 `reliability_of` 那张表存在的全部意义就是区分
    /// 这两者。这条从"事件带来源 → 证据取对可靠度"整条链路钉住。
    #[test]
    fn stance_evidence_takes_its_reliability_from_each_experience_source() {
        let now = Utc::now();
        let event = |source| ReflectionEvent {
            event_id: EventId::new(),
            evidence_kind: EvidenceKind::Message(MessageId::new()),
            scope: MindScope::Global,
            summary: format!("一段来自 {source:?} 的经历"),
            salience: 0.6,
            occurred_at: now,
            evidence_source: source,
        };
        let inputs = [
            event(BeliefSource::Conversation),
            event(BeliefSource::Experience),
            event(BeliefSource::Reflection),
        ];
        let evidence = stance_evidence(&inputs, EvidencePolarity::Supports);
        assert_eq!(evidence.len(), 3, "三条经历都该成为证据");
        let reliabilities: Vec<f32> = evidence.iter().map(|item| item.reliability()).collect();
        // `stance_evidence` 取最近的排在前面，所以顺序与输入相反。
        assert_eq!(
            reliabilities,
            vec![
                yunxi_core::reliability_of(BeliefSource::Reflection),
                yunxi_core::reliability_of(BeliefSource::Experience),
                yunxi_core::reliability_of(BeliefSource::Conversation),
            ],
            "每条证据必须按它自己那份经历的来源取可靠度"
        );
        assert!(
            reliabilities[2] > reliabilities[0],
            "用户明说必须比自己想一遍更硬：{} vs {}",
            reliabilities[2],
            reliabilities[0]
        );
        // 指向也要原样带过去，不能在搬运时被换回"事件 id"。
        let kinds: Vec<EvidenceKind> = evidence.iter().map(|item| item.kind()).collect();
        assert_eq!(
            kinds,
            inputs
                .iter()
                .rev()
                .map(|event| event.evidence_kind)
                .collect::<Vec<_>>(),
            "证据必须指向那段经历自己的指向"
        );
        assert!(matches!(kinds[0], EvidenceKind::Message(_)));
    }

    fn reflection_memory(summary: &str, source: Option<MindSource>) -> ReflectionMemory {
        ReflectionMemory {
            memory_id: yunxi_core::MemoryId::new(),
            summary: summary.to_string(),
            source,
        }
    }

    /// **被引用的记忆成为证据，而且按它自己的来源取档次。**
    ///
    /// 这条把"记忆记下来源"那一路改动接上了消费端：没有它，`Memory.source` 那一列
    /// 只是躺着的数据，`Experience` 这一档也仍然没有生产者。
    #[test]
    fn a_cited_memory_becomes_evidence_with_its_own_tier() {
        let memories = vec![
            reflection_memory("他当面说过这件事", Some(MindSource::Conversation)),
            reflection_memory("我自己试过一次", Some(MindSource::Experience)),
            reflection_memory("很久以前的一条，来源不明", None),
        ];
        let candidates = parse_stance_candidates(
            r#"[{"kind":"form","proposition":"我认为先问清楚再动手","basis":[1,2,3]}]"#,
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].basis, vec![0, 1, 2], "编号要转成 0 基");

        let updates = stance_updates(
            &candidates,
            &[],
            &[],
            &memories,
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        assert_eq!(updates.len(), 1);
        let evidence = updates[0].evidence_refs.clone();
        assert_eq!(evidence.len(), 3, "三条被引用的记忆都该成为证据");
        assert!(
            evidence
                .iter()
                .all(|item| matches!(item.kind(), EvidenceKind::Memory(_))),
            "证据要指向记忆，而不是经历过的事件：{:?}",
            evidence.iter().map(|item| item.kind()).collect::<Vec<_>>()
        );
        let reliabilities: Vec<f32> = evidence.iter().map(|item| item.reliability()).collect();
        assert_eq!(
            reliabilities,
            vec![
                yunxi_core::reliability_of(BeliefSource::Conversation),
                yunxi_core::reliability_of(BeliefSource::Experience),
                // 来源未知走最保守的那一档，不是"用户明说"。
                yunxi_core::reliability_of(BeliefSource::Reflection),
            ],
            "每条证据按它自己那份记忆的来源取档次"
        );
    }

    /// **引用不到（没编号、编号越界、编号全是 0）就退回最近的经历。**
    ///
    /// 退回而不是"没有证据"：看法本身是有效的，只是它凭什么得按老口径算。若这里
    /// 变成空证据，一条没有编号的看法就永远推不动置信度——那是静默失效。
    #[test]
    fn an_unusable_basis_falls_back_to_the_recent_experiences() {
        let memories = vec![reflection_memory("只有一条", Some(MindSource::Experience))];
        let events = vec![ReflectionEvent {
            event_id: EventId::new(),
            evidence_kind: EvidenceKind::Event(EventId::new()),
            scope: MindScope::Global,
            summary: "一段经历".to_string(),
            salience: 0.6,
            occurred_at: Utc::now(),
            evidence_source: BeliefSource::Conversation,
        }];
        for raw in [
            r#"[{"kind":"form","proposition":"没有编号的看法"}]"#,
            r#"[{"kind":"form","proposition":"越界的编号","basis":[99]}]"#,
            r#"[{"kind":"form","proposition":"0 号不存在","basis":[0]}]"#,
        ] {
            let candidates = parse_stance_candidates(raw);
            assert_eq!(candidates.len(), 1, "解析不了编号不该丢掉整条候选：{raw}");
            let updates = stance_updates(
                &candidates,
                &[],
                &events,
                &memories,
                Utc::now(),
                &std::collections::HashMap::new(),
            );
            let evidence = &updates[0].evidence_refs;
            assert_eq!(evidence.len(), 1, "{raw}");
            assert!(
                matches!(evidence[0].kind(), EvidenceKind::Event(_)),
                "退回的那一路应当是经历：{raw}"
            );
        }
    }

    /// **提示词里记忆带编号、未结事项与目标也真的出现了。**
    ///
    /// 三路上下文此前被召回、被投影、然后没有人看（每个 scope 每次反思白读三次库）。
    /// 这条钉住"真的有读者"；没有编号，模型就没有办法引用它们。
    #[test]
    fn the_stance_prompt_shows_numbered_memories_and_pending_items() {
        let mut input = reflection_input_with_events(1);
        input.salient_memories = vec![
            reflection_memory("他答应下周寄东西", Some(MindSource::Conversation)),
            reflection_memory("我自己试过一次", Some(MindSource::Experience)),
        ];
        input.open_loop_summaries = vec!["还欠他一个答复".to_string()];
        input.goal_summaries = vec!["把延迟压下来".to_string()];

        let messages = stance_formation_messages(&input, &[]);
        let user = &messages[1].content;
        assert!(
            user.contains("[1] 他答应下周寄东西"),
            "记忆要带编号：{user}"
        );
        assert!(user.contains("[2] 我自己试过一次"), "编号要连着排：{user}");
        assert!(user.contains("还欠他一个答复"), "未结事项要出现：{user}");
        assert!(user.contains("（目标）把延迟压下来"), "目标要出现：{user}");
        assert!(
            messages[0].content.contains("basis"),
            "协议要说明 basis 怎么填，否则模型不会用"
        );
    }

    /// **记忆来源 → 证据档次的口径表。**
    #[test]
    fn memory_sources_map_to_the_documented_evidence_tiers() {
        for (source, expected) in [
            (Some(MindSource::Seed), BeliefSource::Seed),
            (Some(MindSource::Experience), BeliefSource::Experience),
            (Some(MindSource::Conversation), BeliefSource::Conversation),
            (Some(MindSource::ToolResult), BeliefSource::ToolResult),
            (Some(MindSource::Reflection), BeliefSource::Reflection),
            (Some(MindSource::Inference), BeliefSource::Inference),
            // 管理端写下的记忆与"用户明说"同档（口径同 interest_evidence_source）。
            (Some(MindSource::Admin), BeliefSource::Conversation),
            // 未知走最保守那一档。
            (None, BeliefSource::Reflection),
        ] {
            assert_eq!(
                yunxi_core::evidence_tier_of_memory_source(source),
                expected,
                "{source:?} 的档次与口径不一致"
            );
        }
    }

    /// **观察器真的把用户消息标成了 0.9 那一档**，不只是那个纯函数写对了。
    ///
    /// 只测 `experience_source_for` 挡不住"观察器绕过它、自己写死一档"这种改法，
    /// 所以这里从 `observe_event` 一路走到 `reflection_input`，看实际记下来的来源。
    #[tokio::test]
    async fn observing_a_user_message_records_it_as_conversation_evidence() {
        let store = Arc::new(InMemoryMindStore::new());
        let services = MindServices::from_store(Arc::clone(&store));
        let runtime = MindRuntime::new(services, active_config()).expect("valid Mind runtime");
        let person_id = yunxi_core::PersonId::new();
        let conversation_id = ConversationId::new();

        let message = direct_message(person_id, conversation_id, "我觉得你刚才答得太敷衍");
        let WorldEventKind::MessageReceived(received) = message.kind() else {
            panic!("direct_message 应当造出用户消息事件");
        };
        let message_id = received.message_id;
        runtime
            .observe_event(&message)
            .await
            .expect("observe message");

        let input = runtime
            .reflection_input(
                MindScope::Person { person_id },
                ReflectionTrigger::Idle,
                Utc::now(),
            )
            .await
            .expect("reflection input")
            .expect("消息应当进得了反思窗口");
        assert!(!input.recent_events.is_empty(), "至少要记下一条经历");
        assert!(
            input
                .recent_events
                .iter()
                .all(|event| event.evidence_source == BeliefSource::Conversation),
            "用户消息必须记为 Conversation（0.9 那一档），实际：{:?}",
            input
                .recent_events
                .iter()
                .map(|event| event.evidence_source)
                .collect::<Vec<_>>()
        );
        assert!(
            input
                .recent_events
                .iter()
                .all(|event| event.evidence_kind == EvidenceKind::Message(message_id)),
            "**证据要指向那条消息本身**，不是「有个消息事件发生过」：{:?}",
            input
                .recent_events
                .iter()
                .map(|event| event.evidence_kind)
                .collect::<Vec<_>>()
        );
    }

    /// **只有这两类事件进反思窗口，而且各自带对自己的档位。**
    ///
    /// 写错一档的后果在日志里完全看不出来：用户当面说的话会被当成她自己想了一遍。
    #[test]
    fn only_messages_and_collisions_enter_reflection_and_messages_are_the_hardest() {
        let person = yunxi_core::PersonId::new();
        let conversation = ConversationId::new();
        let message = direct_message(person, conversation, "我觉得你刚才答得太敷衍");
        assert_eq!(
            experience_source_for(message.kind()),
            Some(BeliefSource::Conversation),
            "用户消息是 0.9 那一档"
        );

        // 其余事件一律不进窗口——它们的载荷是机器标签，不是她能反思的内容。
        for kind in [
            WorldEventKind::ActionFailed(yunxi_core::ActionFailedEvent {
                idempotency_key: "k".to_string(),
                error_category: "rate_limited".to_string(),
            }),
            WorldEventKind::ActionSucceeded(yunxi_core::ActionSucceededEvent {
                idempotency_key: "k".to_string(),
            }),
            WorldEventKind::IdleTick,
        ] {
            assert_eq!(
                experience_source_for(&kind),
                None,
                "这类事件不该进反思窗口：{kind:?}"
            );
        }
    }

    /// **`ToolResult` 还没有生产者，而 `Experience` 只从记忆那一路来。**
    ///
    /// `reliability_of` 曾经有四个条目在生产路径上从没被读过，而且没有任何东西会因此
    /// 变红——这就是"值写好了、没人用"能活很久的原因。这条测试对着**真实产出代码**
    /// 钉住三件事：
    ///
    /// 1. 声称有生产者的几档真的产出得到（`Seed` 来自 `seeded_beliefs`）；
    /// 2. `ToolResult` **确实**没有任何产出点——哪天有人接上，这里会红，逼着把
    ///    `reliability_of` 上方的文档一起改掉；
    /// 3. `Experience` 走的是**记忆**那一路：情节升格成的记忆带
    ///    `MindSource::Experience`。所以它不该出现在"反思事件"这条产出点上
    ///    （那是 `Conversation` 与 `Reflection` 的地盘）。
    #[test]
    fn tool_result_stays_unproduced_and_experience_comes_only_from_memories() {
        let seeds = yunxi_core::seeded_beliefs(Utc::now());
        assert!(!seeds.is_empty(), "Seed 这一档必须真的有产出");
        assert!(
            seeds
                .iter()
                .all(|belief| belief.source() == BeliefSource::Seed),
            "种子产出点只能产出 Seed"
        );

        let person = yunxi_core::PersonId::new();
        let conversation = ConversationId::new();
        let message = direct_message(person, conversation, "一句话");

        // 每一个可能被观察的世界事件：要么不进窗口，要么只能落进 Conversation/Reflection。
        let observed_kinds = [
            message.kind(),
            &WorldEventKind::MessageCollisionDetected(yunxi_core::MessageCollisionDetectedEvent {
                conversation_id: conversation,
                outgoing_generation: 1,
                conversation_version: 2,
                fingerprint: 3,
            }),
            &WorldEventKind::ActionFailed(yunxi_core::ActionFailedEvent {
                idempotency_key: "k".to_string(),
                error_category: "rate_limited".to_string(),
            }),
            &WorldEventKind::ToolFailed(yunxi_core::ToolFailedEvent {
                operation: "weather".to_string(),
                error_category: "timeout".to_string(),
                detail: "upstream timeout".to_string(),
                requires_follow_up: false,
            }),
            &WorldEventKind::GoalCompleted(yunxi_core::GoalCompletedEvent {
                goal_id: yunxi_core::GoalId::new(),
            }),
            &WorldEventKind::IdleTick,
        ];
        for kind in observed_kinds {
            let source = experience_source_for(kind);
            assert!(
                !matches!(
                    source,
                    Some(BeliefSource::Experience | BeliefSource::ToolResult)
                ),
                "{kind:?} 被接进了 {source:?} 这一档——反思事件这一路只该产出 \
                 Conversation / Reflection，请同步改掉 reliability_of 上方的文档"
            );
        }

        // 种子那一侧同样不产出这两档。
        assert!(
            seeds.iter().all(|belief| !matches!(
                belief.source(),
                BeliefSource::Experience | BeliefSource::ToolResult
            )),
            "种子产出点不该产出这两档"
        );

        // `ToolResult` 全无产出点：既没有哪个事件来源是它，也没有哪条记忆会标成它。
        assert!(
            yunxi_core::MindSource::ALL.into_iter().all(|source| {
                yunxi_core::evidence_tier_of_memory_source(Some(source)) != BeliefSource::ToolResult
                    || source == yunxi_core::MindSource::ToolResult
            }),
            "记忆来源到证据档次的映射不该凭空造出 ToolResult"
        );
    }

    #[test]
    fn global_candidate_filter_rejects_person_and_sensitive_inferences() {
        assert!(safe_global_state_text("我认为诚实比迎合更重要"));
        assert!(safe_global_state_text("我觉得你更喜欢安静"));
        assert!(!safe_global_state_text("联系 13812345678"));
        assert!(safe_global_state_text("我觉得 30 岁之前该多试错"));
        assert!(safe_global_state_text("我认为 2001 太空漫游是最好的科幻片"));
        assert!(global_state_text_rejection("联系 13812345678").is_some());
        assert_eq!(
            global_state_text_rejection("   ").as_deref(),
            Some("内容为空")
        );
        assert_eq!(candidate_preview("短"), "短");
        assert!(candidate_preview(&"长".repeat(100)).ends_with('…'));
        assert!(safe_scoped_question_text("你今天面试结果怎么样？"));
        assert!(!safe_scoped_question_text("号码 13812345678 是谁"));
    }

    #[test]
    fn negative_belief_candidate_records_contradicting_evidence() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let proposition = "静态类型总能提高开发效率";
            let supporting_event = direct_message(person_id, conversation_id, "最初我赞同这个观点");
            runtime
                .persist_candidates(PendingCandidates {
                    idempotency_key: "supporting-belief".to_string(),
                    context: candidate_context(&supporting_event),
                    candidates: MindCandidates {
                        belief: Some(MindBeliefCandidate {
                            proposition: proposition.to_string(),
                            confidence_delta: 0.2,
                            nature: BeliefNature::Stance,
                        }),
                        ..MindCandidates::default()
                    },
                    erasure_epoch: 0,
                    registered_at: Utc::now(),
                })
                .await
                .expect("persist supporting belief");
            let before = BeliefStore::relevant(
                store.as_ref(),
                &[MindScope::Global],
                proposition,
                Utc::now(),
                1,
            )
            .await
            .expect("belief query")
            .into_iter()
            .next()
            .expect("stored belief");

            let contradicting_event =
                direct_message(person_id, conversation_id, "后来我发现这个观点并不总成立");
            runtime
                .persist_candidates(PendingCandidates {
                    idempotency_key: "contradicting-belief".to_string(),
                    context: candidate_context(&contradicting_event),
                    candidates: MindCandidates {
                        belief: Some(MindBeliefCandidate {
                            proposition: proposition.to_string(),
                            confidence_delta: -0.2,
                            nature: BeliefNature::Stance,
                        }),
                        ..MindCandidates::default()
                    },
                    erasure_epoch: 0,
                    registered_at: Utc::now(),
                })
                .await
                .expect("persist contradicting belief");

            let updated = BeliefStore::get(store.as_ref(), before.id())
                .await
                .expect("belief lookup")
                .expect("updated belief");
            assert!(updated.confidence() < before.confidence());
            assert_eq!(updated.contradiction_count(), 1);
            assert!(updated.evidence_refs().iter().any(|evidence| {
                evidence.kind() == EvidenceKind::Event(contradicting_event.id())
                    && evidence.polarity() == EvidencePolarity::Contradicts
            }));
        });
    }

    #[test]
    fn erasure_purges_pending_candidates_before_they_can_commit() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let event = direct_message(person_id, conversation_id, "我最近在学 Rust");
            assert!(runtime.register_candidates(
                "pending-reply".to_string(),
                candidate_context(&event),
                MindCandidates {
                    interest: Some(MindInterestCandidate {
                        topic: "Rust".to_string(),
                        novelty: 0.8,
                    }),
                    ..MindCandidates::default()
                },
            ));

            let guard = runtime
                .begin_erasure(Some(person_id), &[conversation_id])
                .await;
            runtime.commit_candidates("pending-reply");
            kovi::tokio::task::yield_now().await;

            assert!(
                InterestStore::relevant(store.as_ref(), "", 8)
                    .await
                    .expect("interest query")
                    .is_empty()
            );
            assert!(
                runtime
                    .pending_candidates
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .is_empty()
            );
            guard.finish().await;
        });
    }

    #[test]
    fn completed_erasure_invalidates_candidate_already_removed_from_pending_queue() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let event = direct_message(person_id, conversation_id, "以后继续聊 Rust");
            let pending = PendingCandidates {
                idempotency_key: "already-claimed-before-erasure".to_string(),
                context: candidate_context(&event),
                candidates: MindCandidates {
                    agenda: Some("以后继续聊 Rust".to_string()),
                    ..MindCandidates::default()
                },
                erasure_epoch: 0,
                registered_at: Utc::now(),
            };

            let guard = runtime
                .begin_erasure(Some(person_id), &[conversation_id])
                .await;
            MindDataErasure::erase_person(store.as_ref(), person_id)
                .await
                .expect("person erasure");
            MindDataErasure::erase_conversation(store.as_ref(), conversation_id)
                .await
                .expect("conversation erasure");
            guard.finish().await;

            runtime
                .persist_candidates(pending)
                .await
                .expect("stale candidate should fail closed");
            assert!(
                AgendaStore::list_active(
                    store.as_ref(),
                    &[MindScope::Person { person_id }],
                    Utc::now(),
                    8,
                )
                .await
                .expect("agenda query")
                .is_empty()
            );
        });
    }

    #[test]
    fn unfinished_mind_erasure_guard_keeps_scope_fail_closed() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, _) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let event = direct_message(person_id, conversation_id, "屏障仍应关闭");
            let request = MindSnapshotRequest::for_event(
                &event,
                None,
                MindSnapshotLimits::default(),
                MindInfluenceMode::Shadow,
            )
            .expect("snapshot request");

            let guard = runtime
                .begin_erasure(Some(person_id), &[conversation_id])
                .await;
            drop(guard);

            let snapshot = MindSnapshotProvider::snapshot(runtime.as_ref(), &request)
                .await
                .expect("blocked snapshot fails soft");
            assert!(snapshot.is_empty());
            assert!(!runtime.register_candidates(
                "blocked-after-failed-erasure".to_string(),
                candidate_context(&event),
                MindCandidates {
                    agenda: Some("不应写入".to_string()),
                    ..MindCandidates::default()
                },
            ));
        });
    }

    #[test]
    fn reflection_snapshot_from_before_erasure_cannot_write_an_episode() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let event = direct_message(person_id, conversation_id, "请认真记住这次很重要的变化");
            runtime.observe_event(&event).await.expect("observe event");
            let input = runtime
                .reflection_input(scope, ReflectionTrigger::HighSalienceEvent, Utc::now())
                .await
                .expect("reflection input")
                .expect("high-salience reflection");

            let guard = runtime
                .begin_erasure(Some(person_id), &[conversation_id])
                .await;
            MindDataErasure::erase_person(store.as_ref(), person_id)
                .await
                .expect("person erasure");
            MindDataErasure::erase_conversation(store.as_ref(), conversation_id)
                .await
                .expect("conversation erasure");
            guard.finish().await;

            runtime
                .process_reflection(input)
                .await
                .expect("stale reflection should be discarded");
            assert!(
                EpisodeStore::list_recent(
                    store.as_ref(),
                    &[scope],
                    Utc::now() - Duration::days(1),
                    8,
                )
                .await
                .expect("episode query")
                .is_empty()
            );
        });
    }

    #[test]
    fn stale_outgoing_key_cannot_release_mind_candidates() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let event = direct_message(person_id, conversation_id, "这个话题挺有意思");
            assert!(runtime.register_candidates(
                "winning-outgoing".to_string(),
                candidate_context(&event),
                MindCandidates {
                    agenda: Some("以后继续这个话题".to_string()),
                    ..MindCandidates::default()
                },
            ));

            runtime.commit_candidates("superseded-outgoing");
            kovi::tokio::task::yield_now().await;

            assert!(
                AgendaStore::list_active(
                    store.as_ref(),
                    &[MindScope::Person { person_id }],
                    Utc::now(),
                    8,
                )
                .await
                .expect("agenda query")
                .is_empty()
            );
            assert_eq!(
                runtime
                    .pending_candidates
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .len(),
                1
            );

            let guard = runtime
                .begin_erasure(Some(person_id), &[conversation_id])
                .await;
            guard.finish().await;
        });
    }

    #[test]
    fn erasure_blocks_snapshot_retrieval_even_when_global_state_exists() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let now = Utc::now();
            InterestStore::put(
                store.as_ref(),
                &Interest::new(
                    yunxi_core::InterestId::new(),
                    "Rust",
                    0.8,
                    0.7,
                    0.6,
                    MindSource::Seed,
                    now,
                )
                .expect("valid interest"),
                None,
            )
            .await
            .expect("seed interest");
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let event = direct_message(person_id, conversation_id, "Rust");
            let request = MindSnapshotRequest::for_event(
                &event,
                None,
                MindSnapshotLimits::default(),
                MindInfluenceMode::Shadow,
            )
            .expect("valid snapshot request");
            let before = MindSnapshotProvider::snapshot(runtime.as_ref(), &request)
                .await
                .expect("snapshot before erasure");
            assert!(!before.interests().is_empty());

            let guard = runtime
                .begin_erasure(Some(person_id), &[conversation_id])
                .await;
            let blocked = MindSnapshotProvider::snapshot(runtime.as_ref(), &request)
                .await
                .expect("blocked snapshot fails soft");
            assert!(blocked.is_empty());
            assert_eq!(runtime.metrics().blocked_snapshots, 1);
            guard.finish().await;
        });
    }

    #[test]
    fn person_erasure_waits_for_pending_snapshot_retrieval() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let store = Arc::new(InMemoryMindStore::new());
            let services = MindServices::from_store(Arc::clone(&store));
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let event = direct_message(person_id, conversation_id, "请认真记住这次很重要的变化");
            let runtime =
                MindRuntime::new(services, MindConfig::default()).expect("valid test Mind runtime");
            runtime.observe_event(&event).await.expect("observe event");

            let (recall_entered, recall_pending) = kovi::tokio::sync::oneshot::channel();
            let recall_release = Arc::new(kovi::tokio::sync::Semaphore::new(0));
            let context = MindContextServices::new(
                Arc::new(BlockingRecallStore {
                    entered: Mutex::new(Some(recall_entered)),
                    release: Arc::clone(&recall_release),
                }),
                Arc::new(StatefulOpenLoopStore::default()),
                Arc::new(EmptyGoalStore),
            );
            let runtime = Arc::new(runtime.with_context_services(context));
            let snapshot_runtime = Arc::clone(&runtime);
            let pending_snapshot = kovi::tokio::spawn(async move {
                snapshot_runtime
                    .reflection_input(scope, ReflectionTrigger::HighSalienceEvent, Utc::now())
                    .await
            });
            recall_pending.await.expect("snapshot retrieval started");

            let (erase_started, erase_pending) = kovi::tokio::sync::oneshot::channel();
            let erasure_runtime = Arc::clone(&runtime);
            let pending_erasure = kovi::tokio::spawn(async move {
                let _ = erase_started.send(());
                erasure_runtime
                    .begin_erasure(Some(person_id), &[conversation_id])
                    .await
            });
            erase_pending.await.expect("erasure task started");
            kovi::tokio::task::yield_now().await;
            assert!(
                !pending_erasure.is_finished(),
                "erasure must wait while snapshot retrieval holds the read barrier"
            );

            recall_release.add_permits(1);
            let input = pending_snapshot
                .await
                .expect("snapshot task")
                .expect("reflection input retrieval")
                .expect("high-salience reflection input");
            let guard = pending_erasure
                .await
                .expect("erasure acquires barrier after retrieval");
            MindDataErasure::erase_person(store.as_ref(), person_id)
                .await
                .expect("person erasure");
            MindDataErasure::erase_conversation(store.as_ref(), conversation_id)
                .await
                .expect("conversation erasure");
            guard.finish().await;

            runtime
                .process_reflection(input)
                .await
                .expect("pre-erasure reflection is discarded");
            assert!(
                EpisodeStore::list_recent(
                    store.as_ref(),
                    &[scope],
                    Utc::now() - Duration::days(1),
                    8,
                )
                .await
                .expect("episode query")
                .is_empty()
            );
        });
    }

    #[test]
    fn outgoing_mind_permit_pins_erasure_through_delivery_window() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let now = Utc::now();
            InterestStore::put(
                store.as_ref(),
                &Interest::new(
                    yunxi_core::InterestId::new(),
                    "Rust",
                    0.8,
                    0.7,
                    0.6,
                    MindSource::Seed,
                    now,
                )
                .expect("valid interest"),
                None,
            )
            .await
            .expect("seed interest");
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let input = active_planner_input(
                runtime.as_ref(),
                direct_message(person_id, conversation_id, "聊聊 Rust"),
            )
            .await;
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            let key = "pinned-mind-delivery";
            assert!(runtime.register_outgoing_fence(key.to_string(), &input, projection));
            let permit = runtime
                .pin_revalidated_outgoing_fence(key)
                .await
                .expect("current Mind snapshot should receive a delivery permit");

            let erasure_runtime = Arc::clone(&runtime);
            let pending_erasure = kovi::tokio::spawn(async move {
                erasure_runtime
                    .begin_erasure(Some(person_id), &[conversation_id])
                    .await
            });
            kovi::tokio::task::yield_now().await;
            assert!(
                !pending_erasure.is_finished(),
                "erasure must wait until the outgoing delivery permit is released"
            );

            drop(permit);
            pending_erasure.await.expect("erasure task").finish().await;
        });
    }

    #[test]
    fn must_handle_outgoing_fence_refreshes_when_snapshot_changes() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Conversation { conversation_id };
            let created_at = Utc::now() - Duration::hours(1);
            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::SocialMotive("继续问面试结果".to_string()),
                0.8,
                0.8,
                0.5,
                AgendaSource::Interaction,
                created_at,
            )
            .expect("agenda");
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed agenda");
            let source = casual_direct_message(person_id, conversation_id, "之前的话题结束了。");
            let input = active_planner_input(runtime.as_ref(), source).await;
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            let drop_key = "must-handle-would-drop";
            assert!(runtime.register_outgoing_fence(
                drop_key.to_string(),
                &input,
                projection.clone()
            ));
            let changed = agenda.activate(1.0, Utc::now()).expect("agenda update");
            AgendaStore::put(store.as_ref(), &changed, Some(agenda.version()))
                .await
                .expect("persist agenda update");
            assert!(
                runtime.pin_outgoing_fence(drop_key, false).await.is_none(),
                "ordinary turns still defer when the snapshot moved"
            );

            let keep_key = "must-handle-refresh";
            assert!(runtime.register_outgoing_fence(keep_key.to_string(), &input, projection));
            let permit = runtime
                .pin_outgoing_fence(keep_key, true)
                .await
                .expect("addressed turns must re-validate and send instead of dropping");
            drop(permit);
        });
    }

    #[test]
    fn multi_message_batch_consumes_active_mind_reference_on_first_action_only() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let created_at = Utc::now() - Duration::hours(1);
            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::SocialMotive("继续聊之前的系统设计".to_owned()),
                0.8,
                0.8,
                0.6,
                AgendaSource::Interaction,
                created_at,
            )
            .expect("agenda");
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed agenda");
            let input = active_planner_input(
                runtime.as_ref(),
                casual_direct_message(person_id, conversation_id, "现在空下来了。"),
            )
            .await;
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            assert!(projection.reference().is_some());

            let first_key = "mind-batch:0";
            let second_key = "mind-batch:1";
            assert!(runtime.register_outgoing_fence(first_key.to_owned(), &input, projection));

            let first_permit = runtime
                .pin_revalidated_outgoing_fence(first_key)
                .await
                .expect("the first bubble receives the active Mind permit");
            drop(first_permit);
            runtime.commit_candidates(first_key);
            kovi::tokio::task::yield_now().await;

            let second_permit = runtime
                .pin_revalidated_outgoing_fence(second_key)
                .await
                .expect("the second bubble is intentionally unfenced");
            drop(second_permit);
            runtime.commit_candidates(second_key);
            kovi::tokio::task::yield_now().await;
            assert!(
                runtime
                    .outgoing_fences
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .iter()
                    .all(|fence| fence.idempotency_key != first_key)
            );
        });
    }

    #[test]
    fn proactive_mind_permit_pins_erasure_through_delivery_window() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let now = Utc::now() - Duration::hours(3);
            let curiosity = CuriosityItem::new(
                CuriosityId::new(),
                "你为什么换工作？",
                Some(person_id),
                None,
                0.9,
                now,
                Some(now + Duration::days(30)),
            )
            .expect("valid curiosity");
            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::Curiosity(curiosity.id()),
                0.9,
                0.9,
                0.5,
                AgendaSource::Curiosity,
                now,
            )
            .expect("valid curiosity agenda");
            CuriosityStore::put(store.as_ref(), &curiosity, None)
                .await
                .expect("seed curiosity");
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed curiosity agenda");
            let permit = runtime
                .pin_proactive_reference(MindProactiveReference::Curiosity(curiosity.id()))
                .await
                .expect("current proactive reference should receive a delivery permit");

            let erasure_runtime = Arc::clone(&runtime);
            let pending_erasure = kovi::tokio::spawn(async move {
                erasure_runtime
                    .begin_erasure(Some(person_id), &[conversation_id])
                    .await
            });
            kovi::tokio::task::yield_now().await;
            assert!(
                !pending_erasure.is_finished(),
                "erasure must wait until the proactive delivery permit is released"
            );

            drop(permit);
            pending_erasure.await.expect("erasure task").finish().await;
        });
    }

    #[test]
    fn shadow_decision_metrics_capture_token_and_snapshot_latency_delta() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = shadow_test_runtime();
            let now = Utc::now();
            let interest = Interest::new(
                yunxi_core::InterestId::new(),
                "Rust 类型系统",
                0.9,
                0.8,
                0.7,
                MindSource::Experience,
                now,
            )
            .expect("active interest");
            InterestStore::put(store.as_ref(), &interest, None)
                .await
                .expect("seed interest");
            AgendaStore::put(
                store.as_ref(),
                &AgendaItem::new(
                    AgendaItemId::new(),
                    MindScope::Global,
                    AgendaSubject::Interest(interest.id()),
                    0.9,
                    0.9,
                    0.5,
                    AgendaSource::Interest,
                    now,
                )
                .expect("interest agenda"),
                None,
            )
            .await
            .expect("seed interest agenda");
            let event = casual_direct_message(
                yunxi_core::PersonId::new(),
                ConversationId::new(),
                "这个话题已经聊完了。",
            );
            let request = MindSnapshotRequest::for_event(
                &event,
                None,
                runtime.config().snapshot_limits(),
                MindInfluenceMode::Shadow,
            )
            .expect("shadow snapshot request");
            let snapshot = MindSnapshotProvider::snapshot(runtime.as_ref(), &request)
                .await
                .expect("shadow snapshot");
            let input = PlannerInput::new(event, PlannerStateSnapshot::empty()).with_mind(snapshot);
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            assert!(projection.changes_baseline());

            runtime.observe_decision(projection, 37);
            let metrics = runtime.metrics();
            assert_eq!(metrics.snapshot_requests, 1);
            assert!(metrics.snapshot_latency_total_micros >= metrics.snapshot_latency_last_micros);
            assert!(metrics.snapshot_latency_max_micros >= metrics.snapshot_latency_last_micros);
            assert_eq!(metrics.decision_observations, 1);
            assert_eq!(metrics.shadow_decision_deltas, 1);
            assert_eq!(metrics.active_decision_deltas, 0);
            assert_eq!(metrics.estimated_extra_prompt_tokens, 37);
        });
    }

    #[test]
    fn interaction_cues_never_create_beliefs_or_preferences() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let now = Utc::now();
            InterestStore::put(
                store.as_ref(),
                &Interest::new(
                    yunxi_core::InterestId::new(),
                    "系统设计",
                    0.3,
                    0.4,
                    0.5,
                    MindSource::Seed,
                    now,
                )
                .expect("valid interest"),
                None,
            )
            .await
            .expect("seed interest");

            runtime
                .observe_interaction_cues(
                    yunxi_core::PersonId::new(),
                    yunxi_core::InteractionCues {
                        sentiment_valence: 0.8,
                        sentiment_arousal: 0.7,
                        sentiment_confidence: 1.0,
                        gratitude_strength: 1.0,
                    },
                )
                .await
                .expect("cue update");

            assert!(
                BeliefStore::relevant(store.as_ref(), &[MindScope::Global], "", Utc::now(), 8,)
                    .await
                    .expect("belief query")
                    .is_empty()
            );
            assert!(
                PreferenceStore::relevant(store.as_ref(), "", 8)
                    .await
                    .expect("preference query")
                    .is_empty()
            );
            assert_eq!(runtime.metrics().interest_updates, 1);
        });
    }

    #[test]
    fn open_question_agenda_obeys_persistent_cooldown() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let now = Utc::now();
            let question_id = OpenQuestionId::new();
            let scope = MindScope::Person {
                person_id: yunxi_core::PersonId::new(),
            };
            let item = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::OpenQuestion(question_id),
                0.8,
                0.8,
                0.5,
                AgendaSource::OpenQuestion,
                now,
            )
            .expect("valid agenda");
            AgendaStore::put(store.as_ref(), &item, None)
                .await
                .expect("seed agenda");
            assert!(
                runtime
                    .question_agenda_available(question_id, scope, now)
                    .await
                    .expect("available agenda")
            );

            let until = now + Duration::minutes(120);
            let cooled = item
                .with_cooldown(Some(until), now)
                .expect("valid cooldown");
            AgendaStore::put(store.as_ref(), &cooled, Some(item.version()))
                .await
                .expect("persist cooldown");
            assert!(
                !runtime
                    .question_agenda_available(question_id, scope, now)
                    .await
                    .expect("cooldown query")
            );
            assert!(
                runtime
                    .question_agenda_available(question_id, scope, until)
                    .await
                    .expect("expired cooldown query")
            );
        });
    }

    #[test]
    fn cooldown_agenda_items_still_count_toward_scope_capacity() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let store = Arc::new(InMemoryMindStore::new());
            let services = MindServices::from_store(Arc::clone(&store));
            let config: MindConfig =
                serde_json::from_value(serde_json::json!({"max_agenda_per_person": 1}))
                    .expect("bounded agenda config");
            let runtime = MindRuntime::new(services, config).expect("valid Mind runtime");
            let now = Utc::now();
            let scope = MindScope::Person {
                person_id: yunxi_core::PersonId::new(),
            };
            let item = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::OpenQuestion(OpenQuestionId::new()),
                0.8,
                0.8,
                0.5,
                AgendaSource::OpenQuestion,
                now,
            )
            .expect("valid agenda");
            AgendaStore::put(store.as_ref(), &item, None)
                .await
                .expect("seed agenda");
            let cooled = item
                .with_cooldown(Some(now + Duration::hours(2)), now)
                .expect("valid cooldown");
            AgendaStore::put(store.as_ref(), &cooled, Some(item.version()))
                .await
                .expect("persist cooldown");

            assert!(
                !runtime
                    .ensure_agenda(
                        scope,
                        AgendaSubject::Curiosity(CuriosityId::new()),
                        AgendaSource::Curiosity,
                        0.7,
                        0.4,
                        now,
                        TraceContext::root(EventId::new()),
                    )
                    .await
                    .expect("capacity check")
            );
            assert_eq!(
                AgendaStore::list_active(store.as_ref(), &[scope], DateTime::<Utc>::MAX_UTC, 8)
                    .await
                    .expect("all active agenda query")
                    .len(),
                1
            );
        });
    }

    #[test]
    fn curiosity_proactive_requires_an_available_agenda_item() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let now = Utc::now();
            let person_id = yunxi_core::PersonId::new();
            let scope = MindScope::Person { person_id };
            let curiosity = CuriosityItem::new(
                CuriosityId::new(),
                "你换工作主要是出于什么考虑？",
                Some(person_id),
                None,
                0.8,
                now - Duration::hours(3),
                Some(now + Duration::days(1)),
            )
            .expect("valid curiosity");
            CuriosityStore::put(store.as_ref(), &curiosity, None)
                .await
                .expect("seed curiosity");

            assert_eq!(
                runtime
                    .proactive_signals(person_id)
                    .await
                    .expect("signals without agenda"),
                MindProactiveSignals::default()
            );
            assert!(
                !runtime
                    .proactive_reference_current(MindProactiveReference::Curiosity(curiosity.id()))
                    .await
            );

            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::Curiosity(curiosity.id()),
                0.8,
                0.8,
                0.5,
                AgendaSource::Curiosity,
                now,
            )
            .expect("valid curiosity agenda");
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed curiosity agenda");

            let signals = runtime
                .proactive_signals(person_id)
                .await
                .expect("signals with agenda");
            assert_eq!(signals.topic.as_deref(), Some(curiosity.question()));
            assert_eq!(
                signals.reference,
                Some(MindProactiveReference::Curiosity(curiosity.id()))
            );
            assert!(
                runtime
                    .proactive_reference_current(MindProactiveReference::Curiosity(curiosity.id()))
                    .await
            );
        });
    }

    #[test]
    fn incoming_answer_resolves_question_and_agenda_before_next_plan() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let source = direct_message(person_id, conversation_id, "等面试结束后再问问结果");
            runtime
                .persist_candidates(PendingCandidates {
                    idempotency_key: "prepared-question".to_string(),
                    context: candidate_context(&source),
                    candidates: MindCandidates {
                        open_question: Some("你今天面试结果怎么样？".to_string()),
                        ..MindCandidates::default()
                    },
                    erasure_epoch: 0,
                    registered_at: Utc::now(),
                })
                .await
                .expect("persist question candidate");
            let scope = MindScope::Person { person_id };
            let question = OpenQuestionStore::list_open(store.as_ref(), &[scope], 8)
                .await
                .expect("open-question query")
                .into_iter()
                .next()
                .expect("stored open question");
            assert_eq!(
                AgendaStore::list_active(store.as_ref(), &[scope], Utc::now(), 8)
                    .await
                    .expect("agenda query")
                    .len(),
                1
            );
            runtime
                .mark_decision_used_inner(MindDecisionReference::OpenQuestion(question.id()))
                .await
                .expect("mark question as used");
            assert!(
                AgendaStore::list_active(store.as_ref(), &[scope], Utc::now(), 8)
                    .await
                    .expect("cooled agenda query")
                    .is_empty()
            );

            let answer = direct_message(person_id, conversation_id, "我面试过了，结果还不错");
            runtime
                .observe_event(&answer)
                .await
                .expect("observe answer");

            assert!(
                OpenQuestionStore::list_open(store.as_ref(), &[scope], 8)
                    .await
                    .expect("resolved question query")
                    .is_empty()
            );
            assert!(
                AgendaStore::list_active(store.as_ref(), &[scope], DateTime::<Utc>::MAX_UTC, 8,)
                    .await
                    .expect("resolved cooled agenda query")
                    .is_empty()
            );
        });
    }

    #[test]
    fn curiosity_resolved_before_pending_question_commit() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let created_at = Utc::now() - Duration::hours(3);
            let curiosity = CuriosityItem::new(
                CuriosityId::new(),
                "你为什么换工作？",
                Some(person_id),
                None,
                0.8,
                created_at,
                Some(created_at + Duration::days(30)),
            )
            .expect("curiosity");
            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::Curiosity(curiosity.id()),
                0.8,
                0.8,
                0.5,
                AgendaSource::Curiosity,
                created_at,
            )
            .expect("curiosity agenda");
            CuriosityStore::put(store.as_ref(), &curiosity, None)
                .await
                .expect("seed curiosity");
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed agenda");

            let input = active_planner_input(
                runtime.as_ref(),
                casual_direct_message(person_id, conversation_id, "刚才的话题说完了。"),
            )
            .await;
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            assert!(runtime.register_outgoing_fence(
                "pending-curiosity-question".to_string(),
                &input,
                projection,
            ));
            assert!(
                runtime
                    .proactive_reference_current(MindProactiveReference::Curiosity(curiosity.id()))
                    .await
            );

            runtime
                .observe_event(&direct_message(
                    person_id,
                    conversation_id,
                    "换工作主要是因为上一份工作太远了。",
                ))
                .await
                .expect("observe natural answer");

            assert!(
                !runtime
                    .proactive_reference_current(MindProactiveReference::Curiosity(curiosity.id()))
                    .await
            );
            assert!(
                !runtime
                    .pin_revalidated_outgoing_fence("pending-curiosity-question")
                    .await
                    .is_some()
            );
            assert_eq!(
                CuriosityStore::get(store.as_ref(), curiosity.id())
                    .await
                    .expect("curiosity lookup")
                    .expect("stored curiosity")
                    .status(),
                CuriosityStatus::Resolved
            );
            assert!(
                AgendaStore::list_active(store.as_ref(), &[scope], Utc::now(), 8)
                    .await
                    .expect("resolved agenda query")
                    .is_empty()
            );
        });
    }

    #[test]
    fn open_question_resolved_before_pending_question_commit() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let created_at = Utc::now() - Duration::hours(3);
            let question = OpenQuestion::new(
                OpenQuestionId::new(),
                scope,
                "你今天面试结果怎么样？",
                Vec::new(),
                0.8,
                created_at,
            )
            .expect("open question");
            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::OpenQuestion(question.id()),
                0.8,
                0.8,
                0.5,
                AgendaSource::OpenQuestion,
                created_at,
            )
            .expect("question agenda");
            OpenQuestionStore::put(store.as_ref(), &question, None)
                .await
                .expect("seed question");
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed agenda");

            let input = active_planner_input(
                runtime.as_ref(),
                casual_direct_message(person_id, conversation_id, "之前那个话题先到这里。"),
            )
            .await;
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            assert_eq!(
                projection.disposition(),
                yunxi_core::DecisionDisposition::AskQuestion
            );
            assert!(runtime.register_outgoing_fence(
                "pending-open-question".to_string(),
                &input,
                projection,
            ));

            runtime
                .observe_event(&direct_message(
                    person_id,
                    conversation_id,
                    "我今天面试过了，结果还不错。",
                ))
                .await
                .expect("observe answer");

            assert!(
                !runtime
                    .pin_revalidated_outgoing_fence("pending-open-question")
                    .await
                    .is_some()
            );
            assert!(
                OpenQuestionStore::list_open(store.as_ref(), &[scope], 8)
                    .await
                    .expect("resolved question query")
                    .is_empty()
            );
            assert!(
                AgendaStore::list_active(store.as_ref(), &[scope], Utc::now(), 8)
                    .await
                    .expect("resolved agenda query")
                    .is_empty()
            );
        });
    }

    #[test]
    fn open_loop_resolved_before_proactive_commit() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let created_at = Utc::now() - Duration::hours(3);
            let open_loop = OpenLoop::new(
                yunxi_core::OpenLoopId::new(),
                Owner::Person(person_id),
                OpenLoopKind::FollowUp,
                "你今天面试结果怎么样？",
                created_at,
            )
            .expect("open loop");
            let open_loop_id = open_loop.id();
            let open_loops = Arc::new(StatefulOpenLoopStore::with_item(open_loop));
            let (runtime, store) = active_runtime_with_open_loops(Arc::clone(&open_loops));
            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::OpenLoop(open_loop_id),
                0.9,
                0.9,
                0.7,
                AgendaSource::OpenLoop,
                created_at,
            )
            .expect("open-loop agenda");
            let agenda_id = agenda.id();
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed agenda");

            assert!(
                runtime
                    .proactive_reference_current(MindProactiveReference::Agenda(agenda_id))
                    .await
            );
            let input = active_planner_input(
                runtime.as_ref(),
                casual_direct_message(person_id, conversation_id, "技术问题已经聊完了。"),
            )
            .await;
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            assert_eq!(
                projection.disposition(),
                yunxi_core::DecisionDisposition::ResumeAgenda
            );
            assert!(runtime.register_outgoing_fence(
                "pending-open-loop-proactive".to_string(),
                &input,
                projection,
            ));

            runtime
                .observe_event(&direct_message(
                    person_id,
                    conversation_id,
                    "我今天面试过了，结果还不错。",
                ))
                .await
                .expect("observe open-loop answer");

            assert!(
                !runtime
                    .proactive_reference_current(MindProactiveReference::Agenda(agenda_id))
                    .await
            );
            assert!(
                !runtime
                    .pin_revalidated_outgoing_fence("pending-open-loop-proactive")
                    .await
                    .is_some()
            );
            assert!(
                OpenLoopStore::get(open_loops.as_ref(), open_loop_id)
                    .await
                    .expect("open-loop lookup")
                    .expect("stored open loop")
                    .status()
                    .is_terminal()
            );
            assert!(
                AgendaStore::list_active(store.as_ref(), &[scope], Utc::now(), 8)
                    .await
                    .expect("resolved agenda query")
                    .is_empty()
            );
        });
    }

    #[test]
    fn inner_agenda_changes_affect_revalidation() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let created_at = Utc::now() - Duration::hours(1);
            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::SocialMotive("继续聊之前的系统设计".to_string()),
                0.8,
                0.8,
                0.6,
                AgendaSource::Interaction,
                created_at,
            )
            .expect("agenda");
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed agenda");
            let input = active_planner_input(
                runtime.as_ref(),
                casual_direct_message(person_id, conversation_id, "现在空下来了。"),
            )
            .await;
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            assert!(runtime.register_outgoing_fence(
                "pending-agenda-resume".to_string(),
                &input,
                projection,
            ));

            let changed = agenda
                .activate(1.0, Utc::now())
                .expect("agenda activation update");
            AgendaStore::put(store.as_ref(), &changed, Some(agenda.version()))
                .await
                .expect("persist agenda update");

            assert!(
                !runtime
                    .pin_revalidated_outgoing_fence("pending-agenda-resume")
                    .await
                    .is_some()
            );
            assert_eq!(runtime.metrics().outgoing_fences_stale, 1);
        });
    }

    #[test]
    fn collision_does_not_duplicate_curiosity() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let source = direct_message(person_id, conversation_id, "我最近换工作了");
            let candidates = MindCandidates {
                curiosity: Some("你为什么换工作？".to_string()),
                ..MindCandidates::default()
            };
            runtime
                .persist_candidates(PendingCandidates {
                    idempotency_key: "first-curiosity".to_string(),
                    context: candidate_context(&source),
                    candidates: candidates.clone(),
                    erasure_epoch: 0,
                    registered_at: Utc::now(),
                })
                .await
                .expect("persist first curiosity");
            let collision = WorldEvent::new(
                Utc::now(),
                EventScope::Conversation { conversation_id },
                EventPriority::High,
                WorldEventKind::MessageCollisionDetected(MessageCollisionDetectedEvent {
                    conversation_id,
                    outgoing_generation: 1,
                    conversation_version: 2,
                    fingerprint: 3,
                }),
            );
            runtime
                .observe_event(&collision)
                .await
                .expect("observe collision");
            runtime
                .persist_candidates(PendingCandidates {
                    idempotency_key: "replacement-curiosity".to_string(),
                    context: candidate_context(&source),
                    candidates,
                    erasure_epoch: 0,
                    registered_at: Utc::now(),
                })
                .await
                .expect("persist replacement curiosity");

            let scope = MindScope::Person { person_id };
            assert_eq!(
                CuriosityStore::list_open(store.as_ref(), &[scope], Utc::now(), 8)
                    .await
                    .expect("curiosity query")
                    .len(),
                1
            );
            assert_eq!(
                AgendaStore::list_active(store.as_ref(), &[scope], Utc::now(), 8)
                    .await
                    .expect("agenda query")
                    .len(),
                1
            );
            assert_eq!(
                runtime
                    .recent_events
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .for_scope(MindScope::Conversation { conversation_id })
                    .len(),
                1
            );
        });
    }

    #[test]
    fn stale_pending_outgoing_does_not_write_wrong_episode() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = active_test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Conversation { conversation_id };
            let created_at = Utc::now() - Duration::hours(1);
            let agenda = AgendaItem::new(
                AgendaItemId::new(),
                scope,
                AgendaSubject::SocialMotive("继续问面试结果".to_string()),
                0.8,
                0.8,
                0.5,
                AgendaSource::Interaction,
                created_at,
            )
            .expect("agenda");
            AgendaStore::put(store.as_ref(), &agenda, None)
                .await
                .expect("seed agenda");
            let source = casual_direct_message(person_id, conversation_id, "之前的话题结束了。");
            let input = active_planner_input(runtime.as_ref(), source.clone()).await;
            let projection =
                MindDecisionProjection::for_input(&input, yunxi_core::DecisionDisposition::Reply);
            let key = "stale-pending-with-candidate";
            assert!(runtime.register_outgoing_fence(key.to_string(), &input, projection));
            assert!(runtime.register_candidates(
                key.to_string(),
                candidate_context(&source),
                MindCandidates {
                    curiosity: Some("你为什么换工作？".to_string()),
                    ..MindCandidates::default()
                },
            ));
            let changed = agenda.activate(1.0, Utc::now()).expect("agenda update");
            AgendaStore::put(store.as_ref(), &changed, Some(agenda.version()))
                .await
                .expect("persist agenda update");
            runtime
                .observe_event(&WorldEvent::new(
                    Utc::now(),
                    EventScope::Conversation { conversation_id },
                    EventPriority::High,
                    WorldEventKind::MessageCollisionDetected(MessageCollisionDetectedEvent {
                        conversation_id,
                        outgoing_generation: 5,
                        conversation_version: 6,
                        fingerprint: 7,
                    }),
                ))
                .await
                .expect("observe collision");

            assert!(runtime.pin_revalidated_outgoing_fence(key).await.is_none());
            assert!(
                runtime
                    .pending_candidates
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .iter()
                    .all(|pending| pending.idempotency_key != key)
            );
            runtime.trigger_reflection(ReflectionTrigger::Idle).await;

            assert!(
                CuriosityStore::list_open(
                    store.as_ref(),
                    &[MindScope::Person { person_id }],
                    Utc::now(),
                    8,
                )
                .await
                .expect("curiosity query")
                .is_empty()
            );
            assert!(
                EpisodeStore::list_recent(
                    store.as_ref(),
                    &[scope, MindScope::Person { person_id }],
                    Utc::now() - Duration::days(1),
                    8,
                )
                .await
                .expect("episode query")
                .is_empty()
            );
        });
    }

    #[test]
    fn reflection_is_low_frequency_and_uses_no_model_boundary() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, _) = test_runtime();
            let event = direct_message(
                yunxi_core::PersonId::new(),
                ConversationId::new(),
                "请帮我认真记住这件重要的事",
            );
            runtime
                .observe_event(&event)
                .await
                .expect("observe message");
            runtime.trigger_reflection(ReflectionTrigger::Idle).await;
            let first = runtime.metrics();
            assert!(first.reflections > 0);
            assert_eq!(first.reflection_failures, 0);

            runtime.trigger_reflection(ReflectionTrigger::Idle).await;
            let second = runtime.metrics();
            assert_eq!(second.reflections, first.reflections);
            assert_eq!(second.reflection_failures, 0);
        });
    }

    /// **自我看法真的落地了**——这是第 7 项"接上了"的证明。
    ///
    /// 此前 `SelfBelief` 整条是断的：类型、校验、快照读侧全在，**没有生产者**，
    /// 于是"她觉得自己是什么样"从出厂到现在没变过。现在效能读数会折成观察、
    /// 与巩固合进**同一次**修订。
    ///
    /// 同时钉住版本账：`put` 要求版本正好是库里那个 + 1，所以巩固 + N 条观察
    /// 必须总共只抬一版。
    #[test]
    fn an_unfinished_task_run_becomes_a_self_belief_in_one_version_bump() {
        let now = chrono::Utc::now();
        let seed = yunxi_core::SelfModel::seed_yunxi(now);
        let before = seed.beliefs().len();

        let advanced = advance_self_model(
            &seed,
            SelfEfficacyEvidence {
                unfinished_tasks: 5,
                stuck_tasks: 0,
            },
            &yunxi_core::CalibrationLedger::new(yunxi_core::CalibrationTuning::default()),
            now,
            1.0,
        )
        .expect("advanced");

        assert_eq!(
            advanced.beliefs().len(),
            before + 1,
            "没做完的任务够多了，她该对自己形成一条看法"
        );
        assert_eq!(
            advanced.version(),
            seed.version() + 1,
            "巩固与观察必须合进同一次修订，否则 put 会被拒成 VersionConflict"
        );

        // 不到门槛时不该凭空多出一条。
        let quiet = advance_self_model(
            &seed,
            SelfEfficacyEvidence {
                unfinished_tasks: 1,
                stuck_tasks: 0,
            },
            &yunxi_core::CalibrationLedger::new(yunxi_core::CalibrationTuning::default()),
            now,
            1.0,
        )
        .expect("advanced");
        assert_eq!(
            quiet.beliefs().len(),
            before,
            "一次没做完不该让她给自己下结论"
        );
    }

    /// **标定那一路真的进了自我看法**——不是接了参数却不用。
    ///
    /// 这条补的是上一轮留下的一半：当时宿主没有账本，折叠器里那条分支在生产路径上
    /// 是空的，而"**反证据压得回去**"这条要求恰恰由它承担（效能是累计计数，
    /// 只增不减，只能作反对证据）。
    #[test]
    fn a_low_calibration_reading_becomes_an_opposing_self_belief() {
        let now = chrono::Utc::now();
        let seed = yunxi_core::SelfModel::seed_yunxi(now);
        let scope = yunxi_core::CalibrationScope::domain("flux.image");
        let mut ledger =
            yunxi_core::CalibrationLedger::new(yunxi_core::CalibrationTuning::default());
        // 连续没兑现 ⇒ 这个作用域的实测命中率被压到门槛以下。
        for _ in 0..12 {
            let outcome = yunxi_core::CalibrationOutcome::from_status(
                yunxi_core::ExpectationStatus::Violated,
                1.0,
            )
            .expect("violated 折得出读数");
            ledger
                .observe(scope.clone(), outcome, now)
                .expect("observed");
        }

        // 效能那一路是安静的（计数为 0），所以下面落地的那条只可能来自标定。
        let advanced = advance_self_model(
            &seed,
            SelfEfficacyEvidence {
                unfinished_tasks: 0,
                stuck_tasks: 0,
            },
            &ledger,
            now,
            1.0,
        )
        .expect("advanced");

        assert_eq!(
            advanced.beliefs().len(),
            1,
            "命中率读数该变成一条自我看法：{:?}",
            advanced.beliefs()
        );
        assert_eq!(
            advanced.beliefs()[0].statement(),
            "我在「flux.image」上判断得准",
            "陈述必须与作用域绑定，且逐字稳定"
        );
        assert!(
            advanced.beliefs()[0].value() < 0.5,
            "读数差 ⇒ 这条看法该往否定那头走：{}",
            advanced.beliefs()[0].value()
        );

        // 空账本 ⇒ 什么都不该产出。这是配对的一半：证明上面那条确实来自账本。
        let quiet = advance_self_model(
            &seed,
            SelfEfficacyEvidence {
                unfinished_tasks: 0,
                stuck_tasks: 0,
            },
            &yunxi_core::CalibrationLedger::new(yunxi_core::CalibrationTuning::default()),
            now,
            1.0,
        )
        .expect("advanced");
        assert!(
            quiet.beliefs().is_empty(),
            "没有读数就不该凭空形成自我看法：{:?}",
            quiet.beliefs()
        );
    }

    /// **变异对照**：把 `classify_duplicate_answer` 的 `None => Unavailable`
    /// 改成 `None => Different` ⇒ 第一条断言红。
    ///
    /// 这条用例盯的是「问不出来」与「模型说 different」必须分得开。两者都会新增一条
    /// 立场（那是刻意的策略：宁可多留一条，也不要把她的两条立场抹平成一条），
    /// 但前者是故障、后者是判断——压成一档之后，事后读日志再也答不出
    /// 「她真的又形成了一条」还是「查重那次没问成」。
    #[test]
    fn an_unanswered_duplicate_check_is_not_the_same_as_a_different_verdict() {
        assert_eq!(
            classify_duplicate_answer(None),
            StanceDuplicateVerdict::Unavailable,
            "没拿到回答 = 问不出来，不能伪装成模型的判断"
        );
        assert_eq!(
            classify_duplicate_answer(Some("different")),
            StanceDuplicateVerdict::Different
        );
        // 大小写与前后空白不算差异（模型偶尔会带一点包装）。
        assert_eq!(
            classify_duplicate_answer(Some("  Same\n")),
            StanceDuplicateVerdict::Same
        );
        // 答了个别的东西：按「不是同一个看法」处理，但它属于**拿到了回答**那一档。
        assert_eq!(
            classify_duplicate_answer(Some("不知道")),
            StanceDuplicateVerdict::Different,
            "答非所问仍是「拿到了回答」，与超时/不可用不是一回事"
        );
    }

    /// **变异对照**：去掉 `trigger_reflection` 里 `Ok(None)` 那一支的
    /// `record_reflection_attempt` ⇒ 这条红（第一段断言）。
    ///
    /// 这一格此前是空的，而且空得很贵。真机三天（2026-09-22~24）的读数：
    /// 反思真的跑完 **43** 次，判定"不值得"被跳过 **1,576** 次（37 : 1），
    /// 而每一次"跳过"之前都先发出了一记未了结判定的模型调用——同期
    /// `purpose=reflection_unresolved` 的网关调用 **686** 次，占全部调用的 31%。
    #[test]
    fn a_skipped_reflection_still_rests_for_the_interval() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, _store) = test_runtime();
            let scope = MindScope::Global;
            let now = Utc::now();
            assert!(
                runtime.reflection_due(scope, now),
                "第一次当然到期：表里还没有这个作用域"
            );

            // 空运行时里全局作用域没有可反思的输入 ⇒ 走 `Ok(None)` 那一支。
            runtime.trigger_reflection(ReflectionTrigger::Idle).await;

            assert!(
                !runtime.reflection_due(scope, now),
                "评估过一轮（结论是「不值得」）之后必须进入间隔——\
                 否则下一拍又评估一次，而每次评估都会先发一记模型调用"
            );

            // 多给一分钟再判：`trigger_reflection` 记的是它自己那一刻的 `Utc::now()`，
            // 比这里的 `now` 晚一点点，卡在整点上判会得到"还差几百微秒"。
            let interval = runtime.config.reflection_min_interval_minutes();
            assert!(
                runtime.reflection_due(scope, now + Duration::minutes(interval as i64 + 1)),
                "间隔到了要重新到期——节流不能变成永久关闭"
            );
        });
    }

    /// **没有成功反思的那一次也要记账**：进了队列就算"看过"。
    ///
    /// 这一格此前空着，而且空得贵：真机三天里反思跑完 43 次、**失败 53 次**，
    /// 每一次失败都不写 `last_reflections` ⇒ `reflection_due` 下一拍（5 分钟后）
    /// 还是真 ⇒ 同一个作用域原样重跑。产生那些失败的链（自我看法表溢出，
    /// 评审记录 §3.2 的 K）不会自己变好，所以那不是"重试"，
    /// 是每 5 分钟一次的确定性失败。
    ///
    /// 这条用例**刻意走"没反思成"那条路**：先取一份输入，再擦除把 mind 版本推进
    /// 一格，于是出队后 `process_reflection` 命中「版本过期，丢弃」的提前返回——
    /// 它返回 `Ok(())`，可什么都没反思。（第一版用例没做这一步，走的是成功路径：
    /// 把记账搬回成功分支末尾它照样绿，**证明不了失败也记账**——AGENTS §1.2 那个
    /// 假测试陷阱，当场被变异抓住。）
    ///
    /// 变异对照：把 `record_reflection_attempt` 从出队处搬回成功分支末尾 ⇒ 这条红。
    #[test]
    fn a_reflection_that_never_reflected_still_rests_the_scope() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let (runtime, store) = test_runtime();
            let person_id = yunxi_core::PersonId::new();
            let conversation_id = ConversationId::new();
            let scope = MindScope::Person { person_id };
            let event = direct_message(person_id, conversation_id, "请认真记住这次很重要的变化");
            runtime.observe_event(&event).await.expect("observe event");
            let input = runtime
                .reflection_input(scope, ReflectionTrigger::HighSalienceEvent, Utc::now())
                .await
                .expect("reflection input")
                .expect("high-salience reflection");

            // 让这份输入过期：擦除把 mind 版本推进一格 ⇒ 出队后走提前返回。
            let guard = runtime
                .begin_erasure(Some(person_id), &[conversation_id])
                .await;
            MindDataErasure::erase_person(store.as_ref(), person_id)
                .await
                .expect("person erasure");
            MindDataErasure::erase_conversation(store.as_ref(), conversation_id)
                .await
                .expect("conversation erasure");
            guard.finish().await;

            assert!(
                runtime.reflection_due(scope, Utc::now()),
                "擦除会 retain 掉这个作用域，所以它又到期了"
            );
            runtime
                .reflection_queue
                .enqueue(input)
                .expect("入队应当成功");
            assert!(
                runtime.process_next_reflection().await,
                "队列里有东西就该处理"
            );

            assert!(
                !runtime.reflection_due(scope, Utc::now()),
                "出过队的作用域必须进入间隔——哪怕这一轮什么都没反思成。\
                 不记的话每一拍都重跑同一条确定性失败"
            );
        });
    }
}
