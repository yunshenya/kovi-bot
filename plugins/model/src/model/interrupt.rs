//! 会话回复打断状态。

use kovi::tokio::sync::{Mutex, Notify, watch};
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// 同一会话一轮里最多能挂多少条待发送内容。
///
/// 它不只是内部防爆上限：Core 把"用户明确要求 N 条"映射成一轮 N 个气泡，
/// 超过这个数的 batch 会被 `prepare_outgoing_batch_locked` 整批拒绝（一条
/// 也发不出去），所以真正决定"芸汐最多能连发几条"的是这个值。16 足以覆盖
/// `MAX_EXPLICIT_REPLY_MESSAGES` 这一档请求，同时仍然有界；改大它必须同时
/// 改 `core_model.rs` 的 `MAX_DELIVERABLE_BUBBLES_PER_TURN`。
/// 同上：与 Core 的"这轮给我发 N 条"契约同源（漂开会让越界条数在 Core 被静默丢掉）。
const MAX_PENDING_OUTGOING_PER_SCOPE: usize =
    *yunxi_core::REQUESTED_MESSAGE_COUNT_RANGE.end() as usize;
const MAX_COLLISIONS_PER_SCOPE: usize = 16;
/// Bound for inbound reservations waiting on an active reply. A message flood
/// into one scope while a reply is generating must not grow the set without
/// bound; at capacity the newest message falls through to the ordinary
/// admission path instead of piling one reservation per message.
const MAX_ACTIVE_INCOMING_PER_SCOPE: usize = 32;
const OUTGOING_TERMINAL_RETENTION: Duration = Duration::from_secs(60);
const OUTGOING_UNKNOWN_RETENTION: Duration = Duration::from_secs(60 * 60);
const MESSAGE_COLLISION_WINDOW: Duration = Duration::from_secs(3);
/// `Unknown` 的记录在这段时间内不参与"腾地方"的淘汰（远大于碰撞窗口 3 秒、
/// 远小于保留期 1 小时）：见 [`outgoing_is_evictable`]。
const UNKNOWN_EVICTION_GRACE: Duration = Duration::from_secs(5 * 60);
const COMMITTED_OUTGOING_LEASE: Duration = Duration::from_secs(120);
const INCOMING_RESERVATION_LEASE: Duration = Duration::from_secs(180);
const PRECOMMIT_VALIDATION_LEASE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ReplyScope {
    Group(i64),
    Private(i64),
    /// 独立于聊天会话的持久化任务执行代数。
    Scheduled(i64),
    /// 一通 QQ 语音通话，参数是通话对端的 QQ 号。
    ///
    /// 电话必须有自己的代数：通话中她可能要跑工具（查资料、发消息、建提醒），
    /// 而工具执行要用 `ReplyTicket` 证明"这一轮仍是当前轮"。若借用
    /// `Private(对方)`，对方在通话期间发一条私聊就会推进那个作用域的代数，
    /// 通话里的工具调用会被判成"已被更新的私聊消息打断"而整批失败。
    Call(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ReplyTicket {
    scope: ReplyScope,
    scope_epoch: u64,
    generation: u64,
    conversation_version: u64,
}

impl ReplyTicket {
    /// 测试专用：直接构造一张票据（不经过回合状态机）。
    #[cfg(test)]
    pub(crate) const fn for_test(scope: ReplyScope, generation: u64) -> Self {
        Self {
            scope,
            scope_epoch: 0,
            generation,
            conversation_version: 0,
        }
    }

    pub(crate) fn scope(self) -> ReplyScope {
        self.scope
    }

    pub(crate) fn scope_epoch(self) -> u64 {
        self.scope_epoch
    }

    /// 这一代回复的代数（运维可见的"回合编号"）。
    ///
    /// 给运行时观测用：回收卡死的回合前先记下观测到的代数，回收时再核对一次——
    /// 中间若已经有人推进过，那次回收就该自己放弃（幂等），否则按钮连点或
    /// 自动回收并发时会把同一个回合记成回收两次。
    pub(crate) fn generation(self) -> u64 {
        self.generation
    }
}

// **出站来源归 Core**（`yunxi_core::OutgoingSource`）：它带着"必须执行"这条语义
// （`is_must_execute`），提醒/任务投递/系统告知不能被后来的入站当成可取消的主动消息。
// 以前宿主自己定了一份 `{Reply, Proactive}`，于是提醒只能以 `Proactive` 发出去——会话一忙
// 就被取消或推迟，"必须执行"形同虚设（台账 §20.3 F2）。
pub(crate) use yunxi_core::OutgoingSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutgoingState {
    Prepared,
    Committed,
    Sent,
    Unknown,
    Cancelled,
    Superseded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutgoingToken {
    ticket: ReplyTicket,
    fingerprint: u64,
    sequence: u64,
}

impl OutgoingToken {
    pub(crate) const fn ticket(self) -> ReplyTicket {
        self.ticket
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutgoingCommitRejection {
    Stale,
    DuplicateIdempotency,
}

/// Owns one committed send until the transport reports a terminal outcome.
/// Once the transport future has been polled, dropping it cannot prove that no
/// side effect occurred. Keep that outcome unknown for replay and collision
/// purposes; only an explicit transport failure is cancellable.
#[derive(Debug)]
pub(crate) struct CommittedOutgoing {
    token: Option<OutgoingToken>,
}

/// Pins a Prepared envelope while route and authorization are revalidated.
/// New ingress cannot freeze this token once the permit exists; it supersedes
/// the generation instead, so final commit never waits while security guards
/// are held.
#[derive(Debug)]
pub(crate) struct PreparedOutgoingCommit {
    token: Option<OutgoingToken>,
}

impl PreparedOutgoingCommit {
    /// 把手上的预提交租约**从现在起**重新计时。
    ///
    /// 租约存在的意义是"进程死在校验中间也要能自愈"，所以它不能无限延长；但"活着只是慢"
    /// 不该被它误杀——一次卡住的（或只是慢的）重校验会让 `commit` 拿到 `Stale`，那条已经
    /// 渲染好的回复被整条丢弃且不重试。调用方在每个可能变慢的 await **之前**续一次租，
    /// 就把"整体不受限"换成了"每一步各自受 30 秒约束"：进程没了就再没人续，照旧到期回收。
    ///
    /// 返回 `false` 表示这条预提交已经不在了（被换代或已过期回收），调用方应当放弃。
    pub(crate) async fn renew(&self) -> bool {
        let Some(token) = self.token else {
            return false;
        };
        renew_precommit(token).await
    }

    async fn commit_state(
        &mut self,
        effective_fingerprint: u64,
        idempotency_key: Option<&str>,
    ) -> Result<OutgoingToken, OutgoingCommitRejection> {
        let token = self.token.ok_or(OutgoingCommitRejection::Stale)?;
        commit_prevalidated_outgoing(token, effective_fingerprint, idempotency_key).await?;
        self.token = None;
        Ok(token)
    }

    pub(crate) async fn commit(
        mut self,
        effective_fingerprint: u64,
        idempotency_key: Option<&str>,
    ) -> Result<CommittedOutgoing, OutgoingCommitRejection> {
        let token = self
            .commit_state(effective_fingerprint, idempotency_key)
            .await?;
        Ok(CommittedOutgoing { token: Some(token) })
    }
}

impl Drop for PreparedOutgoingCommit {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        if let Ok(runtime) = kovi::tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                mark_outgoing_failed(token).await;
            });
        }
    }
}

impl CommittedOutgoing {
    pub(crate) async fn mark_sent(mut self) {
        self.finish(OutgoingState::Sent).await;
    }

    pub(crate) async fn mark_failed(mut self) {
        self.finish(OutgoingState::Cancelled).await;
    }

    async fn finish(&mut self, terminal: OutgoingState) {
        let Some(token) = self.token else {
            return;
        };
        finish_outgoing(token, terminal).await;
        self.token = None;
    }
}

impl Drop for CommittedOutgoing {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        if let Ok(runtime) = kovi::tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                finish_outgoing(token, OutgoingState::Unknown).await;
            });
        }
    }
}

#[derive(Debug, Clone)]
struct PendingOutgoing {
    token: OutgoingToken,
    effective_fingerprint: u64,
    semantic_preview: Option<String>,
    idempotency_key: Option<String>,
    source: OutgoingSource,
    state: OutgoingState,
    /// 这条回复是哪一刻进入 `Prepared` 的。
    ///
    /// 只服务运行时观测：`Prepared` 迟迟不 commit 是"回复生成完却发不出去"的
    /// 直接证据（线上 2026-09-15 那次卡死里，排空任务正是停在 commit 之前的
    /// 某个 await 上）。不带这个时间戳就只能看到"有一条 Prepared"，说不出等了多久。
    prepared_at: Instant,
    committed_at: Option<Instant>,
    terminal_at: Option<Instant>,
    collision_reported: bool,
    /// 必办 / 本轮产出已经准入，正在等 `active_incoming` 放行。
    ///
    /// Host 语义改写会推进代数。普通 `Prepared` 会被标成 `Superseded`，
    /// 提交方醒来只拿到 `outgoing_superseded_before_revalidation`，正文已经
    /// 生成却没有 `[sent]`（2026-10-23 群 784469488）。这条标记让保留活跃
    /// 预留的换代改挂票据，而不是把回复丢掉。硬打断（停止 / 取消）仍然作废。
    protected_admission: bool,
    /// 换代之后这条回复实际挂上的票据。身份（`token`）不变，提交方仍按原来的
    /// token 找到它；准入比对用这份活票据。`None` 表示还挂在 `token.ticket` 上。
    live_ticket: Option<ReplyTicket>,
}

#[derive(Debug)]
struct PendingIncoming {
    reservation_id: u64,
    ticket: ReplyTicket,
    frozen_token: Option<OutgoingToken>,
    fail_closed_terminal: OutgoingState,
    expires_at: Instant,
    resolved: watch::Sender<bool>,
}

/// An inbound turn observed while a reply is still generating. Unlike a
/// normal reservation, it keeps the current generation intact until the
/// semantic pass decides whether the in-flight reply still matters. It also
/// blocks proactive work and lets the old reply wait at its commit boundary
/// until this reservation is resolved.
#[derive(Debug)]
struct ActiveIncomingReservation {
    reservation_id: u64,
    ticket: ReplyTicket,
    expires_at: Instant,
    resolved: watch::Sender<bool>,
}

#[derive(Debug, Clone, Copy)]
struct PendingPrecommit {
    token: OutgoingToken,
    expires_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MessageCollision {
    pub(crate) scope: ReplyScope,
    pub(crate) outgoing_generation: u64,
    pub(crate) conversation_version: u64,
    pub(crate) fingerprint: u64,
    pub(crate) source: OutgoingSource,
}

#[derive(Debug)]
struct ReplyState {
    scope_epoch: u64,
    generation: u64,
    conversation_version: u64,
    incoming_sequence: u64,
    active_generation: Option<u64>,
    /// `active_generation` 是哪一刻挂上去的。
    ///
    /// 只服务运行时观测（[`scope_reply_snapshot`]）：线上 2026-09-15 那次"排空任务
    /// 拿到回合后永久停住"里，`active_generation.is_some()` 一直为真，但没有任何
    /// 字段能回答"这个回合活了多久"，看门狗因此只能每 30 秒白扫一次、日志里一个字
    /// 都没有。同一个 `active_generation` 值被保留（`advance_generation_preserving_active`）
    /// 时不重置——那样年龄才等于"这一轮真的活了多久"。
    active_since: Option<Instant>,
    pending_incoming: Option<PendingIncoming>,
    active_incoming: VecDeque<ActiveIncomingReservation>,
    pending_precommit: Option<PendingPrecommit>,
    outgoing_sequence: u64,
    pending_outgoing: VecDeque<PendingOutgoing>,
    collisions: VecDeque<MessageCollision>,
    last_seen: Instant,
}

impl Default for ReplyState {
    fn default() -> Self {
        Self {
            scope_epoch: NEXT_SCOPE_EPOCH.fetch_add(1, Ordering::Relaxed),
            generation: 0,
            conversation_version: 0,
            incoming_sequence: 0,
            active_generation: None,
            active_since: None,
            pending_incoming: None,
            active_incoming: VecDeque::new(),
            pending_precommit: None,
            outgoing_sequence: 0,
            pending_outgoing: VecDeque::new(),
            collisions: VecDeque::new(),
            last_seen: Instant::now(),
        }
    }
}

static REPLY_STATES: LazyLock<Mutex<HashMap<ReplyScope, ReplyState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_SCOPE_EPOCH: AtomicU64 = AtomicU64::new(1);
const MAX_PREPARED_SEMANTIC_PREVIEW_CHARS: usize = 4_096;
const SCOPE_LOCK_SHARDS: usize = 64;
static SCOPE_LOCKS: LazyLock<Vec<Arc<Mutex<()>>>> = LazyLock::new(|| {
    (0..SCOPE_LOCK_SHARDS)
        .map(|_| Arc::new(Mutex::new(())))
        .collect()
});
static SCOPE_NOTIFIERS: LazyLock<Vec<Arc<Notify>>> = LazyLock::new(|| {
    (0..SCOPE_LOCK_SHARDS)
        .map(|_| Arc::new(Notify::new()))
        .collect()
});

/// 同一会话的队列、回复代数和消息生命周期必须共用线性化点；分片只减少
/// 不同会话之间的锁竞争，不改变同一会话内的顺序。
pub(crate) fn scope_mutex(scope: ReplyScope) -> Arc<Mutex<()>> {
    Arc::clone(&SCOPE_LOCKS[scope_shard(scope)])
}

fn scope_shard(scope: ReplyScope) -> usize {
    let mut hasher = DefaultHasher::new();
    scope.hash(&mut hasher);
    (hasher.finish() as usize) % SCOPE_LOCK_SHARDS
}

fn scope_notifier(scope: ReplyScope) -> Arc<Notify> {
    Arc::clone(&SCOPE_NOTIFIERS[scope_shard(scope)])
}

/// 对尚未完成语义判定的入站先保留当前代数；确认内容失效，或调用通用打断时，
/// 才推进代数，使此前的模型结果和未发气泡失效。
pub(crate) async fn interrupt(scope: ReplyScope) -> ReplyTicket {
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    interrupt_locked(scope).await
}

pub(crate) async fn interrupt_locked(scope: ReplyScope) -> ReplyTicket {
    let mut states = REPLY_STATES.lock().await;
    prune_states(&mut states);
    let state = states.entry(scope).or_default();
    expire_coordination(scope, state, Instant::now());
    advance_generation(scope, state, OutgoingState::Superseded)
}

/// Freeze the current Prepared envelope while the already-admitted inbound
/// turn obtains its semantic classification. A second inbound reservation or
/// a sender that has begun final revalidation wins by forcing the caller onto
/// the normal fail-closed generation advance instead.
pub(crate) async fn try_freeze_prepared_for_incoming_locked(
    scope: ReplyScope,
) -> Option<(OutgoingToken, OutgoingSource, u64)> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&scope)?;
    let now = Instant::now();
    expire_coordination(scope, state, now);
    if state.pending_incoming.is_some() || state.pending_precommit.is_some() {
        return None;
    }
    prune_outgoing(state);
    let (token, source) = state
        .pending_outgoing
        .iter()
        // **必须执行的出站不参与"被后到者顶掉"这套协调**：提醒/任务投递/系统告知的价值就在于
        // 它一定会发出去。跳过它们去找下一份可协调的信封（通常没有，于是返回 None）。
        .filter(|pending| !pending.source.is_must_execute())
        .find(|pending| {
            pending.state == OutgoingState::Prepared && ticket_matches(state, pending.token.ticket)
        })
        .map(|pending| (pending.token, pending.source))?;
    let fail_closed_terminal = match source {
        OutgoingSource::Reply => OutgoingState::Superseded,
        // 走到这里 source 一定不是 must-execute（上面滤掉了），所以只剩主动消息。
        OutgoingSource::Proactive
        | OutgoingSource::Reminder
        | OutgoingSource::TaskDelivery
        | OutgoingSource::System => OutgoingState::Cancelled,
    };
    state.incoming_sequence = state.incoming_sequence.wrapping_add(1).max(1);
    let reservation_id = state.incoming_sequence;
    state.pending_incoming = Some(PendingIncoming {
        reservation_id,
        ticket: token.ticket,
        frozen_token: Some(token),
        fail_closed_terminal,
        expires_at: now + INCOMING_RESERVATION_LEASE,
        resolved: watch::channel(false).0,
    });
    state.last_seen = now;
    Some((token, source, reservation_id))
}

/// Reserve a newly advanced inbound generation until its handler becomes
/// active. This closes the queueing window where a proactive fallback used to
/// observe a false idle state and supersede an accepted user turn.
pub(crate) async fn reserve_incoming_locked(ticket: ReplyTicket) -> Option<u64> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&ticket.scope)?;
    let now = Instant::now();
    expire_coordination(ticket.scope, state, now);
    if !ticket_matches(state, ticket) || state.pending_incoming.is_some() {
        return None;
    }
    state.incoming_sequence = state.incoming_sequence.wrapping_add(1).max(1);
    let reservation_id = state.incoming_sequence;
    state.pending_incoming = Some(PendingIncoming {
        reservation_id,
        ticket,
        frozen_token: None,
        fail_closed_terminal: OutgoingState::Superseded,
        expires_at: now + INCOMING_RESERVATION_LEASE,
        resolved: watch::channel(false).0,
    });
    state.last_seen = now;
    Some(reservation_id)
}

/// Keep the current generation protected while an inbound turn is being
/// semantically classified against an in-flight reply. Multiple messages may
/// be waiting for the same active reply, so each admission receives its own
/// bounded reservation and can release it independently.
pub(crate) async fn reserve_active_incoming_locked(ticket: ReplyTicket) -> Option<u64> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&ticket.scope)?;
    let now = Instant::now();
    expire_coordination(ticket.scope, state, now);
    if !ticket_matches(state, ticket) {
        return None;
    }
    if state.active_incoming.len() >= MAX_ACTIVE_INCOMING_PER_SCOPE {
        return None;
    }
    state.incoming_sequence = state.incoming_sequence.wrapping_add(1).max(1);
    let reservation_id = state.incoming_sequence;
    state.active_incoming.push_back(ActiveIncomingReservation {
        reservation_id,
        ticket,
        expires_at: now + INCOMING_RESERVATION_LEASE,
        resolved: watch::channel(false).0,
    });
    state.last_seen = now;
    Some(reservation_id)
}

/// Release an active reservation by its id. Reservation ids are unique within
/// a scope and remain authoritative when a semantic replacement rebinds the
/// reservation to a successor generation.
pub(crate) async fn release_active_incoming_by_id_locked(
    scope: ReplyScope,
    reservation_id: u64,
) -> Option<ReplyTicket> {
    if reservation_id == 0 {
        return None;
    }
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&scope)?;
    expire_coordination(scope, state, Instant::now());
    let position = state
        .active_incoming
        .iter()
        .position(|pending| pending.reservation_id == reservation_id)?;
    let reservation = state
        .active_incoming
        .remove(position)
        .expect("the active incoming reservation position must remain valid");
    let ticket = reservation.ticket;
    reservation.resolved.send_replace(true);
    state.last_seen = Instant::now();
    scope_notifier(scope).notify_waiters();
    Some(ticket)
}

#[cfg(test)]
pub(crate) async fn release_active_incoming(ticket: ReplyTicket, reservation_id: u64) -> bool {
    let lock = scope_mutex(ticket.scope);
    let _scope_guard = lock.lock().await;
    release_active_incoming_by_id_locked(ticket.scope, reservation_id)
        .await
        .is_some()
}

pub(crate) async fn release_incoming_locked(
    ticket: ReplyTicket,
    reservation_id: u64,
    frozen_token: Option<OutgoingToken>,
    fail_closed: bool,
) -> bool {
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&ticket.scope) else {
        return false;
    };
    expire_coordination(ticket.scope, state, Instant::now());
    let Some(reservation) = state.pending_incoming.take() else {
        return false;
    };
    if reservation.ticket != ticket
        || reservation.reservation_id != reservation_id
        || reservation.frozen_token != frozen_token
    {
        state.pending_incoming = Some(reservation);
        return false;
    }
    reservation.resolved.send_replace(true);
    scope_notifier(ticket.scope).notify_waiters();
    let frozen_token_is_current = reservation.frozen_token.is_some_and(|token| {
        ticket_matches(state, ticket)
            && state
                .pending_outgoing
                .iter()
                .any(|pending| pending.token == token && pending.state == OutgoingState::Prepared)
    });
    if fail_closed && frozen_token_is_current {
        advance_generation(ticket.scope, state, reservation.fail_closed_terminal);
    } else {
        state.last_seen = Instant::now();
    }
    true
}

pub(crate) async fn incoming_reservation_matches_locked(
    ticket: ReplyTicket,
    reservation_id: u64,
    frozen_token: Option<OutgoingToken>,
) -> bool {
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&ticket.scope) else {
        return false;
    };
    expire_coordination(ticket.scope, state, Instant::now());
    state.pending_incoming.as_ref().is_some_and(|pending| {
        pending.ticket == ticket
            && pending.reservation_id == reservation_id
            && pending.frozen_token == frozen_token
    })
}

pub(crate) async fn active_incoming_reservation_matches_locked(
    ticket: ReplyTicket,
    reservation_id: u64,
) -> bool {
    if reservation_id == 0 {
        return true;
    }
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&ticket.scope) else {
        return false;
    };
    expire_coordination(ticket.scope, state, Instant::now());
    state
        .active_incoming
        .iter()
        .any(|pending| pending.ticket == ticket && pending.reservation_id == reservation_id)
}

/// Wait until an active admission reaches the head of its scope's FIFO. The
/// returned ticket is the reservation's current ticket after any generation
/// hand-off. A missing reservation means it was resolved or invalidated.
pub(crate) async fn wait_for_active_incoming_turn(
    scope: ReplyScope,
    reservation_id: u64,
) -> Option<ReplyTicket> {
    if reservation_id == 0 {
        return current_ticket(scope).await;
    }
    let notifier = scope_notifier(scope);
    loop {
        let mut notified = Box::pin(notifier.notified());
        notified.as_mut().enable();
        let wait = {
            let lock = scope_mutex(scope);
            let _scope_guard = lock.lock().await;
            let mut states = REPLY_STATES.lock().await;
            let state = states.get_mut(&scope)?;
            let now = Instant::now();
            expire_coordination(scope, state, now);
            let position = state
                .active_incoming
                .iter()
                .position(|pending| pending.reservation_id == reservation_id)?;
            let reservation = &state.active_incoming[position];
            if position == 0 {
                return Some(reservation.ticket);
            }
            reservation.expires_at.saturating_duration_since(now)
        };
        let _ = kovi::tokio::time::timeout(wait, notified).await;
    }
}

/// Wait until all active semantic admissions have resolved. Direct control
/// responses use this after replacing an in-flight reply so the generic
/// tracked sender cannot observe a later marker and fail with `ConversationBusy`.
pub(crate) async fn wait_for_active_incoming_clear(scope: ReplyScope) -> bool {
    let notifier = scope_notifier(scope);
    loop {
        // Register before checking state so a resolution cannot race the
        // check and leave the waiter asleep indefinitely.
        let mut notified = Box::pin(notifier.notified());
        notified.as_mut().enable();
        let remaining = {
            let lock = scope_mutex(scope);
            let _scope_guard = lock.lock().await;
            let mut states = REPLY_STATES.lock().await;
            let Some(state) = states.get_mut(&scope) else {
                return true;
            };
            let now = Instant::now();
            expire_coordination(scope, state, now);
            state
                .active_incoming
                .iter()
                .map(|pending| pending.expires_at.saturating_duration_since(now))
                .min()
        };
        let Some(remaining) = remaining else {
            return true;
        };
        let _ = kovi::tokio::time::timeout(remaining, notified).await;
    }
}

/// Replace the active reply for the front admission while preserving all
/// later admissions. The remaining reservations are rebound to the returned
/// successor ticket, keeping their FIFO order across the generation change.
pub(crate) async fn supersede_active_incoming_locked(
    scope: ReplyScope,
    reservation_id: u64,
    prepared_terminal: OutgoingState,
) -> Option<ReplyTicket> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&scope)?;
    expire_coordination(scope, state, Instant::now());
    if reservation_id == 0 {
        return Some(advance_generation_preserving_active(
            scope,
            state,
            prepared_terminal,
        ));
    }
    let position = state
        .active_incoming
        .iter()
        .position(|pending| pending.reservation_id == reservation_id)?;
    if position != 0 {
        return None;
    }
    let reservation = state
        .active_incoming
        .pop_front()
        .expect("the active incoming reservation must remain present");
    reservation.resolved.send_replace(true);
    // A previous replacement may already own a normal reservation on this
    // generation while this later active marker reaches the front. Reusing
    // that successor keeps the earlier turn alive; advancing here would
    // otherwise discard its still-unclaimed admission.
    if state.active_generation.is_none()
        && let Some(pending) = state.pending_incoming.as_ref().filter(|pending| {
            pending.frozen_token.is_none() && ticket_matches(state, pending.ticket)
        })
    {
        let next = pending.ticket;
        scope_notifier(scope).notify_waiters();
        return Some(next);
    }
    let next = advance_generation_preserving_active(scope, state, prepared_terminal);
    scope_notifier(scope).notify_waiters();
    Some(next)
}

/// A stop request advances the conversation just like any other interrupt, but
/// records a cancellation rather than a semantic supersession.
#[cfg(test)]
pub(crate) async fn cancel_locked(scope: ReplyScope) -> ReplyTicket {
    let mut states = REPLY_STATES.lock().await;
    prune_states(&mut states);
    let state = states.entry(scope).or_default();
    expire_coordination(scope, state, Instant::now());
    advance_generation(scope, state, OutgoingState::Cancelled)
}

/// 一次"回收卡死回合"改动了什么。给调用方记账与写日志用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GenerationReclaim {
    /// 推进之后的代数。
    pub(crate) generation: u64,
    /// 连带给成终态（`Superseded`）的、已生成未发出的回复条数。
    pub(crate) discarded_prepared: usize,
    /// 释放掉的待定/活跃入站预留条数。
    pub(crate) released_admissions: usize,
}

/// 把一个会话当前这一代判死——**运行时观测的处置出口**，给"回合卡死了"用。
///
/// 与 `cancel_locked` 的区别在语义：那个是"用户要求停止"（终态记 `Cancelled`），
/// 这个是"这一轮已经没人管了，把它收掉让会话重新能接话"（终态记 `Superseded`——
/// 那条回复本来就没人打算发，不该伪装成被取消）。两者都走同一个
/// `advance_generation`，不新造状态机。
///
/// 三道自我约束：
/// 1. **代数必须还是观测到的那一代**：按钮连点、自动回收与手动同时触发时，
///    第二次会拿到 `None`，不会被误记成回收两次；
/// 2. **没有在途回合就不动**：空闲会话既不该被"回收"，也不该因为一次误点推进代数；
/// 3. **释放预留**（`clear_pending_incoming` 会唤醒等待者），否则排空会继续等一个
///    再也不会有人回应的 admission。
///
/// 注意它**不动任何锁以外的资源**：队列、记忆、数据库都不碰——回收的是"回合"，
/// 不是消息。
pub(crate) async fn reclaim_generation(
    scope: ReplyScope,
    observed_generation: u64,
) -> Option<GenerationReclaim> {
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&scope)?;
    let now = Instant::now();
    expire_coordination(scope, state, now);
    if state.active_generation.is_none() || state.generation != observed_generation {
        return None;
    }
    let released_admissions = usize::from(state.pending_incoming.is_some())
        + state.active_incoming.len()
        + usize::from(state.pending_precommit.is_some());
    let discarded_prepared = state
        .pending_outgoing
        .iter()
        .filter(|pending| pending.state == OutgoingState::Prepared)
        .count();
    let next = advance_generation(scope, state, OutgoingState::Superseded);
    Some(GenerationReclaim {
        generation: next.generation,
        discarded_prepared,
        released_admissions,
    })
}

/// Cancel an ingress only if no newer event has crossed the conversation
/// linearization point. The previous generation may already have been marked
/// `Superseded` by the fail-closed ingress pass; when semantic understanding
/// confirms Stop, reclassify every retained unsent supersession in this scope
/// as `Cancelled`. A coalesced batch can advance more than one generation
/// before its final semantic result is available.
pub(crate) async fn cancel_if_current_locked(ticket: ReplyTicket) -> Option<ReplyTicket> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&ticket.scope)?;
    if !ticket_matches(state, ticket) {
        return None;
    }
    for pending in &mut state.pending_outgoing {
        if pending.state == OutgoingState::Superseded {
            pending.state = OutgoingState::Cancelled;
        }
    }
    Some(advance_generation(
        ticket.scope,
        state,
        OutgoingState::Cancelled,
    ))
}

/// 仅当指定 ticket 仍是当前代数时推进代数。
/// 用于撤回等延迟事件，避免它们误中断随后已经开始的新回复。
#[cfg(test)]
pub(crate) async fn interrupt_if_current(ticket: ReplyTicket) -> bool {
    let lock = scope_mutex(ticket.scope);
    let _scope_guard = lock.lock().await;
    interrupt_if_current_locked(ticket).await
}

pub(crate) async fn interrupt_if_current_locked(ticket: ReplyTicket) -> bool {
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&ticket.scope) else {
        return false;
    };
    if !ticket_matches(state, ticket) {
        return false;
    }
    advance_generation(ticket.scope, state, OutgoingState::Superseded);
    true
}

/// 在一轮回复正常完成后，原子领取同一会话的下一轮处理权。
/// 只有完成的 ticket 仍是当前代数且没有活跃回复时才能领取，因此旧 drainer
/// 不能覆盖已经在预处理的新消息，多个 drainer 也不能互相抢占。
#[cfg(test)]
pub(crate) async fn claim_follow_up(completed: ReplyTicket) -> Option<ReplyTicket> {
    let lock = scope_mutex(completed.scope);
    let _scope_guard = lock.lock().await;
    claim_follow_up_locked(completed).await
}

pub(crate) async fn claim_follow_up_locked(completed: ReplyTicket) -> Option<ReplyTicket> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&completed.scope)?;
    if !ticket_matches(state, completed)
        || state.active_generation.is_some()
        || state.pending_incoming.is_some()
        || !state.active_incoming.is_empty()
    {
        return None;
    }
    state.generation = state.generation.wrapping_add(1);
    state.active_generation = Some(state.generation);
    state.active_since = Some(Instant::now());
    state.last_seen = Instant::now();
    Some(ReplyTicket {
        scope: completed.scope,
        scope_epoch: state.scope_epoch,
        generation: state.generation,
        conversation_version: state.conversation_version,
    })
}

pub(crate) async fn is_current(ticket: ReplyTicket) -> bool {
    let lock = scope_mutex(ticket.scope);
    let _scope_guard = lock.lock().await;
    is_current_locked(ticket).await
}

pub(crate) async fn is_current_locked(ticket: ReplyTicket) -> bool {
    REPLY_STATES
        .lock()
        .await
        .get(&ticket.scope)
        .is_some_and(|state| ticket_matches(state, ticket))
}

/// Whether a ticket still belongs to the same scope instance. Normal inbound
/// turns preserve this epoch; data erasure removes the state, so late network
/// completions from the old instance cannot recreate persisted history.
pub(crate) async fn is_scope_epoch_current(ticket: ReplyTicket) -> bool {
    let lock = scope_mutex(ticket.scope);
    let _scope_guard = lock.lock().await;
    REPLY_STATES
        .lock()
        .await
        .get(&ticket.scope)
        .is_some_and(|state| state.scope_epoch == ticket.scope_epoch)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn mark_active(ticket: ReplyTicket) -> bool {
    let lock = scope_mutex(ticket.scope);
    let _scope_guard = lock.lock().await;
    claim_active_locked(ticket).await
}

fn try_activate_ticket(
    scope: ReplyScope,
    state: &mut ReplyState,
    ticket: ReplyTicket,
    now: Instant,
) -> bool {
    if !ticket_matches(state, ticket) {
        return false;
    }
    // A later reply must not claim a generation while an earlier active
    // admission is still awaiting semantic refinement. The coordinator will
    // either release that admission or rebind it to a successor generation
    // before allowing the next turn to start.
    let owner_pending = state
        .pending_incoming
        .as_ref()
        .is_some_and(|pending| pending.ticket == ticket && pending.frozen_token.is_none());
    if !owner_pending
        && state
            .active_incoming
            .iter()
            .any(|pending| pending.ticket == ticket)
    {
        return false;
    }
    if owner_pending && let Some(pending) = state.pending_incoming.take() {
        pending.resolved.send_replace(true);
        scope_notifier(scope).notify_waiters();
    }
    if state.active_generation != Some(ticket.generation) {
        state.active_since = Some(now);
    }
    state.active_generation = Some(ticket.generation);
    state.last_seen = now;
    true
}

pub(crate) async fn claim_active_locked(ticket: ReplyTicket) -> bool {
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&ticket.scope) else {
        return false;
    };
    let now = Instant::now();
    expire_coordination(ticket.scope, state, now);
    try_activate_ticket(ticket.scope, state, ticket, now)
}

/// 点名 / 必办回合在 `mark_active` 失败之后还能认领的结果。
///
/// 不推进代数：回收要的是"当前这一代"，再往前推一次会把还没发出去的回复顶掉。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MustHandleClaim {
    pub(crate) ticket: ReplyTicket,
    /// `stuck_active_incoming`：票据还是当前代，但 `active_incoming` 把认领挡住了。
    /// `stale_generation`：代际已经往前走，改认领当前代。
    pub(crate) reason: &'static str,
    pub(crate) released_active_incoming: usize,
}

fn release_active_incoming_in_state(scope: ReplyScope, state: &mut ReplyState) -> usize {
    let pending = std::mem::take(&mut state.active_incoming);
    let count = pending.len();
    if count == 0 {
        return 0;
    }
    for incoming in pending {
        incoming.resolved.send_replace(true);
    }
    state.last_seen = Instant::now();
    scope_notifier(scope).notify_waiters();
    count
}

/// 点名 / 必办在 `ticket_not_active` 时的回收。
///
/// 认领失败只有两类：票据代际已经不是当前代，或者同一张票据上还挂着
/// `active_incoming`。后一种预留的主人排在同一条 Core FIFO 后面，释放不了，
/// 认领也过不了——再 `DecisionPlan::silent()` 就把点名的话丢掉了
/// （2026-10-21 群 784469488 的接续回合和第三条 @）。
///
/// 先放开卡住的 active 预留，再认领**当前**代。作用域纪元变了（数据删除）则
/// 放弃，不把旧实例的回合复活。
pub(crate) async fn reclaim_must_handle_ticket(requested: ReplyTicket) -> Option<MustHandleClaim> {
    let scope = requested.scope();
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&scope)?;
    let now = Instant::now();
    expire_coordination(scope, state, now);
    if state.scope_epoch != requested.scope_epoch {
        return None;
    }
    let stale = !ticket_matches(state, requested);
    let released_active_incoming = release_active_incoming_in_state(scope, state);
    let current = ticket_for_state(scope, state);
    if !try_activate_ticket(scope, state, current, now) {
        return None;
    }
    Some(MustHandleClaim {
        ticket: current,
        reason: if stale {
            "stale_generation"
        } else {
            "stuck_active_incoming"
        },
        released_active_incoming,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn finish(ticket: ReplyTicket) {
    let lock = scope_mutex(ticket.scope);
    let _scope_guard = lock.lock().await;
    finish_locked(ticket).await;
}

pub(crate) async fn finish_locked(ticket: ReplyTicket) {
    let mut states = REPLY_STATES.lock().await;
    if let Some(state) = states.get_mut(&ticket.scope) {
        if ticket_matches(state, ticket) && state.active_generation == Some(ticket.generation) {
            state.active_generation = None;
            state.active_since = None;
        }
        state.last_seen = Instant::now();
    }
}

pub(crate) async fn is_active(scope: ReplyScope) -> bool {
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    is_active_locked(scope).await
}

pub(crate) async fn is_active_locked(scope: ReplyScope) -> bool {
    REPLY_STATES
        .lock()
        .await
        .get(&scope)
        .is_some_and(|state| state.active_generation.is_some())
}

/// Return the latest coordination ticket for a scope. This is intentionally
/// separate from `active_ticket_locked`: a completed drainer may need to adopt
/// a successor generation after an active admission performed a semantic
/// replacement.
pub(crate) async fn current_ticket(scope: ReplyScope) -> Option<ReplyTicket> {
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    current_ticket_locked(scope).await
}

pub(crate) async fn current_ticket_locked(scope: ReplyScope) -> Option<ReplyTicket> {
    let states = REPLY_STATES.lock().await;
    let state = states.get(&scope)?;
    Some(ticket_for_state(scope, state))
}

fn ticket_for_state(scope: ReplyScope, state: &ReplyState) -> ReplyTicket {
    ReplyTicket {
        scope,
        scope_epoch: state.scope_epoch,
        generation: state.generation,
        conversation_version: state.conversation_version,
    }
}

/// 某个会话的回复状态一瞥，供运行时观测（管理后台的等待房间那一栏）使用。
///
/// **只读、无副作用**：不推进代数、不取消任何东西，也不等会话锁——它要在
/// "这个会话已经卡住"的时候还能被读到，任何会等锁的实现都可能跟着卡住。
/// 读到的几个数字之间允许有毫秒级漂移，观测够用。
#[derive(Debug, Clone, Default)]
pub(crate) struct ReplyStateSnapshot {
    pub(crate) generation: u64,
    pub(crate) conversation_version: u64,
    /// 当前这一轮从挂上到现在活了多久（秒）。`None` = 没有在途回合。
    pub(crate) active_secs: Option<u64>,
    pub(crate) pending_incoming: usize,
    pub(crate) active_incoming: usize,
    pub(crate) pending_incoming_expires_in_secs: Option<u64>,
    /// 已经准备好、但还没提交出去的回复条数（以及最老那条等了多久）。
    pub(crate) prepared_outgoing: usize,
    pub(crate) oldest_prepared_secs: Option<u64>,
    pub(crate) precommit_armed: bool,
    pub(crate) collision_count: usize,
    pub(crate) last_seen_secs: u64,
}

impl ReplyStateSnapshot {
    /// 这一轮是不是真的还在跑（有活跃回合）。
    pub(crate) fn is_active(&self) -> bool {
        self.active_secs.is_some()
    }

    /// 已经生成好、却迟迟发不出去的回复：commit 被某次等待卡住的直接证据。
    pub(crate) fn has_stuck_prepared(&self, stuck_after: Duration) -> bool {
        self.oldest_prepared_secs
            .is_some_and(|secs| secs >= stuck_after.as_secs())
    }
}

/// 有回复状态的会话清单，供运行时观测遍历。
///
/// 与 [`scope_reply_snapshot`] 同一套只读约定：不等会话锁，读得到就报。
/// 数量等于"进程启动以来被回复路径碰过的会话"，几百个量级，够观测用。
pub(crate) async fn known_scopes() -> Vec<ReplyScope> {
    REPLY_STATES.lock().await.keys().copied().collect()
}

/// 读某个会话的回复状态快照。见 [`ReplyStateSnapshot`] 的只读约定。
pub(crate) async fn scope_reply_snapshot(scope: ReplyScope) -> ReplyStateSnapshot {
    let now = Instant::now();
    let states = REPLY_STATES.lock().await;
    let Some(state) = states.get(&scope) else {
        return ReplyStateSnapshot::default();
    };
    let active_secs = state
        .active_since
        .filter(|_| state.active_generation.is_some())
        .map(|since| now.saturating_duration_since(since).as_secs());
    let pending_incoming_expires_in_secs = state
        .pending_incoming
        .as_ref()
        .map(|pending| pending.expires_at.saturating_duration_since(now).as_secs())
        .into_iter()
        .chain(
            state
                .active_incoming
                .iter()
                .map(|pending| pending.expires_at.saturating_duration_since(now).as_secs()),
        )
        .min();
    let oldest_prepared_secs = state
        .pending_outgoing
        .iter()
        .filter(|pending| pending.state == OutgoingState::Prepared)
        .map(|pending| now.saturating_duration_since(pending.prepared_at).as_secs())
        .max();
    ReplyStateSnapshot {
        generation: state.generation,
        conversation_version: state.conversation_version,
        active_secs,
        pending_incoming: usize::from(state.pending_incoming.is_some()),
        active_incoming: state.active_incoming.len(),
        pending_incoming_expires_in_secs,
        prepared_outgoing: state
            .pending_outgoing
            .iter()
            .filter(|pending| pending.state == OutgoingState::Prepared)
            .count(),
        oldest_prepared_secs,
        precommit_armed: state.pending_precommit.is_some(),
        collision_count: state.collisions.len(),
        last_seen_secs: now.saturating_duration_since(state.last_seen).as_secs(),
    }
}

/// Return the current coordination ticket while the caller holds
/// `scope_mutex`. This includes semantic admissions waiting behind a turn
/// whose active handler has just finished; later ingress must not supersede
/// that still-unresolved admission.
pub(crate) async fn active_ticket_locked(scope: ReplyScope) -> Option<ReplyTicket> {
    let states = REPLY_STATES.lock().await;
    let state = states.get(&scope)?;
    if let Some(generation) = state.active_generation
        && generation == state.generation
    {
        return Some(ticket_for_state(scope, state));
    }
    if let Some(pending) = state
        .pending_incoming
        .as_ref()
        .filter(|pending| pending.frozen_token.is_none() && ticket_matches(state, pending.ticket))
    {
        return Some(pending.ticket);
    }
    state
        .active_incoming
        .front()
        .filter(|pending| ticket_matches(state, pending.ticket))
        .map(|pending| pending.ticket)
}

/// Remove all reply-generation state for a scope while its `scope_mutex` is
/// held by the caller. Data erasure uses this after the Core FIFO barrier,
/// because a drained adapter may have recreated state after the first cancel.
pub(crate) async fn clear_reply_state_locked(scope: ReplyScope) -> bool {
    let removed = REPLY_STATES.lock().await.remove(&scope);
    if let Some(mut state) = removed {
        clear_pending_incoming(scope, &mut state);
        true
    } else {
        false
    }
}

/// Stable, process-local fingerprint used to bind a prepared payload to the
/// exact content that reaches the platform adapter.
pub(crate) fn outgoing_fingerprint(content: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

/// Fingerprint a planned action before the platform-specific envelope is
/// available. The idempotency key makes equal bubbles addressable
/// independently (for example, two deliberately repeated messages in one
/// response batch).
pub(crate) fn action_outgoing_fingerprint(content: &str, idempotency_key: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    "yunxi-planned-outgoing-action-v1".hash(&mut hasher);
    content.hash(&mut hasher);
    idempotency_key.hash(&mut hasher);
    hasher.finish()
}

/// Fingerprint the complete platform envelope that will cross the irreversible
/// send boundary. Length and option markers are provided by `Hash`, so fields
/// such as `(content="ab", key="c")` cannot alias `(content="a", key="bc")`
/// through concatenation.
pub(crate) fn contextual_outgoing_fingerprint(
    scope: ReplyScope,
    content: &str,
    reply_to: Option<i64>,
    mention_user_ids: &[i64],
    idempotency_key: Option<&str>,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    "yunxi-outgoing-envelope-v1".hash(&mut hasher);
    scope.hash(&mut hasher);
    content.hash(&mut hasher);
    reply_to.hash(&mut hasher);
    mention_user_ids.hash(&mut hasher);
    idempotency_key.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
pub(crate) async fn prepare_outgoing(
    ticket: ReplyTicket,
    fingerprint: u64,
    source: OutgoingSource,
) -> Option<OutgoingToken> {
    prepare_outgoing_with_semantic_preview(ticket, fingerprint, source, None).await
}

pub(crate) async fn prepare_outgoing_with_semantic_preview(
    ticket: ReplyTicket,
    fingerprint: u64,
    source: OutgoingSource,
    semantic_preview: Option<&str>,
) -> Option<OutgoingToken> {
    let lock = scope_mutex(ticket.scope);
    let _scope_guard = lock.lock().await;
    prepare_outgoing_locked(ticket, fingerprint, source, semantic_preview).await
}

/// Atomically prepare a bounded batch of outgoing envelopes for one ticket.
///
/// A single call may own several `Prepared` tokens for the same ticket; this
/// is intentionally separate from `prepare_outgoing_with_semantic_preview`,
/// whose one-live-token rule protects legacy single-message callers. Capacity,
/// ticket freshness, and duplicate fingerprints are checked before any token
/// is inserted, so callers never observe a partial batch.
pub(crate) async fn prepare_outgoing_batch_with_semantic_preview(
    ticket: ReplyTicket,
    fingerprints: &[u64],
    source: OutgoingSource,
    semantic_preview: Option<&str>,
) -> Option<Vec<OutgoingToken>> {
    let lock = scope_mutex(ticket.scope);
    let _scope_guard = lock.lock().await;
    prepare_outgoing_batch_locked(ticket, fingerprints, source, semantic_preview).await
}

/// Prepare a new proactive envelope only while the conversation is idle.
///
/// The idle check and generation advance share the conversation linearization
/// point with inbound admission. This keeps a scheduler from superseding an
/// active reactive turn; if ingress wins the lock after this function, the
/// normal executive policy can still defer the prepared proactive envelope.
#[cfg(test)]
pub(crate) async fn prepare_proactive_outgoing_if_idle(
    scope: ReplyScope,
    fingerprint: u64,
) -> Option<OutgoingToken> {
    prepare_proactive_outgoing_if_idle_with_semantic_preview(scope, fingerprint, None).await
}

pub(crate) async fn prepare_proactive_outgoing_if_idle_with_semantic_preview(
    scope: ReplyScope,
    fingerprint: u64,
    semantic_preview: Option<&str>,
) -> Option<OutgoingToken> {
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    if has_pending_incoming_locked(scope).await
        || is_active_locked(scope).await
        || prepared_outgoing_source_locked(scope).await.is_some()
    {
        return None;
    }

    let ticket = interrupt_locked(scope).await;
    if !claim_active_locked(ticket).await {
        return None;
    }
    let outgoing = prepare_outgoing_locked(
        ticket,
        fingerprint,
        OutgoingSource::Proactive,
        semantic_preview,
    )
    .await;
    finish_locked(ticket).await;
    outgoing
}

pub(crate) async fn has_pending_incoming_locked(scope: ReplyScope) -> bool {
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&scope) else {
        return false;
    };
    expire_coordination(scope, state, Instant::now());
    state.pending_incoming.is_some() || !state.active_incoming.is_empty()
}

/// Check whether an admission has another unresolved inbound turn ahead of it.
/// The caller must hold `scope_mutex`; the admission's own reservation is
/// deliberately excluded so a first turn can claim its generation normally.
pub(crate) async fn has_other_pending_incoming_locked(
    ticket: ReplyTicket,
    reservation_id: u64,
) -> bool {
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&ticket.scope) else {
        return false;
    };
    expire_coordination(ticket.scope, state, Instant::now());
    state
        .pending_incoming
        .as_ref()
        .is_some_and(|pending| pending.ticket != ticket || pending.reservation_id != reservation_id)
        || state
            .active_incoming
            .iter()
            .any(|pending| pending.ticket != ticket || pending.reservation_id != reservation_id)
}

/// Check whether an inbound admission still blocks the completed ticket from
/// claiming a queued follow-up. The caller must hold `scope_mutex`.
pub(crate) async fn pending_incoming_for_ticket_locked(ticket: ReplyTicket) -> bool {
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&ticket.scope) else {
        return false;
    };
    expire_coordination(ticket.scope, state, Instant::now());
    if !ticket_matches(state, ticket) {
        return false;
    }
    state
        .pending_incoming
        .as_ref()
        .is_some_and(|pending| pending.ticket == ticket)
        || state
            .active_incoming
            .iter()
            .any(|pending| pending.ticket == ticket)
}

/// Wait until all admissions attached to `ticket` resolve, or until the
/// ticket becomes stale. The notifier is process-local and deliberately
/// independent of `ReplyState`, so data-erasure removal also wakes waiters.
pub(crate) async fn wait_for_pending_incoming(ticket: ReplyTicket) -> bool {
    let notifier = scope_notifier(ticket.scope);
    loop {
        // Register before checking state so `notify_waiters` cannot slip
        // between the check and the await without waking this waiter.
        let mut notified = Box::pin(notifier.notified());
        notified.as_mut().enable();
        let remaining = {
            let lock = scope_mutex(ticket.scope);
            let _scope_guard = lock.lock().await;
            let mut states = REPLY_STATES.lock().await;
            let Some(state) = states.get_mut(&ticket.scope) else {
                return false;
            };
            let now = Instant::now();
            expire_coordination(ticket.scope, state, now);
            if !ticket_matches(state, ticket) {
                return false;
            }
            let next_expiry = state
                .pending_incoming
                .as_ref()
                .filter(|pending| pending.ticket == ticket)
                .map(|pending| pending.expires_at)
                .into_iter()
                .chain(
                    state
                        .active_incoming
                        .iter()
                        .filter(|pending| pending.ticket == ticket)
                        .map(|pending| pending.expires_at),
                )
                .min();
            let Some(next_expiry) = next_expiry else {
                return true;
            };
            next_expiry.saturating_duration_since(now)
        };
        let _ = kovi::tokio::time::timeout(remaining, notified).await;
    }
}

async fn prepare_outgoing_locked(
    ticket: ReplyTicket,
    fingerprint: u64,
    source: OutgoingSource,
    semantic_preview: Option<&str>,
) -> Option<OutgoingToken> {
    prepare_outgoing_batch_locked(ticket, &[fingerprint], source, semantic_preview)
        .await
        .and_then(|mut tokens| tokens.pop())
}

async fn prepare_outgoing_batch_locked(
    ticket: ReplyTicket,
    fingerprints: &[u64],
    source: OutgoingSource,
    semantic_preview: Option<&str>,
) -> Option<Vec<OutgoingToken>> {
    if fingerprints.is_empty()
        || fingerprints.len() > MAX_PENDING_OUTGOING_PER_SCOPE
        || fingerprints
            .iter()
            .enumerate()
            .any(|(index, fingerprint)| fingerprints[..index].contains(fingerprint))
    {
        return None;
    }
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&ticket.scope)?;
    prune_outgoing(state);
    if !ticket_matches(state, ticket) || state.active_generation != Some(ticket.generation) {
        return None;
    }
    if state.pending_outgoing.iter().any(|pending| {
        pending.token.ticket == ticket
            && matches!(
                pending.state,
                OutgoingState::Prepared | OutgoingState::Committed
            )
    }) {
        return None;
    }
    make_outgoing_room_for(state, fingerprints.len())?;
    let semantic_preview = semantic_preview.map(bounded_semantic_preview);
    let mut tokens = Vec::with_capacity(fingerprints.len());
    for &fingerprint in fingerprints {
        state.outgoing_sequence = state.outgoing_sequence.wrapping_add(1);
        let token = OutgoingToken {
            ticket,
            fingerprint,
            sequence: state.outgoing_sequence,
        };
        state.pending_outgoing.push_back(PendingOutgoing {
            token,
            effective_fingerprint: fingerprint,
            semantic_preview: semantic_preview.clone(),
            idempotency_key: None,
            source,
            state: OutgoingState::Prepared,
            prepared_at: Instant::now(),
            committed_at: None,
            terminal_at: None,
            collision_reported: false,
            protected_admission: false,
            live_ticket: None,
        });
        tokens.push(token);
    }
    state.last_seen = Instant::now();
    Some(tokens)
}

fn bounded_semantic_preview(content: &str) -> String {
    let mut chars = content.chars();
    let mut preview = chars
        .by_ref()
        .take(MAX_PREPARED_SEMANTIC_PREVIEW_CHARS)
        .collect::<String>();
    if chars.next().is_some() {
        preview.push_str("\n[truncated]");
    }
    preview
}

/// The only transition into the irreversible side-effect region. The caller
/// must resolve and authorize its destination before calling this function and
/// must perform the network request only after this function releases the
/// conversation lock.
#[cfg(test)]
pub(crate) async fn commit_outgoing(token: OutgoingToken) -> bool {
    commit_outgoing_with_context(token, token.fingerprint, None)
        .await
        .is_ok()
}

#[cfg(test)]
async fn commit_outgoing_with_context(
    token: OutgoingToken,
    effective_fingerprint: u64,
    idempotency_key: Option<&str>,
) -> Result<(), OutgoingCommitRejection> {
    let mut prepared = begin_outgoing_commit(token).await?;
    prepared
        .commit_state(effective_fingerprint, idempotency_key)
        .await
        .map(|_| ())
}

fn commit_ticket(pending: &PendingOutgoing) -> ReplyTicket {
    pending.live_ticket.unwrap_or(pending.token.ticket)
}

fn prepared_commit_ticket(state: &ReplyState, token: OutgoingToken) -> Option<ReplyTicket> {
    state
        .pending_outgoing
        .iter()
        .find(|pending| pending.token == token && pending.state == OutgoingState::Prepared)
        .map(commit_ticket)
}

/// 把正在提交的这条，以及同一张原始票据上还没发出去的回复气泡，标成必办准入。
///
/// 只在原 token 仍是 `Prepared` 时动手：已经作废的提交不能把同代的其它气泡
/// 一起变成换代也取消不掉的状态。身份保持不变，所以等待中的提交方下一次
/// 换代仍能按手里的 token 找到它。
fn protect_admitted_replies(state: &mut ReplyState, original: OutgoingToken) {
    let original_ready = state
        .pending_outgoing
        .iter()
        .any(|pending| pending.token == original && pending.state == OutgoingState::Prepared);
    if !original_ready {
        return;
    }
    for pending in &mut state.pending_outgoing {
        if pending.state != OutgoingState::Prepared {
            continue;
        }
        if pending.token == original
            || (pending.source == OutgoingSource::Reply && pending.token.ticket == original.ticket)
        {
            pending.protected_admission = true;
        }
    }
}

/// Wait for any earlier semantic admission before pinning the token for final
/// route and authorization checks.
///
/// Host 串行路径上的 `active_incoming` 可以在 Core 回合之外被语义判定释放，
/// 所以这里等它不会和 Core 的 FIFO 互锁。接续合批 / 显式 batch 若把同一条
/// 预留带进 Core 队列，预留的释放就排在正在等它的回合后面——2026-10-21
/// 群 784469488 就是这样卡死的。那些路径必须先交还预留
/// （`detach_active_reservation_for_core_fifo`）。
pub(crate) async fn begin_outgoing_commit(
    token: OutgoingToken,
) -> Result<PreparedOutgoingCommit, OutgoingCommitRejection> {
    begin_outgoing_commit_inner(token, false).await
}

/// 必办 / 本轮产出的提交。语义换代时改挂当前票据，不把已经生成的回复静默丢掉。
///
/// 不能在这里拆掉 `active_incoming`：后续回合还靠那条预留做语义判定，拆掉之后
/// `refine_current_incoming` 会当成准入过期，跟进本身被丢掉。#83 的 FIFO 交还
/// 仍然只发生在进 Core 队列之前；这条路径覆盖 Host 改写 / 合并。
pub(crate) async fn begin_protected_outgoing_commit(
    token: OutgoingToken,
) -> Result<PreparedOutgoingCommit, OutgoingCommitRejection> {
    begin_outgoing_commit_inner(token, true).await
}

async fn begin_outgoing_commit_inner(
    token: OutgoingToken,
    protect: bool,
) -> Result<PreparedOutgoingCommit, OutgoingCommitRejection> {
    loop {
        let wait = {
            let lock = scope_mutex(token.ticket.scope);
            let _scope_guard = lock.lock().await;
            let mut states = REPLY_STATES.lock().await;
            let Some(state) = states.get_mut(&token.ticket.scope) else {
                return Err(OutgoingCommitRejection::Stale);
            };
            let now = Instant::now();
            expire_coordination(token.ticket.scope, state, now);
            let Some(live) = prepared_commit_ticket(state, token) else {
                supersede_prepared(state, token);
                return Err(OutgoingCommitRejection::Stale);
            };
            if !ticket_matches(state, live) {
                supersede_prepared(state, token);
                return Err(OutgoingCommitRejection::Stale);
            }
            let waiting_on_incoming = state
                .pending_incoming
                .as_ref()
                .is_some_and(|incoming| incoming.frozen_token == Some(token))
                || state
                    .active_incoming
                    .iter()
                    .any(|incoming| incoming.ticket == live);
            if !waiting_on_incoming && state.pending_precommit.is_some() {
                // 别人占着预提交时保持原行为：这次提交失败，但不把信封标成
                // 必办。标了的话，这次已经失败的回复会在下一次语义换代里被改挂，
                // 占着队列却再也发不出去。
                return Err(OutgoingCommitRejection::Stale);
            }
            if protect {
                protect_admitted_replies(state, token);
            }
            if let Some(incoming) = state
                .pending_incoming
                .as_ref()
                .filter(|incoming| incoming.frozen_token == Some(token))
            {
                Some((
                    "pending_incoming",
                    live.generation(),
                    incoming.reservation_id,
                    incoming.resolved.subscribe(),
                    incoming.expires_at.saturating_duration_since(now),
                ))
            } else if let Some(incoming) = state
                .active_incoming
                .iter()
                .find(|incoming| incoming.ticket == live)
            {
                Some((
                    "active_incoming",
                    live.generation(),
                    incoming.reservation_id,
                    incoming.resolved.subscribe(),
                    incoming.expires_at.saturating_duration_since(now),
                ))
            } else {
                state.pending_precommit = Some(PendingPrecommit {
                    token,
                    expires_at: now + PRECOMMIT_VALIDATION_LEASE,
                });
                state.last_seen = now;
                return Ok(PreparedOutgoingCommit { token: Some(token) });
            }
        };
        if let Some((blocker, generation, reservation_id, mut resolved, remaining)) = wait
            && !*resolved.borrow()
        {
            kovi::log::info!(
                "Yunxi 出站提交在等准入: scope={:?} generation={} blocker={blocker} reservation_id={reservation_id} remaining_ms={}",
                token.ticket.scope(),
                generation,
                remaining.as_millis(),
            );
            let _ = kovi::tokio::time::timeout(remaining, resolved.changed()).await;
        }
    }
}

/// 把手上的预提交租约从现在起重新计时（见 [`PreparedOutgoingCommit::renew`]）。
///
/// 只续**自己那一条**：token 不匹配（被新消息顶掉、已被换代回收）时返回 `false`，
/// 调用方据此放弃，不去动别人的状态。
async fn renew_precommit(token: OutgoingToken) -> bool {
    let lock = scope_mutex(token.ticket.scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&token.ticket.scope) else {
        return false;
    };
    let now = Instant::now();
    expire_coordination(token.ticket.scope, state, now);
    let Some(pending_index) = state
        .pending_outgoing
        .iter()
        .position(|pending| pending.token == token && pending.state == OutgoingState::Prepared)
    else {
        return false;
    };
    let live = commit_ticket(&state.pending_outgoing[pending_index]);
    let protected = state.pending_outgoing[pending_index].protected_admission;
    if !ticket_matches(state, live) {
        return false;
    }
    match state.pending_precommit {
        Some(precommit) if precommit.token != token => false,
        Some(_) => {
            let Some(precommit) = state.pending_precommit.as_mut() else {
                return false;
            };
            precommit.expires_at = now + PRECOMMIT_VALIDATION_LEASE;
            state.last_seen = now;
            true
        }
        // 保留活跃预留的换代会清掉租约。必办回复还在，就把租约重新挂上，
        // 否则路由重校验会记 `outgoing_superseded_before_route_revalidation`。
        None if protected => {
            state.pending_precommit = Some(PendingPrecommit {
                token,
                expires_at: now + PRECOMMIT_VALIDATION_LEASE,
            });
            state.last_seen = now;
            true
        }
        None => false,
    }
}

async fn commit_prevalidated_outgoing(
    token: OutgoingToken,
    effective_fingerprint: u64,
    idempotency_key: Option<&str>,
) -> Result<(), OutgoingCommitRejection> {
    let lock = scope_mutex(token.ticket.scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&token.ticket.scope) else {
        return Err(OutgoingCommitRejection::Stale);
    };
    expire_coordination(token.ticket.scope, state, Instant::now());
    let Some(pending_index) = state
        .pending_outgoing
        .iter()
        .position(|pending| pending.token == token && pending.state == OutgoingState::Prepared)
    else {
        return Err(OutgoingCommitRejection::Stale);
    };
    let live = commit_ticket(&state.pending_outgoing[pending_index]);
    let protected = state.pending_outgoing[pending_index].protected_admission;
    if !ticket_matches(state, live) {
        supersede_prepared(state, token);
        return Err(OutgoingCommitRejection::Stale);
    }
    match state.pending_precommit {
        Some(precommit) if precommit.token != token => {
            supersede_prepared(state, token);
            return Err(OutgoingCommitRejection::Stale);
        }
        Some(_) => {}
        // 见 `renew_precommit`：换代清掉的租约对必办回复不是作废。
        None if protected => {}
        None => {
            supersede_prepared(state, token);
            return Err(OutgoingCommitRejection::Stale);
        }
    }
    if let Some(idempotency_key) = idempotency_key
        && state
            .pending_outgoing
            .iter()
            .enumerate()
            .any(|(index, pending)| {
                index != pending_index
                    && pending.idempotency_key.as_deref() == Some(idempotency_key)
                    && matches!(
                        pending.state,
                        OutgoingState::Committed | OutgoingState::Sent | OutgoingState::Unknown
                    )
            })
    {
        let pending = &mut state.pending_outgoing[pending_index];
        pending.state = OutgoingState::Cancelled;
        pending.terminal_at = Some(Instant::now());
        state.pending_precommit = None;
        return Err(OutgoingCommitRejection::DuplicateIdempotency);
    }
    let pending = &mut state.pending_outgoing[pending_index];
    pending.state = OutgoingState::Committed;
    pending.effective_fingerprint = effective_fingerprint;
    pending.idempotency_key = idempotency_key.map(ToOwned::to_owned);
    pending.committed_at = Some(Instant::now());
    state.pending_precommit = None;
    state.last_seen = Instant::now();
    schedule_committed_expiry(token);
    Ok(())
}

#[cfg(test)]
pub(crate) async fn commit_outgoing_guard(token: OutgoingToken) -> Option<CommittedOutgoing> {
    commit_outgoing(token)
        .await
        .then_some(CommittedOutgoing { token: Some(token) })
}

#[cfg(test)]
pub(crate) async fn commit_outgoing_guard_with_context(
    token: OutgoingToken,
    effective_fingerprint: u64,
    idempotency_key: Option<&str>,
) -> Result<CommittedOutgoing, OutgoingCommitRejection> {
    begin_outgoing_commit(token)
        .await?
        .commit(effective_fingerprint, idempotency_key)
        .await
}

pub(crate) async fn find_prepared_outgoing(
    scope: ReplyScope,
    fingerprint: u64,
) -> Option<(OutgoingToken, OutgoingSource)> {
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&scope)?;
    prune_outgoing(state);
    state
        .pending_outgoing
        .iter()
        .rev()
        .find(|pending| {
            pending.state == OutgoingState::Prepared
                && pending.token.fingerprint == fingerprint
                && ticket_matches(state, pending.token.ticket)
        })
        .map(|pending| (pending.token, pending.source))
}

/// Find a prepared action without requiring the live platform route. Runtime
/// cleanup uses the planned action fingerprint, which is globally addressable
/// by its idempotency key even when identity or route resolution is degraded.
pub(crate) async fn find_prepared_outgoing_by_fingerprint(
    fingerprint: u64,
) -> Option<(OutgoingToken, OutgoingSource)> {
    let mut states = REPLY_STATES.lock().await;
    for state in states.values_mut() {
        prune_outgoing(state);
        if let Some(pending) = state.pending_outgoing.iter().rev().find(|pending| {
            pending.state == OutgoingState::Prepared
                && pending.token.fingerprint == fingerprint
                && ticket_matches(state, pending.token.ticket)
        }) {
            return Some((pending.token, pending.source));
        }
    }
    None
}

/// Inspect the source of the current prepared envelope while the caller holds
/// `scope_mutex`. Semantic admission must use this authoritative value instead
/// of trusting a source label supplied by an ingress caller.
pub(crate) async fn prepared_outgoing_source_locked(scope: ReplyScope) -> Option<OutgoingSource> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&scope)?;
    prune_outgoing(state);
    state
        .pending_outgoing
        .iter()
        .rev()
        .find(|pending| {
            pending.state == OutgoingState::Prepared && ticket_matches(state, pending.token.ticket)
        })
        .map(|pending| pending.source)
}

/// Inspect the source only when the exact frozen envelope is still Prepared.
/// A replacement on the same ticket must never inherit an older admission's
/// semantic decision.
pub(crate) async fn prepared_outgoing_source_for_token_locked(
    token: OutgoingToken,
) -> Option<OutgoingSource> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&token.ticket.scope)?;
    prune_outgoing(state);
    if !ticket_matches(state, token.ticket) {
        return None;
    }
    state
        .pending_outgoing
        .iter()
        .find(|pending| pending.token == token && pending.state == OutgoingState::Prepared)
        .map(|pending| pending.source)
}

/// Return model context only for the exact envelope held by the current
/// inbound reservation. Callers must hold `scope_mutex` while using it.
pub(crate) async fn prepared_semantic_preview_for_token_locked(
    token: OutgoingToken,
) -> Option<String> {
    let mut states = REPLY_STATES.lock().await;
    let state = states.get_mut(&token.ticket.scope)?;
    prune_outgoing(state);
    if !ticket_matches(state, token.ticket) {
        return None;
    }
    state
        .pending_outgoing
        .iter()
        .find(|pending| pending.token == token && pending.state == OutgoingState::Prepared)
        .and_then(|pending| pending.semantic_preview.clone())
}

/// Cancel only a current prepared proactive envelope without advancing the
/// conversation generation. A direct reply can then be queued or claimed by
/// the normal coalescing path, while an incorrectly classified ingress cannot
/// cancel a prepared reactive reply.
pub(crate) async fn cancel_prepared_proactive_locked(scope: ReplyScope) -> bool {
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&scope) else {
        return false;
    };
    prune_outgoing(state);
    let generation = state.generation;
    let conversation_version = state.conversation_version;
    let now = Instant::now();
    let mut cancelled = false;
    for pending in &mut state.pending_outgoing {
        if pending.state == OutgoingState::Prepared
            && pending.source == OutgoingSource::Proactive
            && pending.token.ticket.generation == generation
            && pending.token.ticket.conversation_version == conversation_version
        {
            pending.state = OutgoingState::Cancelled;
            pending.terminal_at = Some(now);
            cancelled = true;
        }
    }
    if cancelled {
        state.last_seen = now;
    }
    cancelled
}

#[cfg(test)]
pub(crate) async fn mark_outgoing_sent(token: OutgoingToken) {
    finish_outgoing(token, OutgoingState::Sent).await;
}

pub(crate) async fn mark_outgoing_failed(token: OutgoingToken) {
    finish_outgoing(token, OutgoingState::Cancelled).await;
}

async fn finish_outgoing(token: OutgoingToken, terminal: OutgoingState) {
    let lock = scope_mutex(token.ticket.scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&token.ticket.scope) else {
        return;
    };
    if state
        .pending_precommit
        .is_some_and(|pending| pending.token == token)
    {
        state.pending_precommit = None;
    }
    if let Some(pending) = state
        .pending_outgoing
        .iter_mut()
        .find(|pending| pending.token == token)
        && matches!(
            pending.state,
            OutgoingState::Prepared | OutgoingState::Committed
        )
    {
        pending.state = terminal;
        pending.terminal_at = Some(Instant::now());
    }
    state.last_seen = Instant::now();
    prune_outgoing(state);
}

fn schedule_committed_expiry(token: OutgoingToken) {
    let Ok(runtime) = kovi::tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        kovi::tokio::time::sleep(COMMITTED_OUTGOING_LEASE).await;
        expire_committed_outgoing(token).await;
    });
}

async fn expire_committed_outgoing(token: OutgoingToken) {
    let lock = scope_mutex(token.ticket.scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&token.ticket.scope) else {
        return;
    };
    if let Some(pending) = state
        .pending_outgoing
        .iter_mut()
        .find(|pending| pending.token == token && pending.state == OutgoingState::Committed)
    {
        pending.state = OutgoingState::Unknown;
        pending.terminal_at = Some(Instant::now());
    }
    state.last_seen = Instant::now();
    prune_outgoing(state);
}

pub(crate) async fn take_message_collisions(scope: ReplyScope) -> Vec<MessageCollision> {
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&scope) else {
        return Vec::new();
    };
    state.collisions.drain(..).collect()
}

/// Restore collision observations that could not cross the Core queue. The
/// scope must still exist; data erasure wins over restoring stale telemetry.
pub(crate) async fn restore_message_collisions(
    scope: ReplyScope,
    collisions: Vec<MessageCollision>,
) -> usize {
    if collisions.is_empty() {
        return 0;
    }
    let lock = scope_mutex(scope);
    let _scope_guard = lock.lock().await;
    let mut states = REPLY_STATES.lock().await;
    let Some(state) = states.get_mut(&scope) else {
        return 0;
    };
    let mut restored = 0;
    for collision in collisions.into_iter().rev() {
        if state.collisions.contains(&collision) {
            continue;
        }
        if state.collisions.len() == MAX_COLLISIONS_PER_SCOPE {
            state.collisions.pop_back();
        }
        state.collisions.push_front(collision);
        restored += 1;
    }
    state.last_seen = Instant::now();
    restored
}

fn advance_generation(
    scope: ReplyScope,
    state: &mut ReplyState,
    prepared_terminal: OutgoingState,
) -> ReplyTicket {
    advance_generation_with_active(scope, state, prepared_terminal, false)
}

/// Advance a generation while retaining unresolved active admissions. This is
/// used only after the FIFO-front admission has explicitly chosen Rewrite or
/// Merge; all later reservations are rebound to the successor ticket instead
/// of being discarded as stale.
fn advance_generation_preserving_active(
    scope: ReplyScope,
    state: &mut ReplyState,
    prepared_terminal: OutgoingState,
) -> ReplyTicket {
    advance_generation_with_active(scope, state, prepared_terminal, true)
}

fn advance_generation_with_active(
    scope: ReplyScope,
    state: &mut ReplyState,
    prepared_terminal: OutgoingState,
    preserve_active: bool,
) -> ReplyTicket {
    let now = Instant::now();
    if preserve_active {
        if let Some(incoming) = state.pending_incoming.take() {
            incoming.resolved.send_replace(true);
            scope_notifier(scope).notify_waiters();
        }
    } else {
        clear_pending_incoming(scope, state);
    }
    state.pending_precommit = None;
    for pending in &mut state.pending_outgoing {
        // **必须执行的出站不被换代取消**：提醒/任务投递/系统告知即使此刻有新的入站，
        // 也要照发（它自己另有投递侧的重试与超时预算）。
        if pending.source.is_must_execute() {
            continue;
        }
        match pending.state {
            OutgoingState::Prepared => {
                // 必办回复已经在等准入。保留活跃预留的换代（改写 / 合并）把后面的
                // 回合挂到下一代，这条回复改挂同一张票据继续发。硬打断不走这里。
                if preserve_active && pending.protected_admission {
                    continue;
                }
                pending.state = prepared_terminal;
                pending.terminal_at = Some(now);
            }
            OutgoingState::Committed | OutgoingState::Sent | OutgoingState::Unknown => {
                if !pending.collision_reported
                    && pending.committed_at.is_some_and(|committed_at| {
                        now.duration_since(committed_at) <= MESSAGE_COLLISION_WINDOW
                    })
                {
                    if state.collisions.len() == MAX_COLLISIONS_PER_SCOPE {
                        state.collisions.pop_front();
                    }
                    state.collisions.push_back(MessageCollision {
                        scope,
                        outgoing_generation: pending.token.ticket.generation,
                        conversation_version: pending.token.ticket.conversation_version,
                        fingerprint: pending.effective_fingerprint,
                        source: pending.source,
                    });
                    pending.collision_reported = true;
                }
            }
            OutgoingState::Cancelled | OutgoingState::Superseded => {}
        }
    }
    state.generation = state.generation.wrapping_add(1);
    state.conversation_version = state.conversation_version.wrapping_add(1);
    state.active_generation = None;
    state.active_since = None;
    state.last_seen = now;
    scope_notifier(scope).notify_waiters();
    prune_outgoing(state);
    let next = ticket_for_state(scope, state);
    if preserve_active {
        let mut requeued = 0usize;
        for pending in &mut state.pending_outgoing {
            if pending.protected_admission && pending.state == OutgoingState::Prepared {
                pending.live_ticket = Some(next);
                requeued += 1;
            }
        }
        if requeued > 0 {
            kovi::log::info!(
                "Yunxi 必办出站换代后改挂当前票据: scope={:?} generation={} count={requeued} action=requeue",
                scope,
                next.generation(),
            );
        }
        for incoming in &mut state.active_incoming {
            incoming.ticket = next;
        }
    }
    next
}

fn clear_pending_incoming(scope: ReplyScope, state: &mut ReplyState) {
    let mut cleared = false;
    if let Some(incoming) = state.pending_incoming.take() {
        incoming.resolved.send_replace(true);
        cleared = true;
    }
    for incoming in state.active_incoming.drain(..) {
        incoming.resolved.send_replace(true);
        cleared = true;
    }
    if cleared {
        scope_notifier(scope).notify_waiters();
    }
}

fn expire_coordination(scope: ReplyScope, state: &mut ReplyState, now: Instant) {
    let expired_incoming = state
        .pending_incoming
        .as_ref()
        .is_some_and(|pending| pending.expires_at <= now);
    if expired_incoming && let Some(incoming) = state.pending_incoming.take() {
        incoming.resolved.send_replace(true);
        scope_notifier(scope).notify_waiters();
        let frozen_token_is_current = incoming.frozen_token.is_some_and(|token| {
            ticket_matches(state, incoming.ticket)
                && state.pending_outgoing.iter().any(|pending| {
                    pending.token == token && pending.state == OutgoingState::Prepared
                })
        });
        if frozen_token_is_current {
            advance_generation(scope, state, incoming.fail_closed_terminal);
        }
    }

    // Remove only expired active admissions. Expiration is a lease cleanup,
    // not evidence that the in-flight reply became meaningless; therefore it
    // must never advance the generation or cancel a still-valid reply.
    let mut active_incoming_expired = false;
    let mut retained_active_incoming = VecDeque::with_capacity(state.active_incoming.len());
    while let Some(incoming) = state.active_incoming.pop_front() {
        if incoming.expires_at <= now {
            incoming.resolved.send_replace(true);
            active_incoming_expired = true;
        } else {
            retained_active_incoming.push_back(incoming);
        }
    }
    state.active_incoming = retained_active_incoming;
    if active_incoming_expired {
        state.last_seen = now;
        scope_notifier(scope).notify_waiters();
    }

    let expired_precommit = state
        .pending_precommit
        .is_some_and(|pending| pending.expires_at <= now);
    if expired_precommit && let Some(precommit) = state.pending_precommit.take() {
        // 预提交校验超时会**取消**这条已准备好的可见回复：这是刻意的 fail-closed——
        // 校验没跑完就不能发出去，而"进程死在校验中间"也必须能自愈，否则这条
        // precommit 会一直卡住该会话后续的 prepare。代价是"活着的但很慢"也会被取消，
        // 所以必须留下痕迹：以前这里全程无日志，与"被新消息顶掉"完全无法区分。
        let cancelled = state
            .pending_outgoing
            .iter_mut()
            .find(|pending| {
                pending.token == precommit.token && pending.state == OutgoingState::Prepared
            })
            .map(|pending| {
                pending.state = OutgoingState::Cancelled;
                pending.terminal_at = Some(now);
            })
            .is_some();
        if cancelled {
            eprintln!(
                "[WARN] 预提交校验超过 {} 秒未完成，已取消这条可见回复 (会话: {:?})；                 若反复出现，说明校验路径（身份/路由查询）比租约还慢",
                PRECOMMIT_VALIDATION_LEASE.as_secs(),
                precommit.token.ticket.scope()
            );
        }
        state.last_seen = now;
    }
}

fn ticket_matches(state: &ReplyState, ticket: ReplyTicket) -> bool {
    state.scope_epoch == ticket.scope_epoch
        && state.generation == ticket.generation
        && state.conversation_version == ticket.conversation_version
}

fn supersede_prepared(state: &mut ReplyState, token: OutgoingToken) {
    if let Some(pending) = state
        .pending_outgoing
        .iter_mut()
        .find(|pending| pending.token == token && pending.state == OutgoingState::Prepared)
    {
        pending.state = OutgoingState::Superseded;
        pending.terminal_at = Some(Instant::now());
    }
}

/// Reserve capacity for `additional` entries without mutating the queue when
/// there are not enough terminal records to evict. This all-or-none preflight
/// is important for multi-message replies: a failed second bubble must not
/// leave the first bubble armed for delivery.
fn make_outgoing_room_for(state: &mut ReplyState, additional: usize) -> Option<()> {
    if additional == 0 || additional > MAX_PENDING_OUTGOING_PER_SCOPE {
        return None;
    }
    let now = Instant::now();
    let required_removals = state
        .pending_outgoing
        .len()
        .saturating_add(additional)
        .saturating_sub(MAX_PENDING_OUTGOING_PER_SCOPE);
    if required_removals == 0 {
        return Some(());
    }
    if state
        .pending_outgoing
        .iter()
        .filter(|pending| outgoing_is_evictable(pending, now))
        .count()
        < required_removals
    {
        return None;
    }
    for _ in 0..required_removals {
        // 最旧的先走：`terminal_at` 早说明它离"还可能被当成重复"最远。
        let removable = state
            .pending_outgoing
            .iter()
            .enumerate()
            .filter(|(_, pending)| outgoing_is_evictable(pending, now))
            .min_by_key(|(index, pending)| (pending.terminal_at.unwrap_or(now), *index))
            .map(|(index, _)| index)?;
        state.pending_outgoing.remove(removable);
    }
    Some(())
}

/// 这个出站记录能不能为了腾地方而被丢掉。
///
/// `Prepared` / `Committed` 不能：它们代表"已经准备好、可能已经发出"的东西，丢一条
/// 就等于让一条可见回复凭空消失（或让去重失效）。
///
/// `Unknown`（结果不确定）**过了碰撞窗口就该可以淘汰**。它需要留下的理由只有一个：
/// 短时间内别把同一条消息重复发出去——那是 [`MESSAGE_COLLISION_WINDOW`]（3 秒）。
/// 而 [`OUTGOING_UNKNOWN_RETENTION`] 是"保留观察"的长度（1 小时）。以前两者混为一谈，
/// 于是 16 格被 Unknown 占满之后 `make_outgoing_room_for` 恒返回 `None`，该会话的
/// **每一批**可见回复都被整批拒绝（`message_actions` 直接 break）：网络抖动 16 次
/// 就能让一个群最长哑一小时。这里给一个远大于碰撞窗口、又远小于保留期的安全余量。
fn outgoing_is_evictable(pending: &PendingOutgoing, now: Instant) -> bool {
    match pending.state {
        OutgoingState::Prepared | OutgoingState::Committed => false,
        OutgoingState::Unknown => pending
            .terminal_at
            .is_none_or(|terminal_at| now.duration_since(terminal_at) >= UNKNOWN_EVICTION_GRACE),
        OutgoingState::Sent | OutgoingState::Cancelled | OutgoingState::Superseded => true,
    }
}

/// `Prepared` 的租约：过了这么久还没人 commit，就当成孤儿。
///
/// 内容准备好之后本该很快 commit（预提交校验只有 30 秒租约、发送各阶段也都有超时）。
/// 但调用方提前返回、任务被取消、`Drop` 里那次 spawn 因为 runtime 正在关闭而没跑起来，
/// 都会留下一条**永远不会被 commit 也不会被取消**的 `Prepared`。以前 `retain` 无条件
/// 保留它：占着一格不可淘汰的容量、卡住同一 ticket 的后续 prepare，而且 `prune_states`
/// 也因此永远认为这个会话"在途"，整份 `ReplyState`（含它的 outgoing 列表）不回收。
const PREPARED_OUTGOING_LEASE: Duration = Duration::from_secs(5 * 60);

fn prune_outgoing(state: &mut ReplyState) {
    let now = Instant::now();
    for pending in &mut state.pending_outgoing {
        if pending.state == OutgoingState::Committed
            && pending.committed_at.is_some_and(|committed_at| {
                now.duration_since(committed_at) >= COMMITTED_OUTGOING_LEASE
            })
        {
            pending.state = OutgoingState::Unknown;
            pending.terminal_at = Some(now);
        }
        // 孤儿 `Prepared` 转成 `Unknown`：迟到的 commit 会照旧被拒（`Stale`），但容量、
        // 后续 prepare 与整份状态的回收都不再被它永久占住。
        if pending.state == OutgoingState::Prepared
            && now.duration_since(pending.prepared_at) >= PREPARED_OUTGOING_LEASE
        {
            pending.state = OutgoingState::Unknown;
            pending.terminal_at = Some(now);
        }
    }
    state
        .pending_outgoing
        .retain(|pending| match pending.state {
            OutgoingState::Prepared | OutgoingState::Committed => true,
            OutgoingState::Unknown => pending.terminal_at.is_some_and(|terminal_at| {
                now.duration_since(terminal_at) < OUTGOING_UNKNOWN_RETENTION
            }),
            OutgoingState::Sent | OutgoingState::Cancelled | OutgoingState::Superseded => {
                pending.terminal_at.is_some_and(|terminal_at| {
                    now.duration_since(terminal_at) < OUTGOING_TERMINAL_RETENTION
                })
            }
        });
}

fn prune_states(states: &mut HashMap<ReplyScope, ReplyState>) {
    if states.len() <= 2_048 {
        return;
    }
    states.retain(|_, state| {
        state.active_generation.is_some()
            || state.pending_incoming.is_some()
            || !state.active_incoming.is_empty()
            || state.pending_precommit.is_some()
            || state.pending_outgoing.iter().any(|pending| {
                matches!(
                    pending.state,
                    OutgoingState::Prepared | OutgoingState::Committed
                )
            })
            || state.last_seen.elapsed() < Duration::from_secs(60 * 60)
    });
}

#[cfg(test)]
pub(crate) async fn test_outgoing_state(token: OutgoingToken) -> Option<OutgoingState> {
    REPLY_STATES
        .lock()
        .await
        .get(&token.ticket.scope)
        .and_then(|state| {
            state
                .pending_outgoing
                .iter()
                .find(|pending| pending.token == token)
                .map(|pending| pending.state)
        })
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_ACTIVE_INCOMING_PER_SCOPE, MAX_PENDING_OUTGOING_PER_SCOPE, OutgoingCommitRejection,
        OutgoingSource, OutgoingState, OutgoingToken, PendingOutgoing, REPLY_STATES, ReplyScope,
        ReplyState, ReplyTicket, UNKNOWN_EVICTION_GRACE, action_outgoing_fingerprint,
        cancel_locked, cancel_prepared_proactive_locked, claim_follow_up, clear_reply_state_locked,
        commit_outgoing, commit_outgoing_guard, commit_outgoing_guard_with_context,
        contextual_outgoing_fingerprint, current_ticket, find_prepared_outgoing,
        find_prepared_outgoing_by_fingerprint, finish, interrupt, interrupt_if_current, is_active,
        is_current, make_outgoing_room_for, mark_active, mark_outgoing_failed, mark_outgoing_sent,
        outgoing_fingerprint, outgoing_is_evictable, pending_incoming_for_ticket_locked,
        prepare_outgoing, prepare_outgoing_batch_with_semantic_preview,
        prepare_proactive_outgoing_if_idle, prepared_outgoing_source_locked, reclaim_generation,
        reclaim_must_handle_ticket, release_active_incoming, release_incoming_locked,
        reserve_active_incoming_locked, reserve_incoming_locked, scope_mutex, scope_reply_snapshot,
        take_message_collisions, try_freeze_prepared_for_incoming_locked,
        wait_for_pending_incoming,
    };
    use std::time::Duration;

    async fn outgoing_state(token: OutgoingToken) -> Option<OutgoingState> {
        REPLY_STATES
            .lock()
            .await
            .get(&token.ticket.scope)
            .and_then(|state| {
                state
                    .pending_outgoing
                    .iter()
                    .find(|pending| pending.token == token)
                    .map(|pending| pending.state)
            })
    }

    async fn wait_for_outgoing_state(token: OutgoingToken, expected: OutgoingState) {
        let wait = kovi::tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if outgoing_state(token).await == Some(expected) {
                    break;
                }
                kovi::tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await;
        if wait.is_err() {
            assert_eq!(outgoing_state(token).await, Some(expected));
        }
    }

    fn outgoing_in(
        state: OutgoingState,
        terminal_at: Option<std::time::Instant>,
    ) -> PendingOutgoing {
        outgoing_from(OutgoingSource::Reply, state, terminal_at)
    }

    fn outgoing_from(
        source: OutgoingSource,
        state: OutgoingState,
        terminal_at: Option<std::time::Instant>,
    ) -> PendingOutgoing {
        PendingOutgoing {
            token: OutgoingToken {
                ticket: ReplyTicket {
                    scope: ReplyScope::Group(1),
                    scope_epoch: 1,
                    generation: 1,
                    conversation_version: 1,
                },
                fingerprint: 7,
                sequence: 1,
            },
            effective_fingerprint: 7,
            semantic_preview: None,
            idempotency_key: None,
            source,
            state,
            prepared_at: std::time::Instant::now(),
            committed_at: None,
            terminal_at,
            collision_reported: false,
            protected_admission: false,
            live_ticket: None,
        }
    }

    /// **必须执行的出站不被换代取消**：提醒/任务投递/系统告知即使此刻有新的入站也要发。
    ///
    /// 以前宿主只有 `{Reply, Proactive}` 两种来源，提醒只能按主动消息发出去——会话一忙就被
    /// 取消或推迟，"必须执行"只是 Core 里一个没人用的声明（台账 §20.3 F2）。
    #[test]
    fn generation_advance_never_cancels_a_must_execute_outgoing() {
        let now = std::time::Instant::now();
        // 换代时调用方给的终态（`interrupt_locked` 给的是 `Superseded`）；关键是
        // **必须执行的来源不受它影响**。
        for (source, expected_after) in [
            (OutgoingSource::Reply, OutgoingState::Superseded),
            (OutgoingSource::Proactive, OutgoingState::Superseded),
            (OutgoingSource::Reminder, OutgoingState::Prepared),
            (OutgoingSource::TaskDelivery, OutgoingState::Prepared),
            (OutgoingSource::System, OutgoingState::Prepared),
        ] {
            let mut state = ReplyState {
                pending_outgoing: vec![outgoing_from(source, OutgoingState::Prepared, None)].into(),
                ..ReplyState::default()
            };
            super::advance_generation(ReplyScope::Group(1), &mut state, OutgoingState::Superseded);
            assert_eq!(
                state.pending_outgoing[0].state, expected_after,
                "{source:?} 换代之后的状态不对"
            );
            assert_eq!(
                state.pending_outgoing[0].state == OutgoingState::Prepared,
                source.is_must_execute(),
                "只有必须执行的来源能活过一次换代"
            );
            let _ = now;
        }
    }

    #[test]
    fn unknown_outgoing_records_must_not_wedge_the_reply_queue() {
        // 线上形态：网络抖动让一批回复落在 Unknown 上。它们以前和 Prepared/Committed
        // 一样不可淘汰，16 格占满后 `make_outgoing_room_for` 恒返回 None，该会话的
        // 每一批可见回复都被整批拒绝——用户看到的是"她突然不说话了"，最长一小时。
        let now = std::time::Instant::now();
        assert!(
            !outgoing_is_evictable(&outgoing_in(OutgoingState::Prepared, None), now),
            "Prepared 不能丢：那是已经准备好的可见回复"
        );
        assert!(
            !outgoing_is_evictable(&outgoing_in(OutgoingState::Committed, None), now),
            "Committed 不能丢：丢掉会让去重失效、可能重复发送"
        );
        assert!(
            !outgoing_is_evictable(&outgoing_in(OutgoingState::Unknown, Some(now)), now),
            "刚变成 Unknown 的还要参与碰撞窗口"
        );
        let stale = now - (UNKNOWN_EVICTION_GRACE + Duration::from_secs(1));
        assert!(
            outgoing_is_evictable(&outgoing_in(OutgoingState::Unknown, Some(stale)), now),
            "过了碰撞窗口的 Unknown 必须能被淘汰，否则队列会被锁死"
        );
        assert!(outgoing_is_evictable(
            &outgoing_in(OutgoingState::Sent, Some(now)),
            now
        ));
        assert!(outgoing_is_evictable(
            &outgoing_in(OutgoingState::Cancelled, Some(now)),
            now
        ));

        // 满队列 + 一批新 Unknown 的极端形态：老的可以被淘汰，新的不行。
        let mut state = ReplyState {
            pending_outgoing: (0..MAX_PENDING_OUTGOING_PER_SCOPE)
                .map(|_| outgoing_in(OutgoingState::Unknown, Some(stale)))
                .collect(),
            ..ReplyState::default()
        };
        assert_eq!(make_outgoing_room_for(&mut state, 1), Some(()));
        assert_eq!(
            state.pending_outgoing.len(),
            MAX_PENDING_OUTGOING_PER_SCOPE - 1
        );

        let mut fresh = ReplyState {
            pending_outgoing: (0..MAX_PENDING_OUTGOING_PER_SCOPE)
                .map(|_| outgoing_in(OutgoingState::Unknown, Some(now)))
                .collect(),
            ..ReplyState::default()
        };
        assert_eq!(
            make_outgoing_room_for(&mut fresh, 1),
            None,
            "全在碰撞窗口内时宁可真地拒绝这一批，也不能丢不确定的记录"
        );
    }

    #[test]
    fn precommit_lease_can_be_renewed_by_its_owner_only() {
        // 续租是"活着只是慢"与"进程死了"之间的分界：活着的一方在慢步骤前续一次，
        // 就还有 30 秒；没人续的照旧到期回收。
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_300_001);
                crate::model::interrupt::clear_reply_state_locked(scope).await;
                let ticket = super::interrupt(scope).await;
                assert!(super::mark_active(ticket).await, "回合应当是活动的");
                let fingerprint = outgoing_fingerprint("续租测试");
                let outgoing = super::prepare_outgoing_with_semantic_preview(
                    ticket,
                    fingerprint,
                    OutgoingSource::Reply,
                    Some("续租测试"),
                )
                .await
                .expect("准备一条出站");
                let precommit = super::begin_outgoing_commit(outgoing)
                    .await
                    .expect("应取得预提交许可");

                // 把租约人为压短到 500 毫秒（还没到期），续一次应当把它推回完整时长。
                let short = std::time::Instant::now() + Duration::from_millis(500);
                {
                    let mut states = REPLY_STATES.lock().await;
                    let state = states.get_mut(&scope).expect("应有回复状态");
                    let pending = state.pending_precommit.as_mut().expect("应有预提交");
                    pending.expires_at = short;
                }
                assert!(precommit.renew().await, "持有者应当能续租");
                {
                    let states = REPLY_STATES.lock().await;
                    let state = states.get(&scope).expect("应有回复状态");
                    let pending = state.pending_precommit.expect("续租后仍应是预提交");
                    assert!(pending.expires_at > short, "续租必须把到期时间往后推");
                }
                // 续租之后即使睡过原来那个截止点，这条预提交仍然活着。
                kovi::tokio::time::sleep(Duration::from_millis(600)).await;
                assert!(
                    precommit.renew().await,
                    "续租过的预提交不该在原截止点之后失效"
                );

                // 已经过期的预提交**续不回来**：到期是破坏性的（那条 Prepared 已被取消），
                // 这正是"进程死了没人续租"能被回收的原因。
                let expired_ticket = super::interrupt(scope).await;
                assert!(super::mark_active(expired_ticket).await);
                let expired_token = super::prepare_outgoing_with_semantic_preview(
                    expired_ticket,
                    outgoing_fingerprint("过期测试"),
                    OutgoingSource::Reply,
                    Some("过期测试"),
                )
                .await
                .expect("准备第二条出站");
                let expired_guard = super::begin_outgoing_commit(expired_token)
                    .await
                    .expect("应取得第二条预提交许可");
                {
                    let mut states = REPLY_STATES.lock().await;
                    let state = states.get_mut(&scope).expect("应有回复状态");
                    let pending = state.pending_precommit.as_mut().expect("应有预提交");
                    pending.expires_at = std::time::Instant::now() - Duration::from_secs(1);
                }
                assert!(
                    !expired_guard.renew().await,
                    "过期回收之后 token 已不再匹配，续租必须失败"
                );

                // 换代之后（token 不再匹配）续租必须失败，且不该复活任何东西。
                crate::model::interrupt::clear_reply_state_locked(scope).await;
                assert!(!precommit.renew().await, "状态已被清掉时续租应当失败");
            });
    }

    #[test]
    fn orphaned_prepared_records_expire_instead_of_holding_the_state_forever() {
        // 调用方提前返回 / 任务被取消 / Drop 里那次 spawn 没跑起来，都会留下一条
        // 永远不会 commit 也不会被取消的 Prepared。它会占着不可淘汰的容量、卡住
        // 同一 ticket 的后续 prepare，并让 prune_states 永远认为这个会话在途。
        let mut state = ReplyState {
            pending_outgoing: vec![outgoing_in(OutgoingState::Prepared, None)].into(),
            ..ReplyState::default()
        };
        // 刚准备的不能被回收：正常路径上它马上就会被 commit。
        super::prune_outgoing(&mut state);
        assert_eq!(state.pending_outgoing.len(), 1, "新准备的记录不该被清掉");
        assert_eq!(state.pending_outgoing[0].state, OutgoingState::Prepared);

        // 把时间推过租约：应当转成 Unknown（迟到的 commit 照旧被拒），并最终可回收。
        let stale =
            std::time::Instant::now() - (super::PREPARED_OUTGOING_LEASE + Duration::from_secs(1));
        let mut state = ReplyState {
            pending_outgoing: vec![outgoing_in(OutgoingState::Prepared, None)].into(),
            ..ReplyState::default()
        };
        state.pending_outgoing[0].prepared_at = stale;
        super::prune_outgoing(&mut state);
        assert_eq!(
            state.pending_outgoing.len(),
            1,
            "转成 Unknown 后仍在观察期内"
        );
        assert_eq!(
            state.pending_outgoing[0].state,
            OutgoingState::Unknown,
            "过期的孤儿 Prepared 必须被降级，否则永远不会回收"
        );
        assert!(state.pending_outgoing[0].terminal_at.is_some());
    }

    #[test]
    fn planned_action_fingerprint_is_stable_and_separates_repeated_content() {
        let first = action_outgoing_fingerprint("same bubble", "action:0");
        assert_eq!(
            first,
            action_outgoing_fingerprint("same bubble", "action:0")
        );
        assert_ne!(
            first,
            action_outgoing_fingerprint("same bubble", "action:1")
        );
        assert_ne!(
            first,
            action_outgoing_fingerprint("other bubble", "action:0")
        );
    }

    #[test]
    fn outgoing_batch_tokens_can_be_looked_up_and_completed_independently() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_200_001);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let first_fingerprint = action_outgoing_fingerprint("重复内容", "batch:0");
                let second_fingerprint = action_outgoing_fingerprint("重复内容", "batch:1");
                let tokens = prepare_outgoing_batch_with_semantic_preview(
                    ticket,
                    &[first_fingerprint, second_fingerprint],
                    OutgoingSource::Reply,
                    Some("重复内容\n重复内容"),
                )
                .await
                .expect("批量准备应一次性创建两个 token");

                assert_eq!(tokens.len(), 2);
                assert_ne!(tokens[0], tokens[1]);
                assert_eq!(
                    find_prepared_outgoing(scope, first_fingerprint).await,
                    Some((tokens[0], OutgoingSource::Reply))
                );
                assert_eq!(
                    find_prepared_outgoing(scope, second_fingerprint).await,
                    Some((tokens[1], OutgoingSource::Reply))
                );
                assert_eq!(
                    find_prepared_outgoing_by_fingerprint(second_fingerprint).await,
                    Some((tokens[1], OutgoingSource::Reply))
                );

                let first_guard = commit_outgoing_guard(tokens[0])
                    .await
                    .expect("第一条应能独立提交");
                first_guard.mark_sent().await;
                assert_eq!(outgoing_state(tokens[0]).await, Some(OutgoingState::Sent));
                assert!(
                    find_prepared_outgoing(scope, first_fingerprint)
                        .await
                        .is_none()
                );
                assert_eq!(
                    find_prepared_outgoing(scope, second_fingerprint).await,
                    Some((tokens[1], OutgoingSource::Reply))
                );

                let second_guard = commit_outgoing_guard(tokens[1])
                    .await
                    .expect("第二条应能独立提交");
                second_guard.mark_sent().await;
                assert_eq!(outgoing_state(tokens[1]).await, Some(OutgoingState::Sent));
                assert!(
                    find_prepared_outgoing(scope, second_fingerprint)
                        .await
                        .is_none()
                );
                finish(ticket).await;
            });
    }

    #[test]
    fn outgoing_batch_is_atomic_when_ticket_is_stale_or_capacity_is_busy() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let stale_scope = ReplyScope::Private(9_200_002);
                let stale_ticket = interrupt(stale_scope).await;
                assert!(mark_active(stale_ticket).await);
                let current_ticket = interrupt(stale_scope).await;
                assert!(mark_active(current_ticket).await);
                let stale_fingerprints = [
                    action_outgoing_fingerprint("stale one", "stale:0"),
                    action_outgoing_fingerprint("stale two", "stale:1"),
                ];
                assert!(
                    prepare_outgoing_batch_with_semantic_preview(
                        stale_ticket,
                        &stale_fingerprints,
                        OutgoingSource::Reply,
                        Some("stale one\nstale two"),
                    )
                    .await
                    .is_none()
                );
                for fingerprint in stale_fingerprints {
                    assert!(
                        find_prepared_outgoing(stale_scope, fingerprint)
                            .await
                            .is_none()
                    );
                }
                finish(current_ticket).await;

                let busy_scope = ReplyScope::Private(9_200_003);
                let mut committed = Vec::with_capacity(MAX_PENDING_OUTGOING_PER_SCOPE);
                for index in 0..MAX_PENDING_OUTGOING_PER_SCOPE {
                    let ticket = interrupt(busy_scope).await;
                    assert!(mark_active(ticket).await);
                    let token = prepare_outgoing(
                        ticket,
                        outgoing_fingerprint(&format!("busy {index}")),
                        OutgoingSource::Reply,
                    )
                    .await
                    .expect("应填满容量");
                    committed.push(
                        commit_outgoing_guard(token)
                            .await
                            .expect("应保留已提交 token"),
                    );
                }
                let current = interrupt(busy_scope).await;
                assert!(mark_active(current).await);
                let batch_fingerprints = [
                    action_outgoing_fingerprint("new one", "new:0"),
                    action_outgoing_fingerprint("new two", "new:1"),
                ];
                let before_len = REPLY_STATES
                    .lock()
                    .await
                    .get(&busy_scope)
                    .map(|state| state.pending_outgoing.len())
                    .expect("会话状态应存在");
                assert_eq!(before_len, MAX_PENDING_OUTGOING_PER_SCOPE);
                assert!(
                    prepare_outgoing_batch_with_semantic_preview(
                        current,
                        &batch_fingerprints,
                        OutgoingSource::Reply,
                        Some("new one\nnew two"),
                    )
                    .await
                    .is_none()
                );
                let after_len = REPLY_STATES
                    .lock()
                    .await
                    .get(&busy_scope)
                    .map(|state| state.pending_outgoing.len())
                    .expect("失败后会话状态仍应存在");
                assert_eq!(after_len, before_len);
                for fingerprint in batch_fingerprints {
                    assert!(
                        find_prepared_outgoing(busy_scope, fingerprint)
                            .await
                            .is_none()
                    );
                }

                for guard in committed {
                    guard.mark_failed().await;
                }
                finish(current).await;
            });
    }

    #[test]
    fn outgoing_batch_rejects_duplicate_fingerprints_without_partial_state() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_200_004);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let fingerprint = action_outgoing_fingerprint("same", "duplicate");
                assert!(
                    prepare_outgoing_batch_with_semantic_preview(
                        ticket,
                        &[fingerprint, fingerprint],
                        OutgoingSource::Reply,
                        Some("same\nsame"),
                    )
                    .await
                    .is_none()
                );
                assert!(find_prepared_outgoing(scope, fingerprint).await.is_none());
                finish(ticket).await;
            });
    }

    #[test]
    fn cancelling_prepared_proactive_batch_cancels_every_token() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_200_005);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let fingerprints = [
                    action_outgoing_fingerprint("proactive one", "proactive:0"),
                    action_outgoing_fingerprint("proactive two", "proactive:1"),
                ];
                let tokens = prepare_outgoing_batch_with_semantic_preview(
                    ticket,
                    &fingerprints,
                    OutgoingSource::Proactive,
                    Some("proactive one\nproactive two"),
                )
                .await
                .expect("主动批量消息应能准备");
                let lock = scope_mutex(scope);
                let _guard = lock.lock().await;
                assert!(cancel_prepared_proactive_locked(scope).await);
                drop(_guard);
                for token in tokens {
                    assert_eq!(outgoing_state(token).await, Some(OutgoingState::Cancelled));
                    assert!(!commit_outgoing(token).await);
                }
                finish(ticket).await;
            });
    }

    #[test]
    fn inbound_freeze_selects_the_first_prepared_batch_token() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_200_006);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let fingerprints = [
                    action_outgoing_fingerprint("first", "freeze:0"),
                    action_outgoing_fingerprint("second", "freeze:1"),
                ];
                let tokens = prepare_outgoing_batch_with_semantic_preview(
                    ticket,
                    &fingerprints,
                    OutgoingSource::Reply,
                    Some("first\nsecond"),
                )
                .await
                .expect("批次应能准备");

                let lock = scope_mutex(scope);
                let _guard = lock.lock().await;
                let (frozen, source, reservation_id) =
                    try_freeze_prepared_for_incoming_locked(scope)
                        .await
                        .expect("入站应冻结批次");
                assert_eq!(frozen, tokens[0]);
                assert_eq!(source, OutgoingSource::Reply);
                assert!(release_incoming_locked(ticket, reservation_id, Some(frozen), true).await);
                drop(_guard);

                assert_eq!(
                    outgoing_state(tokens[0]).await,
                    Some(OutgoingState::Superseded)
                );
                assert_eq!(
                    outgoing_state(tokens[1]).await,
                    Some(OutgoingState::Superseded)
                );
            });
    }

    #[test]
    fn a_new_generation_invalidates_the_old_reply() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_000_001);
                let old = interrupt(scope).await;
                assert!(is_current(old).await);
                let new = interrupt(scope).await;
                assert!(!is_current(old).await);
                assert!(is_current(new).await);
            });
    }

    #[test]
    fn stale_task_cannot_clear_a_new_active_reply() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_002);
                let old = interrupt(scope).await;
                assert!(mark_active(old).await);
                let new = interrupt(scope).await;
                assert!(mark_active(new).await);
                finish(old).await;
                assert!(is_active(scope).await);
                finish(new).await;
                assert!(!is_active(scope).await);
            });
    }

    #[test]
    fn proactive_fallback_cannot_supersede_an_active_reactive_turn() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_000_009);
                let reactive = interrupt(scope).await;
                assert!(mark_active(reactive).await);

                assert!(
                    prepare_proactive_outgoing_if_idle(
                        scope,
                        outgoing_fingerprint("scheduled reach-out"),
                    )
                    .await
                    .is_none()
                );
                assert!(is_current(reactive).await);
                assert!(is_active(scope).await);

                let reply = prepare_outgoing(
                    reactive,
                    outgoing_fingerprint("user reply"),
                    OutgoingSource::Reply,
                )
                .await
                .expect("active reactive turn must remain able to prepare its reply");
                mark_outgoing_failed(reply).await;
                finish(reactive).await;
            });
    }

    #[test]
    fn proactive_fallback_does_not_supersede_a_prepared_reactive_reply() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_000_010);
                let reactive = interrupt(scope).await;
                assert!(mark_active(reactive).await);
                let reply = prepare_outgoing(
                    reactive,
                    outgoing_fingerprint("prepared user reply"),
                    OutgoingSource::Reply,
                )
                .await
                .expect("reactive reply should prepare");
                finish(reactive).await;

                assert!(
                    prepare_proactive_outgoing_if_idle(
                        scope,
                        outgoing_fingerprint("scheduled reach-out"),
                    )
                    .await
                    .is_none()
                );
                assert!(is_current(reactive).await);
                assert!(commit_outgoing(reply).await);
                mark_outgoing_failed(reply).await;
            });
    }

    #[test]
    fn proactive_fallback_prepares_when_idle_and_remains_interruptible() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_000_011);
                let fingerprint = outgoing_fingerprint("scheduled reach-out");
                let proactive = prepare_proactive_outgoing_if_idle(scope, fingerprint)
                    .await
                    .expect("idle conversation should accept proactive preparation");
                assert!(!is_active(scope).await);
                assert_eq!(
                    find_prepared_outgoing(scope, fingerprint).await,
                    Some((proactive, OutgoingSource::Proactive))
                );

                let inbound = interrupt(scope).await;
                assert!(is_current(inbound).await);
                assert!(!commit_outgoing(proactive).await);
            });
    }

    #[test]
    fn delayed_interrupt_cannot_cancel_a_newer_generation() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_000_003);
                let old = interrupt(scope).await;
                let new = interrupt(scope).await;
                assert!(!interrupt_if_current(old).await);
                assert!(is_current(new).await);
                assert!(interrupt_if_current(new).await);
                assert!(!is_current(new).await);
            });
    }

    #[test]
    fn data_erasure_clear_removes_private_reply_state() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_000_008);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let lock = scope_mutex(scope);
                let _guard = lock.lock().await;
                assert!(clear_reply_state_locked(scope).await);
                drop(_guard);
                assert!(!is_current(ticket).await);
                assert!(!is_active(scope).await);
            });
    }

    /// 观测口径：后台要能区分"空闲"、"正在回"、"回卡住了"三种状态。
    /// 线上 2026-09-15 那次群静默十小时里，`active_generation` 一直为真却没有任何
    /// 字段能说明它活了多久，只能靠人肉对日志——这个快照就是补上这一点。
    #[test]
    fn reply_state_snapshot_reports_idle_active_and_prepared_work() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_020);
                // 没碰过的会话：一片空白，绝不是"有在途回合"。
                let idle = scope_reply_snapshot(scope).await;
                assert!(!idle.is_active());
                assert_eq!(idle.prepared_outgoing, 0);
                assert!(!idle.has_stuck_prepared(Duration::from_secs(180)));

                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let active = scope_reply_snapshot(scope).await;
                assert!(active.is_active(), "挂了活跃回合就要报出来");
                assert_eq!(active.generation, ticket.generation);
                assert!(
                    active.active_secs.is_some_and(|secs| secs < 60),
                    "刚挂上的回合年龄应当是秒级"
                );

                // 生成好了但还没发出去：这是"回卡在 commit 之前"的唯一直接证据。
                assert!(
                    prepare_outgoing(
                        ticket,
                        outgoing_fingerprint("卡住的回复"),
                        OutgoingSource::Reply,
                    )
                    .await
                    .is_some()
                );
                let prepared = scope_reply_snapshot(scope).await;
                assert_eq!(prepared.prepared_outgoing, 1);
                assert!(
                    prepared.oldest_prepared_secs.is_some_and(|secs| secs < 60),
                    "刚准备好的回复不该被判成卡住"
                );
                assert!(
                    !prepared.has_stuck_prepared(Duration::from_secs(180)),
                    "阈值没到就不算卡住"
                );
                assert!(
                    prepared.has_stuck_prepared(Duration::from_secs(0)),
                    "零阈值下必须报出来，判定口径才作数"
                );

                finish(ticket).await;
                let done = scope_reply_snapshot(scope).await;
                assert!(!done.is_active(), "收尾之后不再是在途回合");
            });
    }

    /// 回收：把卡死的那一轮判死，让会话立刻能接新活；旧票当场作废。
    #[test]
    fn reclaiming_a_generation_kills_the_turn_and_frees_admissions() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_030);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                // 一条已经生成好、还没发出去的回复：回收时必须被丢掉（不补发）。
                assert!(
                    prepare_outgoing(
                        ticket,
                        outgoing_fingerprint("卡住的回复"),
                        OutgoingSource::Reply
                    )
                    .await
                    .is_some()
                );
                let reservation_id = {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    reserve_incoming_locked(ticket)
                        .await
                        .expect("应能预留一次入站")
                };

                let reclaimed = reclaim_generation(scope, ticket.generation())
                    .await
                    .expect("卡死的在途回合应当能回收");
                assert_eq!(reclaimed.generation, ticket.generation() + 1);
                assert_eq!(reclaimed.discarded_prepared, 1, "已生成未发出的要记账");
                assert_eq!(reclaimed.released_admissions, 1, "待定入场要一并释放");

                assert!(!is_current(ticket).await, "旧票必须当场作废");
                assert!(!is_active(scope).await, "回收之后这个会话不再有在途回合");
                let snapshot = scope_reply_snapshot(scope).await;
                assert_eq!(snapshot.prepared_outgoing, 0, "Prepared 不能留着等人补发");
                assert_eq!(snapshot.pending_incoming, 0);
                assert_eq!(snapshot.active_secs, None);

                // 回收必须**唤醒**等待者（排空正卡在 `wait_for_pending_incoming` 上等
                // 一个不会再有人回应的入场）：被唤醒后它要么看到预留已清空（返回 true），
                // 要么发现自己的票已经陈旧（返回 false）——两条路都意味着"不用再等了"。
                let woken = kovi::tokio::time::timeout(
                    Duration::from_secs(2),
                    wait_for_pending_incoming(ticket),
                )
                .await
                .expect("回收必须唤醒等待者，不能让它一直挂着");
                assert!(
                    !pending_incoming_for_ticket_locked(ticket).await,
                    "唤醒之后不该还认为这个票有未决入场（woken={woken}）"
                );
                let _ = reservation_id;
            });
    }

    /// 幂等：拿着过期的代数再来一次必须被拒——按钮连点、自动回收与手动同时触发时，
    /// 不能把同一个回合记成回收两次，更不能误杀随后已经开始的新回合。
    #[test]
    fn reclaiming_is_idempotent_and_never_touches_a_newer_turn() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_031);
                let stale = interrupt(scope).await;
                assert!(mark_active(stale).await);
                assert!(
                    reclaim_generation(scope, stale.generation())
                        .await
                        .is_some()
                );
                assert!(
                    reclaim_generation(scope, stale.generation())
                        .await
                        .is_none(),
                    "同一个代数不能被回收两次"
                );

                // 新回合已经开始：拿旧代数来回收必须被拒，且新回合不受影响。
                let fresh = interrupt(scope).await;
                assert!(mark_active(fresh).await);
                assert!(
                    reclaim_generation(scope, stale.generation())
                        .await
                        .is_none()
                );
                assert!(is_current(fresh).await, "新回合不该被陈旧的回收请求带走");
                assert!(is_active(scope).await);
            });
    }

    /// 空闲会话不回收：代数不能因为一次误点而推进（否则会白白作废别人的在途工作）。
    #[test]
    fn reclaiming_an_idle_scope_is_refused() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_000_032);
                let ticket = super::interrupt(scope).await;
                let generation = ticket.generation();
                assert!(!is_active(scope).await, "还没开始回复");
                assert!(reclaim_generation(scope, generation).await.is_none());
                assert_eq!(
                    current_ticket(scope)
                        .await
                        .map(|ticket| ticket.generation()),
                    Some(generation),
                    "被拒的回收不得推进代数"
                );
            });
    }

    /// 快照只读：读一次不能改变任何协调状态，否则观测本身就会干扰回复。
    #[test]
    fn reply_state_snapshot_does_not_mutate_coordination() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_021);
                let ticket = super::interrupt(scope).await;
                let reservation_id = {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    reserve_incoming_locked(ticket)
                        .await
                        .expect("空闲会话应当能预留一次入站")
                };

                let snapshot = scope_reply_snapshot(scope).await;
                assert_eq!(snapshot.pending_incoming, 1);
                assert!(
                    snapshot
                        .pending_incoming_expires_in_secs
                        .is_some_and(|secs| secs > 0),
                    "预留是有租期的，快照要给出还剩多久"
                );
                assert!(is_current(ticket).await, "读快照不得推进代数");
                assert_eq!(scope_reply_snapshot(scope).await.pending_incoming, 1);

                {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    assert!(
                        release_incoming_locked(ticket, reservation_id, None, false).await,
                        "应当能交还这次预留"
                    );
                }
                assert_eq!(scope_reply_snapshot(scope).await.pending_incoming, 0);
            });
    }

    #[test]
    fn scheduled_task_generation_is_independent_from_chat_generation() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scheduled = ReplyScope::Scheduled(9_000_007);
                let chat = ReplyScope::Private(9_000_007);
                let scheduled_ticket = interrupt(scheduled).await;
                let chat_ticket = interrupt(chat).await;
                assert!(is_current(scheduled_ticket).await);
                assert!(is_current(chat_ticket).await);
                let newer_chat_ticket = interrupt(chat).await;
                assert!(is_current(scheduled_ticket).await);
                assert!(!is_current(chat_ticket).await);
                assert!(is_current(newer_chat_ticket).await);
            });
    }

    #[test]
    fn stale_recall_cannot_interrupt_a_new_active_reply() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_005);
                let old = interrupt(scope).await;
                assert!(mark_active(old).await);
                let new = interrupt(scope).await;
                assert!(mark_active(new).await);

                assert!(!interrupt_if_current(old).await);
                assert!(is_current(new).await);
                assert!(is_active(scope).await);

                finish(new).await;
            });
    }

    #[test]
    fn only_current_completed_reply_can_claim_one_follow_up() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_004);
                let completed = interrupt(scope).await;
                assert!(mark_active(completed).await);
                finish(completed).await;

                let claimed = claim_follow_up(completed)
                    .await
                    .expect("当前完成轮应能领取下一轮");
                assert!(is_active(scope).await);
                assert!(claim_follow_up(completed).await.is_none());
                finish(claimed).await;

                let newer = interrupt(scope).await;
                assert!(claim_follow_up(claimed).await.is_none());
                assert!(is_current(newer).await);
            });
    }

    #[test]
    fn follow_up_waits_for_all_active_admissions_to_resolve() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_012);
                let completed = interrupt(scope).await;
                assert!(mark_active(completed).await);
                let first = {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    reserve_active_incoming_locked(completed)
                        .await
                        .expect("应保留第一条活动入站")
                };
                let second = {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    reserve_active_incoming_locked(completed)
                        .await
                        .expect("应保留第二条活动入站")
                };
                finish(completed).await;

                assert!(claim_follow_up(completed).await.is_none());
                let waiter =
                    kovi::tokio::spawn(async move { wait_for_pending_incoming(completed).await });
                kovi::tokio::task::yield_now().await;
                assert!(!waiter.is_finished());

                assert!(release_active_incoming(completed, first).await);
                kovi::tokio::task::yield_now().await;
                assert!(!waiter.is_finished());
                assert!(claim_follow_up(completed).await.is_none());

                assert!(release_active_incoming(completed, second).await);
                assert!(waiter.await.expect("等待任务应完成"));
                let follow_up = claim_follow_up(completed)
                    .await
                    .expect("所有语义入站完成后应能领取排队回复");
                finish(follow_up).await;
            });
    }

    /// 点名回合不能因为自己（或排在后面的回合）留下的 `active_incoming` 认领失败
    /// 就静默。预留放开之后，当前代必须还能被认领。
    #[test]
    fn must_handle_reclaims_when_active_incoming_blocks_the_claim() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_410_221);
                let ticket = interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let _reservation = {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    reserve_active_incoming_locked(ticket)
                        .await
                        .expect("活跃回合上应能挂预留")
                };
                assert!(
                    !mark_active(ticket).await,
                    "active_incoming 还在时认领必须失败，否则回收测的不是这条路"
                );

                let reclaimed = reclaim_must_handle_ticket(ticket)
                    .await
                    .expect("卡住的 active_incoming 必须能回收");
                assert_eq!(reclaimed.reason, "stuck_active_incoming");
                assert_eq!(reclaimed.ticket, ticket);
                assert!(reclaimed.released_active_incoming >= 1);
                assert_eq!(scope_reply_snapshot(scope).await.active_incoming, 0);
                assert!(is_active(scope).await);
                assert!(is_current(reclaimed.ticket).await);
                finish(reclaimed.ticket).await;
            });
    }

    /// 代际已经往前走时，点名回合改认**当前**代，而不是再推进一次把回复顶掉。
    #[test]
    fn must_handle_reclaims_the_current_generation_when_the_ticket_is_stale() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_410_222);
                let stale = interrupt(scope).await;
                let current = interrupt(scope).await;
                assert!(!is_current(stale).await);
                assert!(!mark_active(stale).await, "过期票据不能直接认领");

                let reclaimed = reclaim_must_handle_ticket(stale)
                    .await
                    .expect("过期票据应改认当前代");
                assert_eq!(reclaimed.reason, "stale_generation");
                assert_eq!(reclaimed.ticket, current);
                assert!(is_current(reclaimed.ticket).await);
                assert_ne!(reclaimed.ticket.generation(), stale.generation());
                assert!(is_active(scope).await);
                finish(reclaimed.ticket).await;
            });
    }

    #[test]
    fn active_incoming_is_bounded_per_scope() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_014);
                let completed = interrupt(scope).await;
                assert!(mark_active(completed).await);
                for _ in 0..MAX_ACTIVE_INCOMING_PER_SCOPE {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    assert!(
                        reserve_active_incoming_locked(completed).await.is_some(),
                        "每一条活动入站都应能保留，直到达到上限"
                    );
                }
                let overflow = {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    reserve_active_incoming_locked(completed).await
                };
                assert!(
                    overflow.is_none(),
                    "达到上限后不得再增长 (active_incoming 必须是有界集合)"
                );
                finish(completed).await;
            });
    }

    #[test]
    fn expired_admission_after_reply_finish_does_not_invalidate_the_queue_ticket() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_000_013);
                let completed = interrupt(scope).await;
                assert!(mark_active(completed).await);
                let reservation = {
                    let lock = scope_mutex(scope);
                    let _guard = lock.lock().await;
                    reserve_active_incoming_locked(completed)
                        .await
                        .expect("应保留活动入站")
                };
                finish(completed).await;
                {
                    let mut states = REPLY_STATES.lock().await;
                    let state = states.get_mut(&scope).expect("应保留会话状态");
                    let pending = state
                        .active_incoming
                        .iter_mut()
                        .find(|pending| pending.reservation_id == reservation)
                        .expect("应保留 admission");
                    pending.expires_at = std::time::Instant::now();
                }

                assert!(wait_for_pending_incoming(completed).await);
                assert!(is_current(completed).await);
                let follow_up = claim_follow_up(completed)
                    .await
                    .expect("过期 admission 释放后应能领取排队回复");
                finish(follow_up).await;
            });
    }

    #[test]
    fn prepared_payload_is_superseded_before_commit() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_100_001);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let fingerprint = outgoing_fingerprint("old answer");
                let outgoing = prepare_outgoing(ticket, fingerprint, OutgoingSource::Reply)
                    .await
                    .expect("current reply should prepare");

                let newer = interrupt(scope).await;

                assert!(!commit_outgoing(outgoing).await);
                assert!(find_prepared_outgoing(scope, fingerprint).await.is_none());
                assert!(is_current(newer).await);
                assert!(take_message_collisions(scope).await.is_empty());
            });
    }

    #[test]
    fn inbound_after_commit_records_a_collision_without_revoking_the_send() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_100_002);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let fingerprint = outgoing_fingerprint("already leaving");
                let outgoing = prepare_outgoing(ticket, fingerprint, OutgoingSource::Proactive)
                    .await
                    .expect("current proactive output should prepare");
                assert!(commit_outgoing(outgoing).await);

                let newer = interrupt(scope).await;
                mark_outgoing_sent(outgoing).await;
                let collisions = take_message_collisions(scope).await;

                assert!(is_current(newer).await);
                assert_eq!(collisions.len(), 1);
                assert_eq!(collisions[0].scope, scope);
                assert_eq!(collisions[0].fingerprint, fingerprint);
                assert_eq!(collisions[0].outgoing_generation, 1);
                assert_eq!(collisions[0].conversation_version, 1);
                assert_eq!(collisions[0].source, OutgoingSource::Proactive);
            });
    }

    #[test]
    fn pending_outgoing_storage_stays_bounded_across_duplicate_bubbles() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_100_003);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let fingerprint = outgoing_fingerprint("same bubble");

                for _ in 0..MAX_PENDING_OUTGOING_PER_SCOPE * 3 {
                    let outgoing = prepare_outgoing(ticket, fingerprint, OutgoingSource::Reply)
                        .await
                        .expect("terminal entries should make room for the next bubble");
                    assert!(commit_outgoing(outgoing).await);
                    mark_outgoing_sent(outgoing).await;
                }

                assert!(find_prepared_outgoing(scope, fingerprint).await.is_none());
            });
    }

    #[test]
    fn complete_fingerprint_binds_destination_reply_mentions_and_idempotency() {
        let baseline = contextual_outgoing_fingerprint(
            ReplyScope::Group(9_100_030),
            "same content",
            Some(41),
            &[51, 52],
            Some("action:one"),
        );
        for changed in [
            contextual_outgoing_fingerprint(
                ReplyScope::Group(9_100_031),
                "same content",
                Some(41),
                &[51, 52],
                Some("action:one"),
            ),
            contextual_outgoing_fingerprint(
                ReplyScope::Group(9_100_030),
                "changed content",
                Some(41),
                &[51, 52],
                Some("action:one"),
            ),
            contextual_outgoing_fingerprint(
                ReplyScope::Group(9_100_030),
                "same content",
                Some(42),
                &[51, 52],
                Some("action:one"),
            ),
            contextual_outgoing_fingerprint(
                ReplyScope::Group(9_100_030),
                "same content",
                Some(41),
                &[51, 53],
                Some("action:one"),
            ),
            contextual_outgoing_fingerprint(
                ReplyScope::Group(9_100_030),
                "same content",
                Some(41),
                &[51, 52],
                Some("action:two"),
            ),
        ] {
            assert_ne!(baseline, changed);
        }
    }

    #[test]
    fn sent_idempotency_key_cannot_commit_again_in_a_new_generation() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_100_031);
                let first_ticket = interrupt(scope).await;
                assert!(mark_active(first_ticket).await);
                let first = prepare_outgoing(
                    first_ticket,
                    outgoing_fingerprint("first"),
                    OutgoingSource::Proactive,
                )
                .await
                .expect("first outgoing should prepare");
                let first_guard = commit_outgoing_guard_with_context(
                    first,
                    contextual_outgoing_fingerprint(
                        scope,
                        "first",
                        None,
                        &[],
                        Some("stable-action-key"),
                    ),
                    Some("stable-action-key"),
                )
                .await
                .expect("first idempotency reservation should commit");
                first_guard.mark_sent().await;

                let second_ticket = interrupt(scope).await;
                assert!(mark_active(second_ticket).await);
                let second = prepare_outgoing(
                    second_ticket,
                    outgoing_fingerprint("second"),
                    OutgoingSource::Proactive,
                )
                .await
                .expect("second outgoing should prepare");
                let rejected = commit_outgoing_guard_with_context(
                    second,
                    contextual_outgoing_fingerprint(
                        scope,
                        "second",
                        None,
                        &[],
                        Some("stable-action-key"),
                    ),
                    Some("stable-action-key"),
                )
                .await;

                assert!(matches!(
                    rejected,
                    Err(OutgoingCommitRejection::DuplicateIdempotency)
                ));
                assert_eq!(outgoing_state(second).await, Some(OutgoingState::Cancelled));
            });
    }

    #[test]
    fn collision_reports_the_fingerprint_bound_at_commit() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_100_032);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let prepared_fingerprint = outgoing_fingerprint("body");
                let committed_fingerprint = contextual_outgoing_fingerprint(
                    scope,
                    "body",
                    Some(71),
                    &[81],
                    Some("collision-action"),
                );
                let outgoing =
                    prepare_outgoing(ticket, prepared_fingerprint, OutgoingSource::Reply)
                        .await
                        .expect("outgoing should prepare");
                let guard = commit_outgoing_guard_with_context(
                    outgoing,
                    committed_fingerprint,
                    Some("collision-action"),
                )
                .await
                .expect("outgoing should commit");

                let _inbound = interrupt(scope).await;
                guard.mark_sent().await;
                let collisions = take_message_collisions(scope).await;

                assert_eq!(collisions.len(), 1);
                assert_eq!(collisions[0].fingerprint, committed_fingerprint);
                assert_ne!(collisions[0].fingerprint, prepared_fingerprint);
            });
    }

    #[test]
    fn stop_cancels_prepared_output() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_100_004);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let outgoing = prepare_outgoing(
                    ticket,
                    outgoing_fingerprint("do not send"),
                    OutgoingSource::Reply,
                )
                .await
                .expect("reply should prepare");
                let lock = scope_mutex(scope);
                let _guard = lock.lock().await;
                let stopped = cancel_locked(scope).await;
                drop(_guard);

                assert!(is_current(stopped).await);
                assert!(!commit_outgoing(outgoing).await);
            });
    }

    #[test]
    fn aborting_a_committed_send_keeps_the_side_effect_fail_closed() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_100_005);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let outgoing = prepare_outgoing(
                    ticket,
                    outgoing_fingerprint("cancel after commit"),
                    OutgoingSource::Reply,
                )
                .await
                .expect("reply should prepare");
                let committed = std::sync::Arc::new(kovi::tokio::sync::Notify::new());
                let release = std::sync::Arc::new(kovi::tokio::sync::Notify::new());
                let task = {
                    let committed = std::sync::Arc::clone(&committed);
                    let release = std::sync::Arc::clone(&release);
                    kovi::tokio::spawn(async move {
                        let _guard = commit_outgoing_guard(outgoing)
                            .await
                            .expect("prepared output should commit");
                        committed.notify_one();
                        release.notified().await;
                    })
                };
                committed.notified().await;
                task.abort();
                let _ = task.await;

                wait_for_outgoing_state(outgoing, OutgoingState::Unknown).await;
                let _newer = interrupt(scope).await;
                assert_eq!(take_message_collisions(scope).await.len(), 1);
            });
    }

    #[test]
    fn send_failure_finishes_a_committed_guard_without_a_collision() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_100_006);
                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                let outgoing = prepare_outgoing(
                    ticket,
                    outgoing_fingerprint("transport failure"),
                    OutgoingSource::Reply,
                )
                .await
                .expect("reply should prepare");
                let guard = commit_outgoing_guard(outgoing)
                    .await
                    .expect("prepared output should commit");
                guard.mark_failed().await;

                assert_eq!(
                    outgoing_state(outgoing).await,
                    Some(OutgoingState::Cancelled)
                );
                let _newer = interrupt(scope).await;
                assert!(take_message_collisions(scope).await.is_empty());
            });
    }

    #[test]
    fn cancelled_commits_make_room_beyond_the_per_scope_capacity() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_100_007);
                for index in 0..MAX_PENDING_OUTGOING_PER_SCOPE * 3 {
                    let ticket = super::interrupt(scope).await;
                    assert!(mark_active(ticket).await);
                    let outgoing = prepare_outgoing(
                        ticket,
                        outgoing_fingerprint(&format!("failed send {index}")),
                        OutgoingSource::Reply,
                    )
                    .await
                    .expect("terminal commits must keep releasing capacity");
                    let guard = commit_outgoing_guard(outgoing)
                        .await
                        .expect("prepared output should commit");
                    guard.mark_failed().await;
                }

                let ticket = super::interrupt(scope).await;
                assert!(mark_active(ticket).await);
                assert!(
                    prepare_outgoing(
                        ticket,
                        outgoing_fingerprint("capacity remains available"),
                        OutgoingSource::Reply,
                    )
                    .await
                    .is_some()
                );
            });
    }

    #[test]
    fn semantic_admission_reads_real_source_and_only_cancels_proactive() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let proactive_scope = ReplyScope::Private(9_100_040);
                let proactive_ticket = interrupt(proactive_scope).await;
                assert!(mark_active(proactive_ticket).await);
                let proactive = prepare_outgoing(
                    proactive_ticket,
                    outgoing_fingerprint("proactive"),
                    OutgoingSource::Proactive,
                )
                .await
                .expect("proactive output should prepare");
                let lock = scope_mutex(proactive_scope);
                let guard = lock.lock().await;
                assert_eq!(
                    prepared_outgoing_source_locked(proactive_scope).await,
                    Some(OutgoingSource::Proactive)
                );
                assert!(cancel_prepared_proactive_locked(proactive_scope).await);
                drop(guard);
                assert!(is_current(proactive_ticket).await);
                assert!(!commit_outgoing(proactive).await);

                let reply_scope = ReplyScope::Private(9_100_041);
                let reply_ticket = interrupt(reply_scope).await;
                assert!(mark_active(reply_ticket).await);
                let reply = prepare_outgoing(
                    reply_ticket,
                    outgoing_fingerprint("reply"),
                    OutgoingSource::Reply,
                )
                .await
                .expect("reply output should prepare");
                let lock = scope_mutex(reply_scope);
                let guard = lock.lock().await;
                assert_eq!(
                    prepared_outgoing_source_locked(reply_scope).await,
                    Some(OutgoingSource::Reply)
                );
                assert!(!cancel_prepared_proactive_locked(reply_scope).await);
                drop(guard);
                assert!(commit_outgoing(reply).await);
                mark_outgoing_failed(reply).await;
            });
    }

    fn rewrite_follow_up() -> crate::model::OutgoingExecutiveContext {
        crate::model::OutgoingExecutiveContext {
            incoming_impact: crate::model::IncomingTurnImpact::InvalidatesPendingContent,
            direct_reply_expected: true,
            carries_no_text: false,
        }
    }

    async fn reply_waiting_on_active_incoming(
        scope: ReplyScope,
        content: &str,
    ) -> (
        crate::model::IncomingAdmission,
        OutgoingToken,
        crate::model::IncomingAdmission,
    ) {
        let first = crate::model::ConversationCoordinator::begin_incoming(scope).await;
        assert!(mark_active(first.ticket).await, "原回合要能认领");
        let outgoing = prepare_outgoing(
            first.ticket,
            outgoing_fingerprint(content),
            OutgoingSource::Reply,
        )
        .await
        .expect("活跃回合应能准备出站");
        let follow = crate::model::ConversationCoordinator::begin_incoming(scope).await;
        assert!(
            follow.active_reply_preserved,
            "后续回合必须挂上 active_incoming，否则测不到等准入"
        );
        (first, outgoing, follow)
    }

    /// 2026-10-23 群 784469488：必办回复已经生成，提交停在
    /// `blocker=active_incoming`。Host 把后续回合判成改写时不能再记
    /// `outgoing_superseded_before_revalidation` 把这条回复丢掉。
    #[test]
    fn protected_must_handle_outgoing_survives_active_incoming_supersede() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_841_740);
                let (first, token, follow) =
                    reply_waiting_on_active_incoming(scope, "必办已经写好").await;
                let fingerprint = outgoing_fingerprint("必办已经写好");
                let commit = kovi::tokio::spawn(async move {
                    super::begin_protected_outgoing_commit(token).await
                });
                kovi::tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(
                    !commit.is_finished(),
                    "active_incoming 还在时，必办出站必须停在准入上"
                );
                let refined = crate::model::ConversationCoordinator::refine_current_incoming(
                    follow,
                    rewrite_follow_up(),
                )
                .await
                .expect("改写不能把后续回合丢掉");
                let precommit = kovi::tokio::time::timeout(Duration::from_secs(2), commit)
                    .await
                    .expect("换代之后必办出站必须回来，不能死等")
                    .expect("提交任务不应 panic")
                    .expect("必办出站不能被静默作废");
                let committed = precommit
                    .commit(fingerprint, Some("requeue"))
                    .await
                    .expect("换代清掉的预提交租约也要能提交");
                assert_eq!(
                    outgoing_state(token).await,
                    Some(OutgoingState::Committed),
                    "改挂之后必须提交成功，不能落在 Superseded"
                );
                committed.mark_failed().await;
                assert!(
                    crate::model::ConversationCoordinator::abandon_incoming(refined).await,
                    "后续回合的预留要能放开"
                );
                finish(first.ticket).await;
            });
    }

    /// 没标成必办准入的回复仍按原来的换代作废，避免主动消息借这条路赖着不走。
    #[test]
    fn unprotected_outgoing_is_still_superseded_by_active_incoming() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_841_741);
                let (first, token, follow) =
                    reply_waiting_on_active_incoming(scope, "普通回复").await;
                let commit =
                    kovi::tokio::spawn(async move { super::begin_outgoing_commit(token).await });
                kovi::tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(
                    !commit.is_finished(),
                    "active_incoming 还在时必须停在准入上"
                );
                let refined = crate::model::ConversationCoordinator::refine_current_incoming(
                    follow,
                    rewrite_follow_up(),
                )
                .await
                .expect("改写不能把后续回合丢掉");
                let result = kovi::tokio::time::timeout(Duration::from_secs(2), commit)
                    .await
                    .expect("作废之后提交必须回来")
                    .expect("提交任务不应 panic");
                assert!(
                    matches!(result, Err(OutgoingCommitRejection::Stale)),
                    "未保护的回复被换代之后必须是 Stale，投递才会记 superseded"
                );
                assert_eq!(outgoing_state(token).await, Some(OutgoingState::Superseded));
                assert!(crate::model::ConversationCoordinator::abandon_incoming(refined).await);
                finish(first.ticket).await;
            });
    }

    /// 停止 / 取消仍要作废必办回复。改挂只覆盖保留活跃预留的语义换代。
    #[test]
    fn protected_outgoing_still_cancels_on_hard_interrupt() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_841_742);
                let (first, token, _follow) =
                    reply_waiting_on_active_incoming(scope, "必办等着被取消").await;
                let commit = kovi::tokio::spawn(async move {
                    super::begin_protected_outgoing_commit(token).await
                });
                kovi::tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(!commit.is_finished());
                cancel_locked(scope).await;
                let result = kovi::tokio::time::timeout(Duration::from_secs(2), commit)
                    .await
                    .expect("硬打断之后提交必须回来")
                    .expect("提交任务不应 panic");
                assert!(matches!(result, Err(OutgoingCommitRejection::Stale)));
                assert_eq!(outgoing_state(token).await, Some(OutgoingState::Cancelled));
                finish(first.ticket).await;
            });
    }
}
