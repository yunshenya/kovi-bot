//! Autonomous conversation loop state.
//!
//! The Core runtime owns the actual planner turn. This module only tracks
//! which conversations recently had inbound activity and arbitrates when one
//! may receive an autonomous continuation or opening. Every fresh Core turn
//! decides whether there is another meaningful thing to say.

use crate::config::{ProactiveConfig, ServerConfig, TrafficConfig};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use yunxi_core::{
    AutonomyPolicy, ConversationId, ConversationKind, ConversationLifecycle,
    ConversationTurnDirective, Owner, PersonId, WakeRequest,
};

const MAX_TRACKED_CONVERSATIONS: usize = 512;
/// Minimum lease retained for compatibility with deployments that disable the
/// external model. With Strong enabled the effective lease is calculated from
/// the actual queue/request/retry budgets below.
const MIN_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(180);
/// A Strong autonomous turn may make one side-effect-free intent call and one
/// final generation call. Keep both inside one host claim so a slow upstream
/// cannot create a second concurrent claim for the same conversation.
const AUTONOMOUS_MODEL_PHASES: u32 = 2;
const IN_FLIGHT_LEASE_MARGIN: Duration = Duration::from_secs(30);
const TRANSIENT_FAILURE_RETRY_BACKOFF: Duration = Duration::from_secs(5);
const MAX_TRANSIENT_FAILURE_RETRIES: u8 = 6;
const MAX_PENDING_WAKE_REQUESTS: usize = 256;

/// Return the sum of the retry sleeps used by `model/utils.rs` for a single
/// gateway call. The gateway uses 350ms * 2^min(attempt, 4) after every
/// retryable attempt, so this intentionally mirrors that bounded schedule.
fn model_retry_backoff(retries: u8) -> Duration {
    let mut millis = 0_u64;
    for attempt in 0..u32::from(retries) {
        let exponent = attempt.min(4);
        let delay = 350_u64.saturating_mul(1_u64 << exponent);
        millis = millis.saturating_add(delay);
    }
    Duration::from_millis(millis)
}

/// Upper bound for one external model gateway invocation, excluding planner
/// bookkeeping. Queue acquisition happens once per invocation, while the
/// request timeout and retry sleeps apply to each configured attempt.
fn autonomous_model_phase_budget(
    server_config: &ServerConfig,
    traffic_config: &TrafficConfig,
) -> Duration {
    let attempts = u32::from(server_config.max_retries()).saturating_add(1);
    Duration::from_secs(traffic_config.model_queue_timeout_secs())
        .saturating_add(
            Duration::from_secs(server_config.request_timeout_secs()).saturating_mul(attempts),
        )
        .saturating_add(model_retry_backoff(server_config.max_retries()))
}

/// Compute the host-side lease from the same limits used by the model gateway.
/// A floor keeps crash recovery bounded in local/Intrinsic-only mode; the
/// margin covers planner, persistence, and action-arbiter bookkeeping after
/// the final HTTP response arrives.
fn autonomous_in_flight_timeout_for(
    server_config: &ServerConfig,
    traffic_config: &TrafficConfig,
) -> Duration {
    let phase = autonomous_model_phase_budget(server_config, traffic_config);
    let configured = phase
        .saturating_mul(AUTONOMOUS_MODEL_PHASES)
        .saturating_add(IN_FLIGHT_LEASE_MARGIN);
    configured.max(MIN_IN_FLIGHT_TIMEOUT)
}

fn autonomous_in_flight_timeout() -> Duration {
    let config = crate::config::get();
    autonomous_in_flight_timeout_for(config.server_config(), config.traffic())
}

/// 挂在 tick 事件上的**宿主侧读数**（`docs/proactive-into-expression-plan.md` §3 commit 1）。
///
/// 为什么由宿主打包：主动开口要读的那些事实——关系等级、记忆锚点、闲了多久、宿主
/// 自己的全局闸门——只有宿主知道，也不进 Core 的持久状态。判定在 Core 的回合里做，
/// 读数就得跟着事件走。
///
/// 三个字段与事件上的三个字段一一对应，各自 `Option`：**取不到读数不是错误**，
/// 它只意味着"这一轮没有可判的依据"（群聊 tick 没有单个人，正是这种情形）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AutonomousTickReadings {
    pub(crate) context: Option<yunxi_core::ProactiveContext>,
    pub(crate) candidate: Option<yunxi_core::ProactiveCandidate>,
    pub(crate) tuning: Option<yunxi_core::ProactiveTuning>,
    /// 到期承诺、未闭合线索或唤醒带来的正文。没有就留空。
    pub(crate) activity: Option<String>,
}

/// 把路由上下文与读数折成 tick 事件的载荷。
///
/// 抽成自由函数是为了能单测：**"读数真的挂上去了"这件事本身没有别的证据**——它是
/// 宿主到 Core 之间那根线，写漏一个字段的症状是"判定永远按没有读数走"，运行时不报
/// 任何错。
pub(crate) fn tick_event_payload(
    conversation_kind: ConversationKind,
    person_id: Option<PersonId>,
    claim_token: u64,
    readings: AutonomousTickReadings,
) -> yunxi_core::AutonomousConversationTickEvent {
    yunxi_core::AutonomousConversationTickEvent {
        conversation_kind: Some(conversation_kind),
        person_id,
        claim_token: Some(claim_token),
        context: readings.context,
        candidate: readings.candidate,
        tuning: readings.tuning,
        activity: readings.activity,
    }
}

#[derive(Debug, Clone)]
struct ConversationActivity {
    lifecycle: ConversationLifecycle,
    in_flight_since: Option<Instant>,
    in_flight_token: Option<u64>,
    retry_after: Option<Instant>,
    retry_attempts: u8,
    suspended: bool,
}

#[derive(Debug, Clone)]
struct PendingWake {
    request: WakeRequest,
    retry_after: Instant,
}

/// Immutable routing context captured at the same time as an autonomous
/// lifecycle claim. The context travels with the tick so Core can still
/// resolve a direct recipient after its bounded working-state snapshot has
/// evicted the original inbound event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutonomousConversationClaim {
    pub(crate) conversation_id: ConversationId,
    pub(crate) conversation_kind: ConversationKind,
    pub(crate) person_id: Option<PersonId>,
    pub(crate) token: u64,
}

#[derive(Debug, Default)]
struct Registry {
    entries: HashMap<ConversationId, ConversationActivity>,
    order: VecDeque<ConversationId>,
    pending_wakes: HashMap<String, PendingWake>,
    wake_order: VecDeque<String>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));
static NEXT_CLAIM_TOKEN: AtomicU64 = AtomicU64::new(1);

fn next_claim_token() -> u64 {
    loop {
        let current = NEXT_CLAIM_TOKEN.load(Ordering::Relaxed);
        let next = current.checked_add(1).unwrap_or(1);
        if NEXT_CLAIM_TOKEN
            .compare_exchange(current, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return current.max(1);
        }
    }
}

/// Serializes every test that touches the process-global scheduler registry.
///
/// `REGISTRY` is global, so the scheduler's own tests and the end-to-end
/// (`wake_e2e`) tests must share one lock. Two unshared locks would let both
/// suites mutate the same registry concurrently, which shows up as rare,
/// order-dependent failures rather than as an obvious error.
#[cfg(test)]
pub(crate) static REGISTRY_TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Test-only: wipe the scheduler registry between cases. It is process-global
/// state, so a case that leaves entries behind changes what later cases claim.
#[cfg(test)]
pub(crate) fn clear_registry() {
    let mut registry = REGISTRY.lock().expect("registry lock");
    registry.entries.clear();
    registry.order.clear();
    registry.pending_wakes.clear();
    registry.wake_order.clear();
}

/// Test-only: drop the bounded retry backoff of one conversation so the next
/// scheduler pass can claim it again. Production waits the backoff out; a test
/// cannot advance `Instant`, so it makes the scheduled retry due instead.
#[cfg(test)]
pub(crate) fn make_retry_due_for_test(conversation_id: ConversationId) {
    if let Ok(mut registry) = REGISTRY.lock()
        && let Some(entry) = registry.entries.get_mut(&conversation_id)
    {
        entry.retry_after = None;
    }
}

fn cancel_pending_wakes(registry: &mut Registry, owners: &[Owner]) {
    registry
        .pending_wakes
        .retain(|_, pending| !owners.contains(&pending.request.owner));
    registry
        .wake_order
        .retain(|dedupe_key| registry.pending_wakes.contains_key(dedupe_key));
}

/// Accept a Core wake signal into the host scheduler. The Core request stays
/// claimed until the scheduler admits a tick, so this queue is the host-owned
/// retry boundary for routing, budget, and transport failures.
pub(crate) fn enqueue_wake_request(request: WakeRequest) -> bool {
    let now = Utc::now();
    if request.owner.is_global() || request.is_expired_at(now) {
        return false;
    }
    let Ok(mut registry) = REGISTRY.lock() else {
        return false;
    };
    if registry.pending_wakes.contains_key(&request.dedupe_key) {
        return false;
    }
    if registry.pending_wakes.len() >= MAX_PENDING_WAKE_REQUESTS {
        return false;
    }
    let dedupe_key = request.dedupe_key.clone();
    registry.pending_wakes.insert(
        dedupe_key.clone(),
        PendingWake {
            request,
            retry_after: Instant::now(),
        },
    );
    registry.wake_order.push_back(dedupe_key);
    true
}

pub(crate) fn take_due_wake_requests(now: DateTime<Utc>, limit: usize) -> Vec<WakeRequest> {
    let Ok(mut registry) = REGISTRY.lock() else {
        return Vec::new();
    };
    let mut due = Vec::new();
    let rounds = registry.wake_order.len();
    for _ in 0..rounds {
        let Some(dedupe_key) = registry.wake_order.pop_front() else {
            break;
        };
        let Some(pending) = registry.pending_wakes.get(&dedupe_key) else {
            continue;
        };
        if pending.request.is_expired_at(now) {
            registry.pending_wakes.remove(&dedupe_key);
            continue;
        }
        if pending.retry_after > Instant::now() || due.len() >= limit {
            registry.wake_order.push_back(dedupe_key);
            continue;
        }
        let Some(pending) = registry.pending_wakes.remove(&dedupe_key) else {
            continue;
        };
        due.push(pending.request);
    }
    due
}

/// Reinsert a failed wake with the same bounded backoff used by normal
/// autonomous claims. A thought wake is an internal intention, so a transient
/// routing/readings failure must not erase it after an arbitrary attempt count:
/// retry until its explicit one-hour `expires_at`, then drop it. The backoff is
/// capped, so this is bounded in time and cannot become a hot loop.
pub(crate) fn retry_wake_request(mut request: WakeRequest) -> bool {
    let now = Utc::now();
    request.attempts = request.attempts.saturating_add(1);
    if request.is_expired_at(now) {
        return false;
    }
    let exponent = u32::from(request.attempts.saturating_sub(1)).min(6);
    let multiplier = 1_u64 << exponent;
    let seconds = TRANSIENT_FAILURE_RETRY_BACKOFF
        .as_secs()
        .saturating_mul(multiplier)
        .min(300);
    let Ok(mut registry) = REGISTRY.lock() else {
        return false;
    };
    if registry.pending_wakes.contains_key(&request.dedupe_key)
        || registry.pending_wakes.len() >= MAX_PENDING_WAKE_REQUESTS
    {
        return false;
    }
    let dedupe_key = request.dedupe_key.clone();
    registry.pending_wakes.insert(
        dedupe_key.clone(),
        PendingWake {
            request,
            retry_after: Instant::now() + Duration::from_secs(seconds),
        },
    );
    registry.wake_order.push_back(dedupe_key);
    true
}

fn recover_stale_claims(registry: &mut Registry, in_flight_timeout: Duration) {
    let stale = registry
        .order
        .iter()
        .copied()
        .filter(|conversation_id| {
            registry
                .entries
                .get(conversation_id)
                .and_then(|entry| entry.in_flight_since)
                .is_some_and(|started| started.elapsed() >= in_flight_timeout)
        })
        .collect::<Vec<_>>();
    for conversation_id in stale {
        let Some(entry) = registry.entries.get_mut(&conversation_id) else {
            continue;
        };
        entry.in_flight_since = None;
        entry.in_flight_token = None;
        let _ = entry.lifecycle.release_autonomous_claim();
        schedule_retry(entry);
    }
}

/// Record a high-value inbound turn. Ordinary ambient group observations are
/// deliberately excluded by the caller so they cannot activate autonomous
/// speaking for every busy group.
#[allow(dead_code)]
pub(crate) fn observe_inbound(
    conversation_id: ConversationId,
    kind: ConversationKind,
    occurred_at: DateTime<Utc>,
    eligible: bool,
) {
    observe_inbound_with_person(conversation_id, kind, occurred_at, eligible, None);
}

/// Record an inbound turn together with its stable Core person identity. The
/// identity is optional at the generic boundary so hosts that cannot resolve a
/// sender yet can still participate in the same lifecycle scheduler.
pub(crate) fn observe_inbound_from_person(
    conversation_id: ConversationId,
    kind: ConversationKind,
    occurred_at: DateTime<Utc>,
    eligible: bool,
    person_id: PersonId,
) {
    observe_inbound_with_person(
        conversation_id,
        kind,
        occurred_at,
        eligible,
        Some(person_id),
    );
}

fn observe_inbound_with_person(
    conversation_id: ConversationId,
    kind: ConversationKind,
    occurred_at: DateTime<Utc>,
    eligible: bool,
    person_id: Option<PersonId>,
) {
    let Ok(mut registry) = REGISTRY.lock() else {
        return;
    };
    let mut owners = vec![Owner::Conversation(conversation_id)];
    if let Some(person_id) = person_id {
        owners.push(Owner::Person(person_id));
    }
    cancel_pending_wakes(&mut registry, &owners);
    if !eligible {
        return;
    }
    touch(&mut registry.order, conversation_id);
    if !registry.entries.contains_key(&conversation_id)
        && registry.entries.len() >= MAX_TRACKED_CONVERSATIONS
        && let Some(evicted) = registry.order.pop_front()
    {
        registry.entries.remove(&evicted);
    }
    let entry = registry
        .entries
        .entry(conversation_id)
        .or_insert_with(|| ConversationActivity {
            lifecycle: ConversationLifecycle::new(conversation_id, kind)
                .expect("default autonomy lifecycle policy must be valid"),
            in_flight_since: None,
            in_flight_token: None,
            retry_after: None,
            retry_attempts: 0,
            suspended: false,
        });
    let observed = match person_id {
        Some(person_id) => entry
            .lifecycle
            .observe_inbound(kind, person_id, occurred_at),
        None => entry.lifecycle.observe_inbound_activity(kind, occurred_at),
    };
    if observed.is_err() {
        return;
    }
    // A new user turn resets the autonomous lifecycle and invalidates any
    // stale heartbeat claim that was waiting behind the incoming message.
    entry.in_flight_since = None;
    entry.in_flight_token = None;
    entry.retry_after = None;
    entry.retry_attempts = 0;
    entry.suspended = false;
}

/// Record ambient group activity and seed a dormant autonomous conversation.
/// A new group message means the old continuation may no longer be relevant,
/// so any pending claim is cancelled before the next scheduler pass. The
/// lifecycle is only made eligible after its idle window; it never replies to
/// every observed message.
pub(crate) fn observe_group_activity(conversation_id: ConversationId, occurred_at: DateTime<Utc>) {
    let Ok(mut registry) = REGISTRY.lock() else {
        return;
    };
    cancel_pending_wakes(&mut registry, &[Owner::Conversation(conversation_id)]);
    touch(&mut registry.order, conversation_id);
    if !registry.entries.contains_key(&conversation_id)
        && registry.entries.len() >= MAX_TRACKED_CONVERSATIONS
        && let Some(evicted) = registry.order.pop_front()
    {
        registry.entries.remove(&evicted);
    }
    let entry = registry
        .entries
        .entry(conversation_id)
        .or_insert_with(|| ConversationActivity {
            lifecycle: ConversationLifecycle::new(conversation_id, ConversationKind::Group)
                .expect("default autonomy lifecycle policy must be valid"),
            in_flight_since: None,
            in_flight_token: None,
            retry_after: None,
            retry_attempts: 0,
            suspended: false,
        });
    if entry.lifecycle.kind() != ConversationKind::Group {
        return;
    }
    if entry.lifecycle.observe_ambient_group(occurred_at).is_err() {
        return;
    }
    entry.in_flight_since = None;
    entry.in_flight_token = None;
    entry.retry_after = None;
    entry.retry_attempts = 0;
    entry.suspended = false;
}

/// Record a normal reply and its model-selected conversation directive.
///
/// The model's directive is respected in every conversation. Previously a
/// delivered direct-chat reply was forced to `Continue`, so a private chat
/// kept generating follow-up turns (自问自答/自言自语) until the `max_turns`
/// ceiling. Now a `wait`/`end`/missing directive pauses the conversation until
/// the human speaks again; only an explicit `continue` schedules another turn.
pub(crate) fn record_outbound_with_directive(
    conversation_id: ConversationId,
    occurred_at: DateTime<Utc>,
    directive: Option<ConversationTurnDirective>,
    config: Option<&ProactiveConfig>,
) -> Option<ConversationTurnDirective> {
    let Ok(mut registry) = REGISTRY.lock() else {
        return None;
    };
    let entry = registry.entries.get_mut(&conversation_id)?;
    let policy = config.map(autonomy_policy).unwrap_or_default();
    let effective_directive = directive;
    entry
        .lifecycle
        .record_outbound(occurred_at, effective_directive, policy)
        .ok()?;
    entry.retry_after = None;
    entry.retry_attempts = 0;
    entry.suspended = false;
    touch(&mut registry.order, conversation_id);
    effective_directive
}

/// Claim at most one eligible autonomous turn per call and return the stable
/// routing context captured with that claim. The scheduler calls this
/// frequently, but the registry itself remains the single concurrency
/// boundary when multiple background tasks wake together.
/// **为什么没有可聊的会话**——给自主循环的日志用。
///
/// # 为什么需要它
///
/// 2026-09-20 查出来：这条循环**每 3 秒跑一次、闲置 30~45 秒就算"该说了"、
/// 开了好几个小时，一次都没触发**，而**日志里一条痕迹都没有**
/// （`claim_due_with_context` 返回 `None` 时是静默 `return`）。
/// 于是"它到底跑没跑、卡在哪一步"只能靠读代码猜。
///
/// 返回的是**状态**（登记了几个会话、各卡在哪个条件上），调用方只在
/// **它变化时**才打日志——3 秒一次循环，每次都打就是每小时 1200 行，
/// 那种日志等于没有。
pub(crate) fn registry_state_summary(config: &ProactiveConfig, now: DateTime<Utc>) -> String {
    if !config.autonomous_conversation_enabled() {
        return "自主会话：**配置关闭**".to_owned();
    }
    let Ok(registry) = REGISTRY.lock() else {
        return "自主会话：登记表拿不到锁".to_owned();
    };
    let policy = autonomy_policy(config);
    let total = registry.entries.len();
    let (mut in_flight, mut backing_off, mut suspended, mut not_due, mut due) = (0, 0, 0, 0, 0);
    for entry in registry.entries.values() {
        if entry.in_flight_since.is_some() {
            in_flight += 1;
        } else if entry.retry_after.is_some_and(|at| Instant::now() < at) {
            backing_off += 1;
        } else if entry.suspended {
            suspended += 1;
        } else if entry.lifecycle.autonomous_due(now, policy).is_ok_and(|d| d) {
            due += 1;
        } else {
            not_due += 1;
        }
    }
    format!(
        "自主会话：登记 {total} 个会话；到期 {due}、未到期 {not_due}、在飞 {in_flight}、\
         退避 {backing_off}、挂起 {suspended}"
    )
}

pub(crate) fn claim_due_with_context(
    config: &ProactiveConfig,
    now: DateTime<Utc>,
) -> Option<AutonomousConversationClaim> {
    if !config.autonomous_conversation_enabled() {
        return None;
    }
    // Compute this before taking the registry lock. Configuration access and
    // registry mutation are independent locks; keeping their order stable
    // avoids a lock inversion with config reload paths.
    let in_flight_timeout = autonomous_in_flight_timeout();
    let Ok(mut registry) = REGISTRY.lock() else {
        return None;
    };
    let policy = autonomy_policy(config);
    recover_stale_claims(&mut registry, in_flight_timeout);
    let candidate = registry.order.iter().copied().find(|conversation_id| {
        let Some(entry) = registry.entries.get(conversation_id) else {
            return false;
        };
        if entry
            .in_flight_since
            .is_some_and(|started| started.elapsed() < in_flight_timeout)
        {
            return false;
        }
        if entry
            .retry_after
            .is_some_and(|retry_after| Instant::now() < retry_after)
        {
            return false;
        }
        if entry.suspended {
            return false;
        }
        if crate::quiet_commitment::conversation_is_quiet(*conversation_id)
            || entry
                .lifecycle
                .active_people()
                .any(crate::quiet_commitment::person_id_is_quiet)
        {
            return false;
        }
        entry
            .lifecycle
            .autonomous_due(now, policy)
            .is_ok_and(|due| due)
    })?;
    let (conversation_kind, person_id, token) = {
        let entry = registry.entries.get_mut(&candidate)?;
        if entry.lifecycle.claim_autonomous(now, policy).ok() != Some(true) {
            return None;
        }
        entry.in_flight_since = Some(Instant::now());
        let token = next_claim_token();
        entry.in_flight_token = Some(token);
        entry.retry_after = None;
        let conversation_kind = entry.lifecycle.kind();
        let person_id = (conversation_kind == ConversationKind::Direct)
            .then(|| entry.lifecycle.active_people().last())
            .flatten();
        (conversation_kind, person_id, token)
    };
    // Move the claimed conversation to the back before returning. A session
    // that keeps selecting Continue must not monopolize the scheduler and
    // starve other due conversations.
    touch(&mut registry.order, candidate);
    Some(AutonomousConversationClaim {
        conversation_id: candidate,
        conversation_kind,
        person_id,
        token,
    })
}

/// Compatibility wrapper for callers that only need the conversation ID.
#[allow(dead_code)]
pub(crate) fn claim_due(config: &ProactiveConfig, now: DateTime<Utc>) -> Option<ConversationId> {
    claim_due_with_context(config, now).map(|claim| claim.conversation_id)
}

/// Claim one Core-originated wake. Unlike an ordinary continuation this does
/// not require a prior outbound `Continue` directive or an idle deadline, but
/// it still claims a real host conversation and preserves the lifecycle cap.
pub(crate) fn claim_wake_with_context(
    owner: Owner,
    config: &ProactiveConfig,
    now: DateTime<Utc>,
) -> Option<AutonomousConversationClaim> {
    if !config.autonomous_conversation_enabled() || owner.is_global() {
        return None;
    }
    let in_flight_timeout = autonomous_in_flight_timeout();
    let Ok(mut registry) = REGISTRY.lock() else {
        return None;
    };
    recover_stale_claims(&mut registry, in_flight_timeout);
    let candidate = match owner {
        Owner::Conversation(conversation_id) => Some(conversation_id),
        Owner::Person(person_id) => registry
            .order
            .iter()
            .rev()
            .copied()
            .find(|conversation_id| {
                registry.entries.get(conversation_id).is_some_and(|entry| {
                    entry.lifecycle.kind() == ConversationKind::Direct
                        && entry
                            .lifecycle
                            .active_people()
                            .any(|person| person == person_id)
                })
            }),
        Owner::Global => None,
    }?;
    let entry = registry.entries.get_mut(&candidate)?;
    if entry
        .in_flight_since
        .is_some_and(|started| started.elapsed() < in_flight_timeout)
        || entry
            .retry_after
            .is_some_and(|retry_after| Instant::now() < retry_after)
        || entry.suspended
    {
        return None;
    }
    let policy = autonomy_policy(config);
    if entry.lifecycle.claim_autonomous_for_wake(now, policy).ok() != Some(true) {
        return None;
    }
    entry.in_flight_since = Some(Instant::now());
    let token = next_claim_token();
    entry.in_flight_token = Some(token);
    entry.retry_after = None;
    let conversation_kind = entry.lifecycle.kind();
    let person_id = match owner {
        Owner::Person(person_id) => Some(person_id),
        Owner::Conversation(_) => (conversation_kind == ConversationKind::Direct)
            .then(|| entry.lifecycle.active_people().last())
            .flatten(),
        Owner::Global => None,
    };
    let claim = AutonomousConversationClaim {
        conversation_id: candidate,
        conversation_kind,
        person_id,
        token,
    };
    touch(&mut registry.order, candidate);
    Some(claim)
}

/// Release a claim when Core could not admit the event. A short retry is safe
/// because the next scheduler pass still applies the same idle/cooldown gates.
pub(crate) fn release_claim(conversation_id: ConversationId) {
    if let Ok(mut registry) = REGISTRY.lock()
        && let Some(entry) = registry.entries.get_mut(&conversation_id)
    {
        entry.in_flight_since = None;
        entry.in_flight_token = None;
        let _ = entry.lifecycle.release_autonomous_claim();
    }
}

/// Release a claim only when the caller still owns its token. A late result
/// from an older tick must never release a newer claim created after an
/// intervening inbound message.
pub(crate) fn release_claim_token(conversation_id: ConversationId, token: u64) {
    if let Ok(mut registry) = REGISTRY.lock()
        && let Some(entry) = registry.entries.get_mut(&conversation_id)
        && entry.in_flight_token == Some(token)
    {
        entry.in_flight_since = None;
        entry.in_flight_token = None;
        let _ = entry.lifecycle.release_autonomous_claim();
    }
}

/// Returns whether a queued/active tick still owns the current host claim.
/// This is used as a cancellation guard while Core is waiting on a model so a
/// newer inbound turn can invalidate the old tick before it reaches delivery.
pub(crate) fn cancel_pending_continuation(conversation_id: ConversationId) {
    if let Ok(mut registry) = REGISTRY.lock()
        && let Some(entry) = registry.entries.get_mut(&conversation_id)
    {
        let _ = entry.lifecycle.cancel_pending_continuation();
    }
}

pub(crate) fn claim_is_current(conversation_id: ConversationId, token: u64) -> bool {
    REGISTRY
        .lock()
        .ok()
        .and_then(|registry| {
            registry
                .entries
                .get(&conversation_id)
                .map(|entry| entry.in_flight_token == Some(token))
        })
        .unwrap_or(false)
}

/// Release a claim after a transient Core/model/transport failure. Unlike a
/// plain release, this adds a bounded retry backoff so a failing upstream
/// cannot turn the scheduler's frequent heartbeat into a hot loop.
pub(crate) fn retry_claim(conversation_id: ConversationId) {
    if let Ok(mut registry) = REGISTRY.lock()
        && let Some(entry) = registry.entries.get_mut(&conversation_id)
        && entry.in_flight_since.take().is_some()
    {
        entry.in_flight_token = None;
        let _ = entry.lifecycle.release_autonomous_claim();
        schedule_retry(entry);
    }
}

/// Token-checked variant used by the production runtime.
pub(crate) fn retry_claim_token(conversation_id: ConversationId, token: u64) {
    if let Ok(mut registry) = REGISTRY.lock()
        && let Some(entry) = registry.entries.get_mut(&conversation_id)
        && entry.in_flight_token == Some(token)
    {
        entry.in_flight_since = None;
        entry.in_flight_token = None;
        let _ = entry.lifecycle.release_autonomous_claim();
        schedule_retry(entry);
    }
}

/// Finish a claimed autonomous turn. A Continue decision schedules another
/// independent Core turn; Wait/End leaves the conversation dormant.
pub(crate) fn finish_claim(
    conversation_id: ConversationId,
    occurred_at: DateTime<Utc>,
    delivered: bool,
    directive: ConversationTurnDirective,
    config: &ProactiveConfig,
) {
    if let Ok(mut registry) = REGISTRY.lock()
        && let Some(entry) = registry.entries.get_mut(&conversation_id)
        && entry.in_flight_since.take().is_some()
    {
        entry.in_flight_token = None;
        entry.retry_after = None;
        entry.retry_attempts = 0;
        entry.suspended = false;
        let _ = entry.lifecycle.finish_autonomous_claim(
            occurred_at,
            delivered,
            directive,
            autonomy_policy(config),
        );
    }
}

/// Token-checked variant used by the production runtime.
pub(crate) fn finish_claim_token(
    conversation_id: ConversationId,
    token: u64,
    occurred_at: DateTime<Utc>,
    delivered: bool,
    directive: ConversationTurnDirective,
    config: &ProactiveConfig,
) {
    if let Ok(mut registry) = REGISTRY.lock()
        && let Some(entry) = registry.entries.get_mut(&conversation_id)
        && entry.in_flight_token == Some(token)
    {
        entry.in_flight_since = None;
        entry.in_flight_token = None;
        entry.retry_after = None;
        entry.retry_attempts = 0;
        entry.suspended = false;
        let _ = entry.lifecycle.finish_autonomous_claim(
            occurred_at,
            delivered,
            directive,
            autonomy_policy(config),
        );
    }
}

fn autonomy_policy(config: &ProactiveConfig) -> AutonomyPolicy {
    // 群里「刚说完还想补一句」等的是接续档，不是未点名的防刷屏间隔。
    // 接续档保持正数时，第二拍不会插进这段短停顿；把它抬到 reply_gap_secs
    // 会让补句和「过两分钟随便插一句」用同一只表。
    let continuation_gap = crate::config::get()
        .group_interjection()
        .effective_continuation_reply_gap_secs();
    AutonomyPolicy {
        direct_idle: chrono::Duration::seconds(
            config.autonomous_conversation_idle_secs().max(1) as i64
        ),
        group_idle: chrono::Duration::seconds(
            config.autonomous_conversation_group_idle_secs().max(1) as i64,
        ),
        direct_cooldown: chrono::Duration::seconds(
            config.autonomous_conversation_cooldown_secs().max(1) as i64,
        ),
        group_cooldown: chrono::Duration::seconds(
            config
                .autonomous_conversation_group_cooldown_secs()
                .max(continuation_gap)
                .max(1) as i64,
        ),
        max_autonomous_turns: config.autonomous_conversation_max_turns().max(1),
        group_max_autonomous_turns: u64::from(config.autonomous_conversation_group_max_turns()),
    }
}

fn schedule_retry(entry: &mut ConversationActivity) {
    entry.retry_attempts = entry.retry_attempts.saturating_add(1);
    if entry.retry_attempts >= MAX_TRANSIENT_FAILURE_RETRIES {
        // A broken upstream must not keep consuming the runtime forever. A
        // fresh inbound turn clears this suspension and starts a new session.
        entry.suspended = true;
        entry.retry_after = None;
        return;
    }
    let exponent = u32::from(entry.retry_attempts.saturating_sub(1)).min(6);
    let multiplier = 1_u64 << exponent;
    let seconds = TRANSIENT_FAILURE_RETRY_BACKOFF
        .as_secs()
        .saturating_mul(multiplier)
        .min(300);
    entry.retry_after = Some(Instant::now() + Duration::from_secs(seconds));
}

pub(crate) fn forget(conversation_ids: &[ConversationId]) {
    if let Ok(mut registry) = REGISTRY.lock() {
        for conversation_id in conversation_ids {
            registry.entries.remove(conversation_id);
        }
        registry
            .order
            .retain(|conversation_id| !conversation_ids.contains(conversation_id));
        let owners = conversation_ids
            .iter()
            .copied()
            .map(Owner::Conversation)
            .collect::<Vec<_>>();
        cancel_pending_wakes(&mut registry, &owners);
    }
}

pub(crate) fn forget_person(person_id: PersonId) {
    if let Ok(mut registry) = REGISTRY.lock() {
        cancel_pending_wakes(&mut registry, &[Owner::Person(person_id)]);
    }
}

fn touch(order: &mut VecDeque<ConversationId>, conversation_id: ConversationId) {
    order.retain(|candidate| *candidate != conversation_id);
    order.push_back(conversation_id);
}

#[cfg(test)]
mod tests {
    use super::{
        AutonomousTickReadings, MAX_TRANSIENT_FAILURE_RETRIES, REGISTRY,
        REGISTRY_TEST_LOCK as TEST_LOCK, autonomous_in_flight_timeout,
        autonomous_in_flight_timeout_for, autonomous_model_phase_budget, autonomy_policy,
        claim_due, claim_due_with_context, claim_is_current, claim_wake_with_context,
        clear_registry as clear, enqueue_wake_request, finish_claim, finish_claim_token,
        model_retry_backoff, observe_group_activity, observe_inbound, observe_inbound_from_person,
        record_outbound_with_directive, release_claim, release_claim_token, retry_claim,
        retry_claim_token, retry_wake_request, take_due_wake_requests,
    };
    use crate::config::ProactiveConfig;
    use chrono::{Duration, Utc};
    use std::time::{Duration as StdDuration, Instant};
    use yunxi_core::{
        ConversationId, ConversationKind, ConversationTurnDirective, Owner, PersonId,
        ProactiveCandidate, ProactiveContext, ProactiveTuning, WakeReason, WakeRequest,
    };

    /// 读数**真的挂在事件上**，而且挂的是各自那一个字段。
    ///
    /// 这是宿主到 Core 之间那根线，写漏或写串的症状都是安静的：判定按"没有读数"走，
    /// 运行时不报错、旧测试全绿。空读数则必须原样留空——旧宿主（载荷 `{}`）正是那样。
    #[test]
    fn tick_payload_carries_each_reading_and_keeps_empty_readings_empty() {
        let person_id = PersonId::new();
        let context = ProactiveContext::new(70, 12, 38)
            .expect("valid context")
            .with_global_suppression(true, false);
        let candidate =
            ProactiveCandidate::new(Some(person_id), 70, 60, 80, 20, 26).expect("valid candidate");
        let tuning = ProactiveTuning::default();

        let payload = super::tick_event_payload(
            ConversationKind::Direct,
            Some(person_id),
            42,
            AutonomousTickReadings {
                context: Some(context),
                candidate: Some(candidate),
                tuning: Some(tuning),
                activity: None,
            },
        );
        assert_eq!(payload.conversation_kind, Some(ConversationKind::Direct));
        assert_eq!(payload.person_id, Some(person_id));
        assert_eq!(payload.claim_token, Some(42));
        assert_eq!(payload.context, Some(context));
        assert_eq!(payload.candidate, Some(candidate));
        assert_eq!(payload.tuning, Some(tuning));
        assert_eq!(payload.activity, None);

        let empty = super::tick_event_payload(
            ConversationKind::Group,
            None,
            43,
            AutonomousTickReadings::default(),
        );
        assert_eq!(empty.context, None);
        assert_eq!(empty.candidate, None);
        assert_eq!(empty.tuning, None);
        assert_eq!(empty.person_id, None);
        assert_eq!(empty.activity, None);
        let with_clue = super::tick_event_payload(
            ConversationKind::Direct,
            Some(person_id),
            44,
            AutonomousTickReadings {
                activity: Some("回头把那张图找给你".to_owned()),
                ..AutonomousTickReadings::default()
            },
        );
        assert_eq!(
            with_clue.activity.as_deref(),
            Some("回头把那张图找给你"),
            "承诺或线索的正文要跟着 tick 进判定，而不是只留下动机名"
        );
    }

    #[test]
    fn lease_budget_covers_two_sequential_gateway_phases() {
        let server = crate::config::ServerConfig::default();
        let traffic = crate::config::TrafficConfig::default();
        let phase = autonomous_model_phase_budget(&server, &traffic);
        let lease = autonomous_in_flight_timeout_for(&server, &traffic);
        assert!(lease >= phase.saturating_mul(2));
        assert!(lease >= StdDuration::from_secs(180));
    }

    #[test]
    fn retry_backoff_matches_gateway_schedule() {
        assert_eq!(model_retry_backoff(0), StdDuration::ZERO);
        assert_eq!(model_retry_backoff(1), StdDuration::from_millis(350));
        assert_eq!(model_retry_backoff(2), StdDuration::from_millis(1_050));
        assert_eq!(model_retry_backoff(5), StdDuration::from_millis(10_850));
    }

    /// 群里补的第二拍等接续间隔，不等未点名的防刷屏间隔。
    /// 把 cooldown 再抬回 `reply_gap_secs` 时这条会变红。
    #[test]
    fn group_continuation_waits_out_the_continuation_gap_not_the_unsolicited_gap() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut installed = previous.clone();
        installed.set_group_interjection_for_test(|group| {
            group.set_reply_pacing_for_test(150, 15, 15, 10);
        });
        crate::config::install(installed).expect("应安装测试配置");

        let config = ProactiveConfig::default();
        let policy = autonomy_policy(&config);
        let group_cooldown = policy.group_cooldown.num_seconds();
        assert!(
            group_cooldown >= 15,
            "第二拍至少要等接续间隔，现在是 {group_cooldown}s"
        );
        assert!(
            group_cooldown < 150,
            "第二拍不该被未点名的 150 秒抬走，现在是 {group_cooldown}s"
        );

        crate::config::install(previous).expect("应还原配置");
    }

    fn wake_request(owner: Owner, key: &str, now: chrono::DateTime<Utc>) -> WakeRequest {
        WakeRequest {
            owner,
            reason: WakeReason::ThoughtPressure {
                source: yunxi_core::ThoughtSource::Prediction,
            },
            salience: 0.9,
            dedupe_key: key.to_owned(),
            created_at: now,
            expires_at: now + Duration::hours(1),
            attempts: 0,
            subject: None,
        }
    }

    #[test]
    fn autonomous_claim_requires_a_completed_inbound_reply() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        observe_inbound(
            id,
            ConversationKind::Direct,
            now - Duration::minutes(5),
            true,
        );
        let config = ProactiveConfig::default();
        assert!(claim_due(&config, now).is_none());
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(claim_due(&config, now), Some(id));
        finish_claim(id, now, true, ConversationTurnDirective::Wait, &config);
        assert!(claim_due(&config, now + Duration::seconds(30)).is_none());
        clear();
    }

    #[test]
    fn new_inbound_turn_resets_lifecycle_and_releases_claim() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        // 结构体默认的群续聊上限是 0。这条要先把续聊排上，再看新入站把它清掉。
        let config = ProactiveConfig::default().with_autonomous_conversation_group_max_turns(6);
        observe_inbound(
            id,
            ConversationKind::Group,
            now - Duration::minutes(4),
            true,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(claim_due(&config, now), Some(id));
        observe_inbound(id, ConversationKind::Group, now, true);
        finish_claim(id, now, true, ConversationTurnDirective::Continue, &config);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(claim_due(&config, now + Duration::minutes(4)), Some(id));
        clear();
    }

    #[test]
    fn end_directive_waits_for_a_new_inbound_turn() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(
            id,
            ConversationKind::Direct,
            now - Duration::minutes(2),
            true,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(2),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(claim_due(&config, now), Some(id));
        finish_claim(id, now, true, ConversationTurnDirective::End, &config);
        assert!(claim_due(&config, now + Duration::hours(2)).is_none());
        observe_inbound(id, ConversationKind::Direct, now + Duration::hours(2), true);
        record_outbound_with_directive(
            id,
            now + Duration::hours(2),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(
            claim_due(&config, now + Duration::hours(2) + Duration::minutes(2)),
            Some(id)
        );
        clear();
    }

    #[test]
    fn group_continuation_is_semantic_not_fixed_budgeted() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        // 连续三次 Continue 要看得见。默认上限 0 会把第一拍就截掉，这里放开到 6。
        let config = ProactiveConfig::default().with_autonomous_conversation_group_max_turns(6);
        observe_inbound(
            id,
            ConversationKind::Group,
            now - Duration::minutes(4),
            true,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(claim_due(&config, now), Some(id));
        finish_claim(id, now, true, ConversationTurnDirective::Continue, &config);
        let next = now + Duration::minutes(5);
        assert_eq!(claim_due(&config, next), Some(id));
        finish_claim(id, next, true, ConversationTurnDirective::Continue, &config);
        assert_eq!(claim_due(&config, next + Duration::minutes(5)), Some(id));
        clear();
    }

    #[test]
    fn ambient_group_activity_seeds_an_autonomous_opening() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_group_activity(id, now - Duration::minutes(5));

        assert_eq!(claim_due(&config, now), Some(id));
        finish_claim(id, now, false, ConversationTurnDirective::Wait, &config);
        assert!(claim_due(&config, now + Duration::minutes(5)).is_none());
        clear();
    }

    /// **生产的入站配对，按它真实的顺序走一遍。**
    ///
    /// `bridge.rs` 在一条群消息被 Core 接纳之后**连着**调两个函数：
    /// `observe_group_activity`（给这一波动静留痕）紧跟
    /// `observe_inbound_from_person(..., eligible: false)`（未点名的群消息不激活自主）。
    /// 上面那条用例只调了前者，所以"这一对合起来"从没被跑过。
    ///
    /// **这条能证什么、不能证什么（实测校准过，别照直觉写注释）：**
    ///
    /// - **能证**：生产那一对调用之后，这一波动静确实换来一次可认领的开口。
    ///   这是此前没有任何网盖住的一格。
    /// - **不能证**"顺序不能反"、也不能证"ineligible 分支的早退不能删"。两种变异
    ///   我都试过，这条用例**都照样绿**：`eligible: false` 时那个函数在
    ///   `cancel_pending_wakes` 之后就早退，根本不碰 lifecycle；而把早退删掉，
    ///   `observe_inbound_activity` 也只会把 `last_inbound_at` 取 max、并把
    ///   `ambient_opening_spent` 清成 false——对这条开口通道是中性到有利的。
    ///   所以下面不写"顺序反了会红"这种话：那是给自己留一条假网。
    #[test]
    fn the_real_group_ingest_pairing_still_seeds_an_opening() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let sender = PersonId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();

        // bridge.rs:5509 起的真实顺序。`eligible: false` 是生产对未点名群消息的取值。
        observe_group_activity(id, now - Duration::minutes(5));
        observe_inbound_from_person(
            id,
            ConversationKind::Group,
            now - Duration::minutes(5),
            false,
            sender,
        );

        assert_eq!(
            claim_due(&config, now),
            Some(id),
            "生产的那一对调用之后，这一波动静仍然该给她一次开口机会"
        );
        clear();
    }

    /// 结构体默认不在群里跟自己的回复再补一句。旁听开口不受这道上限影响，另有用例。
    #[test]
    fn default_group_follow_up_ceiling_does_not_schedule_another_turn() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        assert_eq!(config.autonomous_conversation_group_max_turns(), 0);
        observe_inbound(
            id,
            ConversationKind::Group,
            now - Duration::minutes(5),
            true,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert!(
            claim_due(&config, now).is_none(),
            "默认不在群里跟自己刚说完的那句再补一句"
        );
        clear();
    }

    /// **旁听动静作废掉"待续那一轮"；安静够久之后是新的一波，可以再换来一次开口。**
    ///
    /// 这条用例 2026-08-29 就有了，当时末尾断言的是"作废之后再也不会响"。2026-10-01
    /// 这轮给群聊加了"一波动静换来一次自主开口"（`e82b560e`），两者在这里相遇：
    /// 被作废的是**待续的续聊**，而安静够久之后重新可判的是**新一波的开口机会**——
    /// 是两件事。所以末尾那一格改成断言"新一波可以开口"，并把两件事分开写清楚，
    /// 而不是留一句"什么都不该响"。
    ///
    /// 作废本身用**同一时刻**的前后对比来钉：`claim_due(now)` 在旁听动静之前是
    /// `Some`（续聊的 `next_wake_at` 早到了），之后必须是 `None`。若把作废写坏，
    /// 那一刻它会重新变 `Some`——与安静窗口无关，所以这一格抓的正是作废本身。
    #[test]
    fn ambient_group_activity_cancels_a_pending_continuation() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        // 默认上限 0 不会把续聊排上。这里放开，才能先看见「到期」，再看见旁听把它作废。
        let config = ProactiveConfig::default().with_autonomous_conversation_group_max_turns(6);
        observe_inbound(
            id,
            ConversationKind::Group,
            now - Duration::minutes(5),
            true,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(claim_due(&config, now), Some(id), "续聊先到期");

        // 旁听动静到达：**待续的那一轮就此作废**（同一时刻的前后对比）。
        observe_group_activity(id, now);
        assert!(
            claim_due(&config, now).is_none(),
            "旁听动静必须作废掉待续的那一轮，否则她会照着一个已经翻篇的话题继续"
        );

        finish_claim(id, now, true, ConversationTurnDirective::Continue, &config);

        // 安静够久之后是新的一波：可以换来**一次**自主开口。
        assert_eq!(
            claim_due(&config, now + Duration::minutes(5)),
            Some(id),
            "新的一波可以换来一次开口——这是与'作废续聊'并存的另一半语义"
        );
        clear();
    }

    /// **读数缺失是退避重试，不是把这一轮结案成 Wait。**
    ///
    /// `skip_unjudgeable_tick` 走 `retry_claim_token` 后，生命周期仍保留原来的
    /// ambient-opening / Continue 意义：退避结束就能重新认领。把它改回
    /// `finish_claim_token(... Wait)` 会让这一波被 `ambient_opening_spent` 吃掉，
    /// 或把私聊的 Continue 改成 Wait；这条同时覆盖两种入口。
    #[test]
    fn retrying_an_unjudgeable_tick_preserves_the_original_intent() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        let config = ProactiveConfig::default();
        let now = Utc::now();

        // 群聊：旁听动静的自主开口认领后读数失败，退避结束仍能重试。
        clear();
        let group_id = ConversationId::new();
        observe_group_activity(group_id, now - Duration::minutes(5));
        let group_claim = claim_due_with_context(&config, now).expect("group claim");
        retry_claim_token(group_claim.conversation_id, group_claim.token);
        {
            let mut registry = REGISTRY.lock().expect("registry lock");
            registry
                .entries
                .get_mut(&group_id)
                .expect("group entry")
                .retry_after = Some(Instant::now() - StdDuration::from_secs(1));
        }
        assert_eq!(
            claim_due_with_context(&config, now).map(|claim| claim.conversation_id),
            Some(group_id),
            "retry must not spend the ambient burst"
        );

        // 私聊：模型已经选择 Continue，读数失败后不能被改写成永久 Wait。
        clear();
        let direct_id = ConversationId::new();
        observe_inbound(
            direct_id,
            ConversationKind::Direct,
            now - Duration::minutes(5),
            true,
        );
        record_outbound_with_directive(
            direct_id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        let direct_claim = claim_due_with_context(&config, now).expect("direct claim");
        retry_claim_token(direct_claim.conversation_id, direct_claim.token);
        {
            let mut registry = REGISTRY.lock().expect("registry lock");
            registry
                .entries
                .get_mut(&direct_id)
                .expect("direct entry")
                .retry_after = Some(Instant::now() - StdDuration::from_secs(1));
        }
        assert_eq!(
            claim_due_with_context(&config, now).map(|claim| claim.conversation_id),
            Some(direct_id),
            "retry must preserve an explicit Continue"
        );
        clear();
    }

    #[test]
    fn model_continue_schedules_after_normal_reply_cooldown() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(id, ConversationKind::Direct, now, true);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        let cooldown = config.autonomous_conversation_cooldown_secs() as i64;
        assert!(claim_due(&config, now + Duration::seconds(cooldown - 1)).is_none());
        assert_eq!(
            claim_due(&config, now + Duration::seconds(cooldown)),
            Some(id)
        );
        clear();
    }

    #[test]
    fn omitted_directive_pauses_direct_conversation() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(id, ConversationKind::Direct, now, true);
        record_outbound_with_directive(id, now, None, Some(&config));
        // An omitted directive no longer forces a private conversation to keep
        // going; the bot pauses instead of 自问自答 until a new inbound turn.
        // Check both the cooldown boundary and well past the idle window so a
        // duplicate follow-up can never re-fire from the same inbound turn.
        for seconds in [
            config.autonomous_conversation_cooldown_secs(),
            config
                .autonomous_conversation_idle_secs()
                .saturating_add(120),
        ] {
            assert!(
                claim_due(&config, now + Duration::seconds(seconds as i64)).is_none(),
                "omitted directive must pause at {seconds}s"
            );
        }
        clear();
    }

    #[test]
    fn direct_end_pauses_until_a_new_inbound_turn() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(id, ConversationKind::Direct, now, true);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::End),
            Some(&config),
        );
        // The model's `end` is respected: the private conversation pauses
        // instead of continuously re-checking (no more 自言自语).
        assert!(
            claim_due(
                &config,
                now + Duration::seconds(config.autonomous_conversation_cooldown_secs() as i64)
            )
            .is_none()
        );
        clear();
    }

    #[test]
    fn direct_wait_pauses_until_a_new_inbound_turn() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(id, ConversationKind::Direct, now, true);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::Wait),
            Some(&config),
        );
        // Respecting the model's `wait` pauses the private conversation; no
        // self-initiated follow-up is scheduled until a new inbound turn.
        assert!(
            claim_due(
                &config,
                now + Duration::seconds(config.autonomous_conversation_cooldown_secs() as i64)
            )
            .is_none()
        );
        clear();
    }

    #[test]
    fn direct_autonomous_turn_continues_until_directive_or_ceiling() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        // A higher ceiling keeps this test focused on "a Continue directive
        // keeps scheduling the next turn" rather than tripping the global cap;
        // the bounded ceiling is asserted separately.
        let config = ProactiveConfig::default().with_autonomous_conversation_max_turns(16);
        observe_inbound(id, ConversationKind::Direct, now, true);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );

        let cooldown = config.autonomous_conversation_cooldown_secs() as i64;
        let mut follow_up = now + Duration::seconds(cooldown);
        for _ in 0..8 {
            assert_eq!(claim_due(&config, follow_up), Some(id));
            finish_claim(
                id,
                follow_up,
                true,
                ConversationTurnDirective::Continue,
                &config,
            );
            follow_up += Duration::seconds(cooldown);
        }
        assert_eq!(claim_due(&config, follow_up), Some(id));
        finish_claim(id, follow_up, true, ConversationTurnDirective::End, &config);
        assert!(claim_due(&config, follow_up + Duration::hours(1)).is_none());
        clear();
    }

    #[test]
    fn direct_wait_is_respected_instead_of_retriggering_autonomy() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(id, ConversationKind::Direct, now - Duration::hours(2), true);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::Wait),
            Some(&config),
        );
        // The model's `wait` stops the private autonomous loop instead of
        // re-triggering another self-generated turn.
        assert!(
            claim_due(
                &config,
                now + Duration::seconds(config.autonomous_conversation_cooldown_secs() as i64)
            )
            .is_none()
        );
        clear();
    }

    #[test]
    fn failed_autonomous_delivery_releases_claim_without_scheduling_follow_up() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(id, ConversationKind::Direct, now, true);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        let due = now + Duration::seconds(config.autonomous_conversation_cooldown_secs() as i64);
        assert_eq!(claim_due(&config, due), Some(id));
        finish_claim(id, due, false, ConversationTurnDirective::Continue, &config);
        assert!(claim_due(&config, due + Duration::hours(1)).is_none());
        clear();
    }

    #[test]
    fn rejected_submission_can_release_and_retry_the_same_heartbeat() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(id, ConversationKind::Direct, now, true);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        let due = now + Duration::seconds(config.autonomous_conversation_cooldown_secs() as i64);
        assert_eq!(claim_due(&config, due), Some(id));
        assert!(claim_due(&config, due).is_none());
        release_claim(id);
        assert_eq!(claim_due(&config, due), Some(id));
        finish_claim(id, due, true, ConversationTurnDirective::Wait, &config);
        clear();
    }

    #[test]
    fn person_aware_inbound_keeps_group_social_context_in_core_state() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let first = PersonId::new();
        let second = PersonId::new();
        let now = Utc::now();
        observe_inbound_from_person(id, ConversationKind::Group, now, true, first);
        observe_inbound_from_person(
            id,
            ConversationKind::Group,
            now + Duration::seconds(1),
            true,
            second,
        );
        let registry = REGISTRY.lock().expect("registry lock");
        let people = registry
            .entries
            .get(&id)
            .expect("conversation is tracked")
            .lifecycle
            .active_people()
            .collect::<Vec<_>>();
        assert_eq!(people, vec![first, second]);
        drop(registry);
        clear();
    }

    #[test]
    fn claim_carries_direct_routing_context() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let person = PersonId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound_from_person(
            id,
            ConversationKind::Direct,
            now - Duration::minutes(5),
            true,
            person,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        let claim = claim_due_with_context(&config, now).expect("conversation should be due");
        assert_eq!(claim.conversation_id, id);
        assert_eq!(claim.conversation_kind, ConversationKind::Direct);
        assert_eq!(claim.person_id, Some(person));
        release_claim(id);
        clear();
    }

    #[test]
    fn thought_wake_routes_to_person_direct_conversation_once() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound_from_person(
            conversation_id,
            ConversationKind::Direct,
            now,
            true,
            person_id,
        );
        assert!(enqueue_wake_request(wake_request(
            Owner::Person(person_id),
            "wake-person",
            now,
        )));
        let requests = take_due_wake_requests(now, 4);
        assert_eq!(requests.len(), 1);
        let claim = claim_wake_with_context(requests[0].owner, &config, now)
            .expect("registered person should route to direct conversation");
        assert_eq!(claim.conversation_id, conversation_id);
        assert_eq!(claim.person_id, Some(person_id));
        assert!(claim_wake_with_context(requests[0].owner, &config, now).is_none());
        release_claim_token(claim.conversation_id, claim.token);
        clear();
    }

    /// **一条念头唤醒的寿命由它自己的 `expires_at` 决定，不由尝试次数决定。**
    ///
    /// 上一版用 `attempts >= 6` 把它丢掉：读数/路由持续故障约 155 秒之后，
    /// Core 自己想出来的那件事就被静默确认并遗忘了，而它可能还完全成立。
    /// 现在改成退避**重试到过期为止**（`expires_at` 是 Core 给的 1 小时），
    /// 退避上限 300 秒，所以"活得久"与"不打爆调度"同时成立。
    ///
    /// 两半都要：前半证明它**不会**因为次数被丢，后半证明它**仍然会**过期。
    #[test]
    fn a_thought_wake_survives_transient_failures_until_it_expires() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let now = Utc::now();
        let mut request = wake_request(Owner::Person(PersonId::new()), "wake-retry", now);
        assert!(enqueue_wake_request(request.clone()));
        request = take_due_wake_requests(now, 1)
            .pop()
            .expect("wake should leave the host queue");

        // 远比旧的 6 次上限多：每一次都该被重新排队。
        let beyond_old_cap = usize::from(MAX_TRANSIENT_FAILURE_RETRIES) + 4;
        for attempt in 1..=beyond_old_cap {
            assert!(
                retry_wake_request(request.clone()),
                "第 {attempt} 次重试仍然有效——念头不该因为次数被丢掉"
            );
            {
                let mut registry = REGISTRY.lock().expect("registry lock");
                let pending = registry
                    .pending_wakes
                    .get_mut(&request.dedupe_key)
                    .expect("retry should be queued");
                // 退避必须封顶：再多次重试也不能退化成热循环。
                assert!(
                    pending.retry_after <= Instant::now() + StdDuration::from_secs(301),
                    "退避必须被 300 秒上限封住"
                );
                pending.retry_after = Instant::now()
                    .checked_sub(StdDuration::from_secs(1))
                    .expect("one second should fit in Instant");
            }
            request = take_due_wake_requests(now, 1)
                .pop()
                .expect("backoff should be consumable after the test clock advances");
            assert_eq!(request.attempts as usize, attempt);
        }

        // 过期之后必须放手：它不该被无限重试下去。
        let mut expired = request.clone();
        expired.expires_at = Utc::now() - Duration::seconds(1);
        assert!(
            !retry_wake_request(expired),
            "过期的念头唤醒必须被丢弃，否则它会永远占着队列"
        );
        clear();
    }

    #[test]
    fn inbound_turn_cancels_host_pending_wake_for_conversation_and_person() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let now = Utc::now();
        observe_inbound_from_person(
            conversation_id,
            ConversationKind::Direct,
            now,
            true,
            person_id,
        );
        assert!(enqueue_wake_request(wake_request(
            Owner::Conversation(conversation_id),
            "wake-conversation",
            now,
        )));
        assert!(enqueue_wake_request(wake_request(
            Owner::Person(person_id),
            "wake-person-cancel",
            now,
        )));
        observe_inbound_from_person(
            conversation_id,
            ConversationKind::Direct,
            now + Duration::seconds(1),
            false,
            person_id,
        );
        assert!(take_due_wake_requests(now + Duration::seconds(1), 4).is_empty());
        clear();
    }

    #[test]
    fn scheduler_round_robins_continuing_conversations() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let first = ConversationId::new();
        let second = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        for id in [first, second] {
            observe_inbound(
                id,
                ConversationKind::Direct,
                now - Duration::minutes(5),
                true,
            );
            record_outbound_with_directive(
                id,
                now - Duration::minutes(4),
                Some(ConversationTurnDirective::Continue),
                Some(&config),
            );
        }

        let first_claim = claim_due_with_context(&config, now).expect("first claim");
        finish_claim_token(
            first_claim.conversation_id,
            first_claim.token,
            now,
            true,
            ConversationTurnDirective::Continue,
            &config,
        );
        let next_wake =
            now + Duration::seconds(config.autonomous_conversation_cooldown_secs() as i64);
        let second_claim =
            claim_due_with_context(&config, next_wake).expect("second conversation should claim");
        assert_eq!(second_claim.conversation_id, second);
        release_claim_token(second_claim.conversation_id, second_claim.token);
        clear();
    }

    #[test]
    fn transient_claim_failure_is_backed_off_without_finishing_session() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(
            id,
            ConversationKind::Direct,
            now - Duration::minutes(5),
            true,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(claim_due(&config, now), Some(id));
        retry_claim(id);
        assert!(claim_due(&config, now).is_none());
        let registry = REGISTRY.lock().expect("registry lock");
        assert!(registry
            .entries
            .get(&id)
            .is_some_and(|entry| entry.retry_after.is_some() && entry.in_flight_since.is_none()));
        drop(registry);
        clear();
    }

    #[test]
    fn stale_claim_recovery_consumes_the_bounded_retry_budget() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(
            id,
            ConversationKind::Direct,
            now - Duration::minutes(5),
            true,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        assert_eq!(claim_due(&config, now), Some(id));

        for attempt in 1..=MAX_TRANSIENT_FAILURE_RETRIES {
            {
                let mut registry = REGISTRY.lock().expect("registry lock");
                let entry = registry.entries.get_mut(&id).expect("tracked conversation");
                entry.in_flight_since = Some(
                    Instant::now()
                        .checked_sub(autonomous_in_flight_timeout() + StdDuration::from_secs(1))
                        .expect("lease duration should fit in Instant"),
                );
            }

            assert!(
                claim_due(&config, now).is_none(),
                "a stale lease must back off before it can be reclaimed"
            );

            let mut registry = REGISTRY.lock().expect("registry lock");
            let entry = registry.entries.get_mut(&id).expect("tracked conversation");
            assert_eq!(entry.retry_attempts, attempt);
            assert_eq!(entry.suspended, attempt == MAX_TRANSIENT_FAILURE_RETRIES);
            assert!(entry.in_flight_since.is_none());
            if attempt < MAX_TRANSIENT_FAILURE_RETRIES {
                entry.retry_after = Some(
                    Instant::now()
                        .checked_sub(StdDuration::from_secs(1))
                        .expect("one second should fit in Instant"),
                );
            }
            drop(registry);

            if attempt < MAX_TRANSIENT_FAILURE_RETRIES {
                assert_eq!(claim_due(&config, now), Some(id));
            }
        }

        assert!(claim_due(&config, now + Duration::hours(1)).is_none());
        clear();
    }

    #[test]
    fn stale_claim_token_cannot_finish_a_newer_claim() {
        let _guard = TEST_LOCK.lock().expect("test lock");
        clear();
        let id = ConversationId::new();
        let now = Utc::now();
        let config = ProactiveConfig::default();
        observe_inbound(
            id,
            ConversationKind::Direct,
            now - Duration::minutes(5),
            true,
        );
        record_outbound_with_directive(
            id,
            now - Duration::minutes(4),
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        let first = claim_due_with_context(&config, now).expect("first claim");
        // A new inbound invalidates the first queued tick and opens a fresh
        // lifecycle; after the reply, the scheduler may claim it again.
        observe_inbound(id, ConversationKind::Direct, now, true);
        record_outbound_with_directive(
            id,
            now,
            Some(ConversationTurnDirective::Continue),
            Some(&config),
        );
        let second =
            claim_due_with_context(&config, now + Duration::minutes(2)).expect("second claim");
        assert_ne!(first.token, second.token);
        assert!(claim_is_current(id, second.token));
        finish_claim_token(
            id,
            first.token,
            now + Duration::minutes(2),
            true,
            ConversationTurnDirective::End,
            &config,
        );
        assert!(claim_is_current(id, second.token));
        retry_claim_token(id, second.token);
        clear();
    }
}
