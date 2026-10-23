//! 点名 / 必办回合在第二道门里的去留。
//!
//! 第二道门（规划器里的票据、会话忙碌、回复间隔、点名额度）以前对 @ 和宿主必办
//! 也是"挡下就收成 `DecisionPlan::silent()`"，模型没问、shadow 也没记
//! （2026-10-20 22:19、2026-10-21 15:41 各丢过一条 @）。最容易撞上的一处：@ 在
//! 规划器里等回复间隔时同群又来一条要回的消息，它被交给 Host，Host 的语义判定
//! 说它改写 / 接着当前话题，于是代数被推进，回合醒来看到 `ticket_superseded`；
//! 另一处是点名额度窗口满了直接 `rate_limited`。
//!
//! 被挡下时**不在规划器里等**：规划器跑在 Core 唯一的 worker 上，在里面睡多久，
//! 后面所有群的事件就排多久（#73 刚拆掉的那种堵塞）。这一轮立刻让出 worker 和预留，
//! 由 Core 外面的计时任务在门报的时间之后把**原消息事件本身**（同一个事件号，标成
//! `already_observed`）投回 Core。于是重投那一轮的召回、提示词历史、长期记忆配对
//! 都与第一次就处理时一样：它们全按事件号与原文走。
//!
//! 这里只放与 QQ 无关、可单测的东西：
//! - [`DeferPolicy`] / [`MustHandleTrace::defer`]：推迟多久、推迟到哪一刻为止；
//! - [`retry_event`] / [`spawn_retry`]：在 Core 外面计时、投回 Core；
//! - [`mark_yielded`] / [`take_yielded`]：让出的那一轮收尾时不结记忆、不写回放；
//! - [`MustHandleTrace::outcome`]：每一条必办收尾时**恰好一行**结论（推迟的那几轮不打）；
//! - [`claim`]：同一条必办只答一次（推迟和改认不能变成两次回复）。

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// 第二道门为什么把这一轮往后推。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferReason {
    /// 票据被顶掉、或重投回来时，当前代正被别的回合占着（在生成或在发）。
    ScopeBusy,
    /// 同群回复间隔还没走完。
    ReplyGap,
    /// 点名额度窗口已满。
    RateWindowFull,
}

impl DeferReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ScopeBusy => "scope_busy",
            Self::ReplyGap => "reply_gap",
            Self::RateWindowFull => "rate_window_full",
        }
    }
}

/// 推迟的上限与重投节奏。
///
/// 预算从第一次推迟算起、跨所有重投累计。到点之后不再推迟：调用方照常去答这一句
/// （越过额度 / 与占着的回合共用当前代），并把这一点记进结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeferPolicy {
    pub(crate) budget: Duration,
    pub(crate) min_retry: Duration,
    pub(crate) max_retry: Duration,
}

impl DeferPolicy {
    pub(crate) const PRODUCTION: Self = Self {
        budget: Duration::from_secs(30),
        min_retry: Duration::from_millis(250),
        max_retry: Duration::from_secs(5),
    };
}

/// 一次推迟请求的答复。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferStep {
    /// `wait` 之后再投一次。
    Retry {
        wait: Duration,
        attempt: u32,
        budget_left: Duration,
    },
    /// 推迟预算用完：不再等，照常处理。
    DeadlineReached { attempts: u32, deferred: Duration },
}

/// 一条必办回合在规划器里经历了什么。每个回合一份，收尾时变成一行结论。
#[derive(Debug, Default)]
pub(crate) struct MustHandleTrace {
    /// 这一轮把账交给了重投：结论由最后那一轮打，这一轮不打。
    handed_off: bool,
    first_defer_at: Option<Instant>,
    defers: u32,
    reclaims: u32,
    forced: Option<DeferReason>,
    drop_reason: Option<&'static str>,
    claim: Option<LedgerClaim>,
}

impl MustHandleTrace {
    /// 又被挡了一次，问这一轮还能不能再推迟。
    ///
    /// `hint` 是挡它的那道门自己报的剩余时间（间隔还差多久、额度窗口多久腾出一格）；
    /// 没有就按指数退避。等待永远不越过剩余预算。
    pub(crate) fn defer(
        &mut self,
        policy: DeferPolicy,
        hint: Option<Duration>,
        now: Instant,
    ) -> DeferStep {
        let first = *self.first_defer_at.get_or_insert(now);
        let deferred = now.saturating_duration_since(first);
        let Some(budget_left) = policy
            .budget
            .checked_sub(deferred)
            .filter(|left| !left.is_zero())
        else {
            return DeferStep::DeadlineReached {
                attempts: self.defers,
                deferred,
            };
        };
        self.defers = self.defers.saturating_add(1);
        let backoff = policy
            .min_retry
            .saturating_mul(1_u32 << self.defers.saturating_sub(1).min(16))
            .min(policy.max_retry);
        let wait = hint
            .unwrap_or(backoff)
            .max(policy.min_retry)
            .min(budget_left);
        DeferStep::Retry {
            wait,
            attempt: self.defers,
            budget_left,
        }
    }

    /// 推迟到点之后照常处理了。
    pub(crate) fn forced(&mut self, reason: DeferReason) {
        self.forced = Some(reason);
    }

    /// 票据被顶掉 / 被挡住之后改认了当前代。
    pub(crate) fn reclaimed(&mut self) {
        self.reclaims = self.reclaims.saturating_add(1);
    }

    /// 这一轮最终以沉默收尾的那道门。只记第一处：后面的出口都是它的后果。
    pub(crate) fn dropped(&mut self, reason: &'static str) {
        self.drop_reason.get_or_insert(reason);
    }

    pub(crate) fn hold_claim(&mut self, claim: LedgerClaim) {
        self.claim = Some(claim);
    }

    #[must_use]
    pub(crate) fn holds_claim(&self) -> bool {
        self.claim.is_some()
    }

    /// 把整本账（推迟计数、截止起点、去重占位）交给下一次重投，这一轮只留一个标记。
    pub(crate) fn hand_off(&mut self) -> Self {
        let moved = std::mem::take(self);
        self.handed_off = true;
        moved
    }

    #[must_use]
    pub(crate) fn handed_off(&self) -> bool {
        self.handed_off
    }

    /// 收尾：算结论、结清去重账。`spoke` = 这一轮的计划要发可见正文。
    pub(crate) fn finish(&mut self, planned: PlannedTurn, now: Instant) -> MustHandleOutcome {
        let outcome = self.outcome(planned, now);
        if let Some(claim) = self.claim.take() {
            claim.settle(outcome.answered());
        }
        outcome
    }

    #[must_use]
    pub(crate) fn outcome(&self, planned: PlannedTurn, now: Instant) -> MustHandleOutcome {
        let deferred_ms = self
            .first_defer_at
            .map_or(0, |first| now.saturating_duration_since(first).as_millis());
        let (outcome, reason) = match planned {
            PlannedTurn::Spoke => (
                if self.forced.is_some() {
                    "replied_after_deadline"
                } else if self.defers > 0 || self.reclaims > 0 {
                    "replied_after_defer"
                } else {
                    "replied"
                },
                self.forced.map_or("none", DeferReason::as_str),
            ),
            PlannedTurn::Silent { model_consulted } => (
                "not_replied",
                self.drop_reason.unwrap_or(if model_consulted {
                    "model_silent"
                } else {
                    UNATTRIBUTED
                }),
            ),
            PlannedTurn::Failed => ("not_replied", self.drop_reason.unwrap_or("planner_error")),
        };
        MustHandleOutcome {
            outcome,
            reason,
            defers: self.defers,
            reclaims: self.reclaims,
            deferred_ms,
        }
    }
}

/// 重投的事件：**就是原消息事件**（同一个事件号），标成"已经观察过"。
///
/// 同一个事件号让提示词历史（按事件号排除当前这条）、长期记忆暂存、撤回联动都自然
/// 对上；原文让 Core 的召回查询与第一次处理时一样。"已经观察过"让 Core 不再跑一次
/// 情绪 / 关系减量（§9.87 那条补交走的是同一个标记）。
#[must_use]
pub(crate) fn retry_event(original: &yunxi_core::WorldEvent) -> yunxi_core::WorldEvent {
    original.clone().mark_already_observed()
}

const YIELDED_CAPACITY: usize = 512;

#[derive(Default)]
struct Yielded {
    ids: std::collections::HashSet<yunxi_core::EventId>,
    order: VecDeque<yunxi_core::EventId>,
}

static YIELDED: LazyLock<Mutex<Yielded>> = LazyLock::new(Mutex::default);

/// 这个事件的这一轮让出去了：收尾时不能把它当成"读过、没说"结掉，
/// 同一个事件号还会再走一轮。
pub(crate) fn mark_yielded(event_id: yunxi_core::EventId) {
    let Ok(mut yielded) = YIELDED.lock() else {
        return;
    };
    if !yielded.ids.insert(event_id) {
        return;
    }
    yielded.order.push_back(event_id);
    while yielded.order.len() > YIELDED_CAPACITY {
        if let Some(oldest) = yielded.order.pop_front() {
            yielded.ids.remove(&oldest);
        }
    }
}

/// 取走"这一轮让出去了"的标记（每一轮收尾只问一次）。
#[must_use]
pub(crate) fn take_yielded(event_id: yunxi_core::EventId) -> bool {
    let Ok(mut yielded) = YIELDED.lock() else {
        return false;
    };
    let present = yielded.ids.remove(&event_id);
    if present {
        yielded.order.retain(|candidate| *candidate != event_id);
    }
    present
}

/// 在 Core 外面等 `wait`，再把重投事件交给 `submit`。返回是否投进去了。
pub(crate) fn spawn_retry<Submit, Fut>(
    wait: Duration,
    event: yunxi_core::WorldEvent,
    submit: Submit,
) -> kovi::tokio::task::JoinHandle<bool>
where
    Submit: FnOnce(yunxi_core::WorldEvent) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    kovi::tokio::spawn(async move {
        kovi::tokio::time::sleep(wait).await;
        submit(event).await
    })
}

/// 没有任何一道门认领的沉默。出现就说明又有一条静默出口没接上账本。
pub(crate) const UNATTRIBUTED: &str = "unattributed";

/// 规划器说要发，投递却没有 `[sent]`。不是模型选择沉默。
pub(crate) const DELIVERY_NOT_SENT: &str = "delivery_not_sent";

/// 第二道门的票据 / 节奏出口：它们不是"她选择不说"，而是基础设施没让她说。
const GATE_DROP_REASONS: &[&str] = &[
    UNATTRIBUTED,
    "missing_incoming_admission",
    "admission_scope_mismatch",
    "reclaim_failed",
    "scope_erased",
    "ticket_superseded",
    "route_storage_unavailable",
    "planner_error",
    "retry_submit_failed",
    "retry_evicted",
    DELIVERY_NOT_SENT,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlannedTurn {
    Spoke,
    Silent { model_consulted: bool },
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MustHandleOutcome {
    pub(crate) outcome: &'static str,
    pub(crate) reason: &'static str,
    pub(crate) defers: u32,
    pub(crate) reclaims: u32,
    pub(crate) deferred_ms: u128,
}

impl MustHandleOutcome {
    #[must_use]
    pub(crate) fn answered(self) -> bool {
        self.outcome != "not_replied"
    }

    /// 没答、而且是被门挡掉的：要用 warn 打出来。
    #[must_use]
    pub(crate) fn alarming(self) -> bool {
        !self.answered() && GATE_DROP_REASONS.contains(&self.reason)
    }
}

/// 必办去重的键：消息回合按平台无关的消息 id，宿主必办按事件 id。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MustHandleKey {
    Message(yunxi_core::MessageId),
    Event(yunxi_core::EventId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LedgerEntry {
    InFlight,
    Answered,
}

/// 为什么这一条不能再进规划器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Duplicate {
    AlreadyAnswered,
    InFlight,
}

impl Duplicate {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyAnswered => "duplicate_already_answered",
            Self::InFlight => "duplicate_in_flight",
        }
    }
}

const LEDGER_CAPACITY: usize = 2_048;

#[derive(Debug, Default)]
struct Ledger {
    entries: HashMap<MustHandleKey, LedgerEntry>,
    order: VecDeque<MustHandleKey>,
}

impl Ledger {
    fn claim(&mut self, key: MustHandleKey) -> Result<(), Duplicate> {
        match self.entries.get(&key) {
            Some(LedgerEntry::Answered) => return Err(Duplicate::AlreadyAnswered),
            Some(LedgerEntry::InFlight) => return Err(Duplicate::InFlight),
            None => {}
        }
        self.entries.insert(key, LedgerEntry::InFlight);
        self.order.push_back(key);
        while self.order.len() > LEDGER_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        Ok(())
    }

    fn settle(&mut self, key: MustHandleKey, answered: bool) {
        if answered {
            if let Some(entry) = self.entries.get_mut(&key) {
                *entry = LedgerEntry::Answered;
            }
            return;
        }
        if self.entries.remove(&key).is_some() {
            self.order.retain(|candidate| *candidate != key);
        }
    }
}

static LEDGER: LazyLock<Mutex<Ledger>> = LazyLock::new(Mutex::default);

/// 一条必办在规划器里的占位。没答就放掉（回合被取消时 `Drop` 也会放），
/// 答了就记成已答：同一条消息再被规划一次只会得到 `duplicate_already_answered`。
#[derive(Debug)]
pub(crate) struct LedgerClaim {
    key: Option<MustHandleKey>,
}

impl LedgerClaim {
    fn settle(mut self, answered: bool) {
        if let Some(key) = self.key.take()
            && let Ok(mut ledger) = LEDGER.lock()
        {
            ledger.settle(key, answered);
        }
    }
}

impl Drop for LedgerClaim {
    fn drop(&mut self) {
        if let Some(key) = self.key.take()
            && let Ok(mut ledger) = LEDGER.lock()
        {
            ledger.settle(key, false);
        }
    }
}

static PENDING_DELIVERY: LazyLock<Mutex<HashMap<yunxi_core::EventId, MustHandleTrace>>> =
    LazyLock::new(Mutex::default);

/// 规划器已经决定开口，但消息还没进发送。结论先押在这里，等观察者看到
/// 真正的 `[sent]` 再写成 `replied*`。没发出去就记 [`DELIVERY_NOT_SENT`] 并放掉占位。
pub(crate) fn stash_pending_delivery(event_id: yunxi_core::EventId, trace: MustHandleTrace) {
    let mut pending = PENDING_DELIVERY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.insert(event_id, trace);
}

/// `delivered` 为真才算答过。否则按没发出去结账，占位释放，同一条还能再答。
pub(crate) fn outcome_after_delivery(
    mut trace: MustHandleTrace,
    delivered: bool,
    now: Instant,
) -> MustHandleOutcome {
    if delivered {
        trace.finish(PlannedTurn::Spoke, now)
    } else {
        trace.dropped(DELIVERY_NOT_SENT);
        trace.finish(
            PlannedTurn::Silent {
                model_consulted: true,
            },
            now,
        )
    }
}

/// 取走押着的必办账。没有押账（普通沉默、已经在规划器里结过）返回 `None`。
pub(crate) fn take_pending_delivery(
    event_id: yunxi_core::EventId,
    delivered: bool,
) -> Option<MustHandleOutcome> {
    let mut pending = PENDING_DELIVERY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let trace = pending.remove(&event_id)?;
    Some(outcome_after_delivery(trace, delivered, Instant::now()))
}

/// 占住这条必办。账本锁坏了就放行：去重只是防重复，不能反过来挡住回复。
pub(crate) fn claim(key: MustHandleKey) -> Result<LedgerClaim, Duplicate> {
    let Ok(mut ledger) = LEDGER.lock() else {
        return Ok(LedgerClaim { key: None });
    };
    ledger.claim(key)?;
    Ok(LedgerClaim { key: Some(key) })
}

#[cfg(test)]
mod tests {
    use super::{
        DeferPolicy, DeferReason, DeferStep, Duplicate, MustHandleKey, MustHandleTrace,
        PlannedTurn, UNATTRIBUTED, claim,
    };
    use std::time::{Duration, Instant};

    const POLICY: DeferPolicy = DeferPolicy {
        budget: Duration::from_secs(10),
        min_retry: Duration::from_millis(100),
        max_retry: Duration::from_secs(2),
    };

    #[test]
    fn defers_back_off_and_stop_at_the_deadline() {
        let start = Instant::now();
        let mut trace = MustHandleTrace::default();
        let waits: Vec<_> = (0..6)
            .map(
                |step| match trace.defer(POLICY, None, start + Duration::from_millis(step)) {
                    DeferStep::Retry { wait, .. } => wait,
                    other => panic!("预算内必须给出重试：{other:?}"),
                },
            )
            .collect();
        assert_eq!(
            waits,
            [100, 200, 400, 800, 1_600, 2_000].map(Duration::from_millis),
            "没有剩余时间可依时按指数退避，封顶 max_retry"
        );
        assert!(matches!(
            trace.defer(POLICY, None, start + POLICY.budget),
            DeferStep::DeadlineReached { attempts: 6, .. }
        ));
    }

    #[test]
    fn a_gate_hint_is_honoured_but_never_outlives_the_budget() {
        let start = Instant::now();
        let mut trace = MustHandleTrace::default();
        assert_eq!(
            trace.defer(POLICY, Some(Duration::from_millis(3_500)), start),
            DeferStep::Retry {
                wait: Duration::from_millis(3_500),
                attempt: 1,
                budget_left: POLICY.budget,
            },
            "间隔还差多少就等多少，不被 max_retry 截成更多次唤醒"
        );
        match trace.defer(
            POLICY,
            Some(Duration::from_secs(60)),
            start + Duration::from_secs(8),
        ) {
            DeferStep::Retry {
                wait, budget_left, ..
            } => {
                assert_eq!(budget_left, Duration::from_secs(2));
                assert_eq!(wait, budget_left, "额度窗口还要一分钟也只等到预算为止");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            trace.defer(POLICY, Some(Duration::ZERO), start + Duration::from_secs(9)),
            DeferStep::Retry {
                wait: POLICY.min_retry,
                attempt: 3,
                budget_left: Duration::from_secs(1),
            },
            "边界上的 0 毫秒也至少睡 min_retry，避免空转"
        );
    }

    #[test]
    fn every_turn_ends_in_exactly_one_named_outcome() {
        let now = Instant::now();
        let quiet = MustHandleTrace::default();
        assert_eq!(quiet.outcome(PlannedTurn::Spoke, now).outcome, "replied");
        let silent = quiet.outcome(
            PlannedTurn::Silent {
                model_consulted: false,
            },
            now,
        );
        assert_eq!(silent.reason, UNATTRIBUTED);
        assert!(silent.alarming(), "没有门认领的沉默必须是告警级别");
        let consulted = quiet.outcome(
            PlannedTurn::Silent {
                model_consulted: true,
            },
            now,
        );
        assert_eq!(consulted.reason, "model_silent");
        assert!(!consulted.alarming(), "问过模型、她没说，不是门的问题");

        let mut deferred = MustHandleTrace::default();
        let _ = deferred.defer(POLICY, None, now);
        deferred.reclaimed();
        let replied = deferred.outcome(PlannedTurn::Spoke, now + Duration::from_millis(40));
        assert_eq!(replied.outcome, "replied_after_defer");
        assert_eq!((replied.defers, replied.reclaims), (1, 1));
        assert_eq!(replied.deferred_ms, 40);

        deferred.forced(DeferReason::RateWindowFull);
        let forced = deferred.outcome(PlannedTurn::Spoke, now);
        assert_eq!(forced.outcome, "replied_after_deadline");
        assert_eq!(forced.reason, "rate_window_full");

        let mut dropped = MustHandleTrace::default();
        dropped.dropped("scope_erased");
        dropped.dropped("later_consequence");
        let outcome = dropped.outcome(
            PlannedTurn::Silent {
                model_consulted: false,
            },
            now,
        );
        assert_eq!(outcome.reason, "scope_erased", "只记第一道门");
        assert!(outcome.alarming());
    }

    #[test]
    fn one_must_handle_message_is_answered_at_most_once() {
        let key = MustHandleKey::Message(yunxi_core::MessageId::new());
        let first = claim(key).expect("第一次进规划器要能占住");
        assert_eq!(claim(key).unwrap_err(), Duplicate::InFlight);

        let mut trace = MustHandleTrace::default();
        trace.hold_claim(first);
        assert!(trace.finish(PlannedTurn::Spoke, Instant::now()).answered());
        assert_eq!(
            claim(key).unwrap_err(),
            Duplicate::AlreadyAnswered,
            "答过的同一条不能因为推迟 / 改认再答一次"
        );
    }

    #[test]
    fn handing_off_moves_the_whole_trace_to_the_retry() {
        let start = Instant::now();
        let key = MustHandleKey::Message(yunxi_core::MessageId::new());
        let mut yielded = MustHandleTrace::default();
        let _ = yielded.defer(POLICY, None, start);
        yielded.hold_claim(claim(key).expect("应能占住"));
        let mut resumed = yielded.hand_off();
        assert!(yielded.handed_off(), "让出的那一轮只留标记、不打结论");
        assert!(!yielded.holds_claim());
        assert!(!resumed.handed_off());
        assert!(resumed.holds_claim(), "去重占位跟着重投走");
        assert!(
            matches!(
                resumed.defer(POLICY, None, start + POLICY.budget),
                DeferStep::DeadlineReached { attempts: 1, .. }
            ),
            "截止时间从第一次推迟算起，跨重投累计"
        );
        drop(resumed);
        assert!(claim(key).is_ok());
    }

    #[test]
    fn an_unanswered_or_cancelled_claim_is_released() {
        let key = MustHandleKey::Event(yunxi_core::EventId::new());
        let mut trace = MustHandleTrace::default();
        trace.hold_claim(claim(key).expect("应能占住"));
        let outcome = trace.finish(
            PlannedTurn::Silent {
                model_consulted: false,
            },
            Instant::now(),
        );
        assert!(!outcome.answered());
        let again = claim(key).expect("没答的那一轮要放掉占位，后面还能再处理");
        drop(again);
        assert!(claim(key).is_ok(), "回合被取消（占位被丢弃）也要放掉");
    }

    /// 规划器说开口不等于已经发出去。2026-10-23 的账本在 `[sent]` 之前就写了
    /// `replied_after_deadline`，同时静默记忆又记了一轮没说。
    #[test]
    fn ledger_is_not_answered_until_a_real_send() {
        let withheld_key = MustHandleKey::Message(yunxi_core::MessageId::new());
        let mut withheld_trace = MustHandleTrace::default();
        withheld_trace.forced(DeferReason::ScopeBusy);
        withheld_trace.hold_claim(claim(withheld_key).expect("应能占住"));
        let withheld = super::outcome_after_delivery(withheld_trace, false, Instant::now());
        assert_eq!(withheld.outcome, "not_replied");
        assert_eq!(withheld.reason, super::DELIVERY_NOT_SENT);
        assert!(!withheld.answered());
        assert!(withheld.alarming(), "没发出去是门的问题，不是模型沉默");
        assert!(
            claim(withheld_key).is_ok(),
            "没发出去必须把占位放掉，同一条还能再答"
        );

        let sent_key = MustHandleKey::Message(yunxi_core::MessageId::new());
        let mut sent_trace = MustHandleTrace::default();
        sent_trace.forced(DeferReason::RateWindowFull);
        sent_trace.hold_claim(claim(sent_key).expect("应能占住"));
        let sent = super::outcome_after_delivery(sent_trace, true, Instant::now());
        assert_eq!(sent.outcome, "replied_after_deadline");
        assert!(sent.answered());
        assert_ne!(sent.reason, "model_silent");
        assert_eq!(
            claim(sent_key).unwrap_err(),
            Duplicate::AlreadyAnswered,
            "真的发出去之后同一条不能再答一次"
        );

        let event_id = yunxi_core::EventId::new();
        let stashed_key = MustHandleKey::Event(event_id);
        let mut stashed = MustHandleTrace::default();
        stashed.hold_claim(claim(stashed_key).expect("应能占住"));
        super::stash_pending_delivery(event_id, stashed);
        assert_eq!(
            claim(stashed_key).unwrap_err(),
            Duplicate::InFlight,
            "发出去之前占位还在，不能被当成已经答过"
        );
        let taken = super::take_pending_delivery(event_id, false).expect("应能取回押着的账");
        assert_eq!(taken.reason, super::DELIVERY_NOT_SENT);
        assert!(claim(stashed_key).is_ok());
        assert!(super::take_pending_delivery(event_id, true).is_none());
    }
}
