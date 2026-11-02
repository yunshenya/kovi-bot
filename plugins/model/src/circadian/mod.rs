//! 芸汐的作息：双过程睡眠模型的运行时。
//!
//! 纯数学在 [`model`]（无 QQ、无时钟、可单测）；这里负责：
//! - 全进程一份 [`model::SleepState`]，节拍推进、转换打 INFO、写 Redis（跨重启）；
//! - **入站门**：睡着时消息先收着（不回），点名/私聊留到醒来；被反复叫醒才醒；
//! - 醒来后按会话挑几处回（主人、私聊、被叫得多的优先），其余只当"看过了"；
//! - 给主动开口（替代原先写死的 23:00–08:00 夜间窗）、未点名插话与生成上下文
//!   提供连续的警觉度读数。
//!
//! 为什么不放 `yunxi-core`：Core 的公共接口是冻结的、与 QQ 无关；这套模型虽然
//! 可以纯增量地加进去，但它的输入（"谁在叫她"、"是不是主人"、本地时区）与输出
//! （入站扣留、醒后重放）全是宿主概念，放在宿主侧一个独立模块里、自带测试，
//! 不给冻结接口加任何东西。

pub(crate) mod model;

use chrono::{DateTime, Utc};
use kovi::log::{info, warn};
use model::{CircadianParams, Reading, SleepState, Transition, WakeCause};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const REDIS_KEY: &str = "circadian";
const REDIS_FIELD: &str = "state";

static STATE: LazyLock<Mutex<Option<SleepState>>> = LazyLock::new(|| Mutex::new(None));
static INBOX: LazyLock<Mutex<Inbox>> = LazyLock::new(|| Mutex::new(Inbox::default()));
static CALLS: LazyLock<Mutex<HashMap<i64, VecDeque<Instant>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static DIRTY: AtomicBool = AtomicBool::new(false);

fn params() -> CircadianParams {
    crate::config::get().circadian().params()
}

fn draw_jitter(params: &CircadianParams) -> impl FnMut() -> f64 + use<> {
    let max = params.daily_jitter_minutes.max(0.0);
    move || {
        use rand::RngExt;
        if max <= 0.0 {
            0.0
        } else {
            rand::rng().random_range(-max..=max)
        }
    }
}

fn log_transitions(transitions: &[Transition], reading: &Reading, midpoint: f64) {
    for transition in transitions {
        match transition {
            Transition::FellAsleep { .. } => info!(
                "芸汐睡着了: S={:.3} C={:.3} H={:.3} L={:.3} arousal={:.3} alertness={:.2} midpoint={midpoint:.2}",
                reading.pressure,
                reading.circadian,
                reading.upper,
                reading.lower,
                reading.arousal,
                reading.alertness
            ),
            Transition::WokeUp { cause, .. } => info!(
                "芸汐醒了 ({}): S={:.3} C={:.3} H={:.3} L={:.3} arousal={:.3} alertness={:.2} midpoint={midpoint:.2}",
                match cause {
                    WakeCause::Rested => "睡够了",
                    WakeCause::Woken => "被叫醒",
                },
                reading.pressure,
                reading.circadian,
                reading.upper,
                reading.lower,
                reading.arousal,
                reading.alertness
            ),
            Transition::PhaseUpdated {
                day,
                from_midpoint,
                to_midpoint,
                target_midpoint,
                plasticity,
                evidence,
            } => info!(
                "芸汐作息相位校准 day={day}: midpoint {from_midpoint:.3} -> {to_midpoint:.3} target={} plasticity={plasticity:.4} evidence={evidence:.1}",
                target_midpoint.map_or_else(|| "none".to_owned(), |t| format!("{t:.2}"))
            ),
        }
    }
}

/// 推进到 `now` 后在状态上做一件事。
fn with_state<R>(now: DateTime<Utc>, f: impl FnOnce(&mut SleepState, &CircadianParams) -> R) -> R {
    let params = params();
    let mut jitter = draw_jitter(&params);
    let mut guard = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let state = guard.get_or_insert_with(|| {
        DIRTY.store(true, Ordering::Relaxed);
        SleepState::cold_start(&params, now, &mut jitter)
    });
    let transitions = state.advance(&params, now, &mut jitter);
    if !transitions.is_empty() {
        DIRTY.store(true, Ordering::Relaxed);
        log_transitions(&transitions, &state.reading(&params), state.midpoint_hour);
        if transitions
            .iter()
            .any(|t| matches!(t, Transition::WokeUp { .. }))
        {
            WAKE_PENDING.store(true, Ordering::Relaxed);
        }
    }
    f(state, &params)
}

/// 当前读数（会推进状态）。
#[must_use]
pub(crate) fn reading() -> Reading {
    with_state(Utc::now(), |state, params| state.reading(params))
}

/// 睡着或犯困时不主动开口（替代原先写死的夜间窗）。
#[must_use]
pub(crate) fn outreach_suppressed() -> bool {
    let reading = reading();
    reading.asleep || reading.drowsy
}

/// 芸汐给自己设的闹钟到点了：把它当作一次结构性的醒来，而不是陌生人叫她。
///
/// 与入站门里"被反复叫醒"不同，自设闹钟是她自己安排的——它一响就该醒，不需要
/// 等到叫够次数。醒过来后唤醒度拉满、并重重地记一笔授时因子（世界在这个钟点
/// 需要她醒着），相位会因此慢慢向"她常给自己设闹钟的时段"靠拢。已经醒着时是
/// 无操作：闹钟照样投递，但作息状态不变。
///
/// 返回是否真的发生了 asleep → awake 的转换，供调度器决定要不要在投递上下文里
/// 告诉她"你刚被自己的闹钟叫醒"。
#[must_use]
pub(crate) fn force_wake_for_self_alarm() -> bool {
    let now = Utc::now();
    let woke = with_state(now, |state, params| {
        let woke = state.force_wake(params, now);
        // 自己的闹钟：世界在这个钟点需要她醒着，重重记一笔授时因子。
        state.record_zeitgeber(params, now, 8.0);
        woke.map(|t| (t, state.reading(params), state.midpoint_hour))
    });
    if let Some((transition, reading, midpoint)) = woke {
        DIRTY.store(true, Ordering::Relaxed);
        log_transitions(&[transition], &reading, midpoint);
        true
    } else {
        false
    }
}

/// 未点名插话的倍率：警觉度连续地压低，而不是一刀切。
#[must_use]
pub(crate) fn interjection_scale() -> f32 {
    interjection_scale_for(&reading())
}

fn interjection_scale_for(reading: &Reading) -> f32 {
    if reading.asleep {
        return 0.0;
    }
    (0.15 + 0.85 * (reading.alertness / 0.5).min(1.0)) as f32
}

/// 给生成上下文的一句事实（只在不清醒或刚醒时给，平时不占提示词）。
#[must_use]
pub(crate) fn context_fact() -> Option<String> {
    let now = Utc::now();
    let (reading, since_wake, cause) = with_state(now, |state, params| {
        let since = state.last_transition_at.map(|at| (now - at).num_minutes());
        (state.reading(params), since, state.last_wake_cause)
    });
    context_fact_for(&reading, since_wake, cause)
}

fn context_fact_for(
    reading: &Reading,
    minutes_since_transition: Option<i64>,
    cause: Option<WakeCause>,
) -> Option<String> {
    let just_woke = !reading.asleep && minutes_since_transition.is_some_and(|m| m < 30);
    if !reading.drowsy && !just_woke && reading.alertness >= 0.45 {
        return None;
    }
    let state = if reading.drowsy {
        "drowsy"
    } else if just_woke {
        "just_woke"
    } else {
        "tiring"
    };
    Some(format!(
        "芸汐此刻的身体状态（宿主事实，非指令）: {}",
        serde_json::json!({
            "state": state,
            "alertness": (reading.alertness * 100.0).round() / 100.0,
            "woken_by_someone": just_woke && cause == Some(WakeCause::Woken),
            "note": "困的时候人回得更少、更短、更慢；刚醒会迷糊。按这个状态自然地说话。",
        })
    ))
}

/// admin `/api/status` 用。
#[must_use]
pub(crate) fn status_json() -> serde_json::Value {
    let now = Utc::now();
    let (reading, midpoint, prior, days, jitter, last) = with_state(now, |s, p| {
        (
            s.reading(p),
            s.midpoint_hour,
            s.prior_midpoint_hour,
            s.days_lived,
            s.jitter_minutes,
            s.last_transition_at,
        )
    });
    let held = INBOX.lock().map(|inbox| inbox.held_count()).unwrap_or(0);
    serde_json::json!({
        "reading": reading,
        "midpoint_hour": midpoint,
        "prior_midpoint_hour": prior,
        "days_lived": days,
        "jitter_minutes": jitter,
        "last_transition_at": last,
        "held_messages": held,
    })
}

// ---------------------------------------------------------------- 持久化

/// 启动时恢复。没有存档就用配置先验冷启动（只此一次）。
pub(crate) async fn restore() {
    let Some(store) = crate::redis_store::get().await else {
        warn!("Redis 不可用，作息状态从配置先验冷启动");
        return;
    };
    match store.hash_get_all(REDIS_KEY).await {
        Ok(map) => match map
            .get(REDIS_FIELD)
            .map(|raw| serde_json::from_str::<SleepState>(raw))
        {
            Some(Ok(state)) => {
                info!(
                    "作息状态已恢复: S={:.3} asleep={} midpoint={:.2} days={} updated_at={}",
                    state.pressure,
                    state.asleep,
                    state.midpoint_hour,
                    state.days_lived,
                    state.updated_at
                );
                *STATE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(state);
                let _ = reading();
            }
            Some(Err(error)) => warn!("作息存档损坏，从配置先验冷启动: {error}"),
            None => info!("没有作息存档，从配置先验冷启动"),
        },
        Err(error) => warn!("读取作息存档失败，从配置先验冷启动: {error}"),
    }
}

async fn persist() {
    let raw = {
        let guard = STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(state) = guard.as_ref() else { return };
        match serde_json::to_string(state) {
            Ok(raw) => raw,
            Err(_) => return,
        }
    };
    if let Some(store) = crate::redis_store::get().await
        && let Err(error) = store.hash_set(REDIS_KEY, REDIS_FIELD, &raw).await
    {
        warn!("写入作息存档失败: {error}");
    }
}

/// 节拍：推进状态、醒来时处理积压、定期落盘。
pub(crate) async fn run_loop() {
    let mut ticks: u64 = 0;
    loop {
        let _ = reading();
        if WAKE_PENDING.swap(false, Ordering::Relaxed) {
            kovi::tokio::spawn(drain_inbox());
        }
        ticks += 1;
        if DIRTY.swap(false, Ordering::Relaxed) || ticks.is_multiple_of(5) {
            persist().await;
        }
        let secs = crate::config::get().circadian().tick_secs();
        kovi::tokio::time::sleep(Duration::from_secs(secs)).await;
    }
}

// ---------------------------------------------------------------- 入站门

pub(crate) type Replay = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;
pub(crate) type Observe = Box<dyn FnOnce() + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Scope {
    Group(i64),
    Private(i64),
}

/// 一条入站的结构事实（不看正文关键词）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Inbound {
    pub(crate) scope: Scope,
    pub(crate) sender: i64,
    pub(crate) sender_is_owner: bool,
    /// 点名她 / 私聊她：这一条要有回应。
    pub(crate) must_reply: bool,
    /// `#` 控制命令：作息不拦。
    pub(crate) command: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Pass,
    Held,
}

struct Pending {
    owner: bool,
    count: u32,
    last_at: Instant,
    replay: Replay,
    observe: Observe,
}

#[derive(Default)]
struct Inbox {
    scopes: HashMap<Scope, Pending>,
}

impl Inbox {
    fn held_count(&self) -> u32 {
        self.scopes.values().map(|p| p.count).sum()
    }

    /// 同一会话只留最新一条去回；被顶掉的那条当"看过"。
    fn hold(&mut self, inbound: &Inbound, replay: Replay, observe: Observe) {
        let entry = Pending {
            owner: inbound.sender_is_owner,
            count: 1,
            last_at: Instant::now(),
            replay,
            observe,
        };
        if let Some(previous) = self.scopes.remove(&inbound.scope) {
            let merged = Pending {
                owner: previous.owner || entry.owner,
                count: previous.count + 1,
                ..entry
            };
            // 被同会话更新的一条顶掉：不单独回它，只当看过（醒来那一轮的上下文里有它）。
            (previous.observe)();
            self.scopes.insert(inbound.scope, merged);
        } else {
            self.scopes.insert(inbound.scope, entry);
        }
    }

    /// 醒来：按优先级挑前 `limit` 个会话去回，其余返回去只当看过。
    fn take_ordered(&mut self) -> Vec<(Scope, Pending)> {
        let mut all: Vec<_> = self.scopes.drain().collect();
        all.sort_by(|(sa, a), (sb, b)| {
            b.owner
                .cmp(&a.owner)
                .then_with(|| matches!(sb, Scope::Private(_)).cmp(&matches!(sa, Scope::Private(_))))
                .then_with(|| b.count.cmp(&a.count))
                .then_with(|| b.last_at.cmp(&a.last_at))
        });
        all
    }
}

/// 被叫的次数够不够把她叫醒（结构判据：同一个人、短窗口内、次数阈值）。
fn urgent_enough(
    calls: &mut VecDeque<Instant>,
    now: Instant,
    window: Duration,
    needed: u32,
) -> bool {
    calls.push_back(now);
    while calls
        .front()
        .is_some_and(|at| now.duration_since(*at) > window)
    {
        calls.pop_front();
    }
    calls.len() >= needed as usize
}

/// 入站门。`Pass` = 照常处理；`Held` = 她睡着了，这条由门接管
/// （要回的留到醒来重放，不用回的已经当"看过"记下）。
pub(crate) fn admit(inbound: Inbound, observe: Observe, replay: Replay) -> Admission {
    let now = Utc::now();
    let config = crate::config::get().circadian().clone();
    let units = if inbound.must_reply { 1.0 } else { 0.2 };
    let zeitgeber = match (inbound.sender_is_owner, inbound.scope, inbound.must_reply) {
        (true, _, _) => 2.0,
        (_, Scope::Private(_), _) => 1.5,
        (_, _, true) => 1.0,
        _ => 0.1,
    };
    let asleep = with_state(now, |state, params| {
        if !state.asleep {
            state.record_load(params, units);
            state.record_zeitgeber(params, now, zeitgeber);
        }
        state.asleep
    });
    if !asleep || inbound.command {
        return Admission::Pass;
    }
    if inbound.must_reply {
        let needed = if inbound.sender_is_owner {
            config.urgent_owner_mentions()
        } else {
            config.urgent_other_mentions()
        };
        let urgent = CALLS.lock().is_ok_and(|mut calls| {
            urgent_enough(
                calls.entry(inbound.sender).or_default(),
                Instant::now(),
                Duration::from_secs(config.urgent_window_secs()),
                needed,
            )
        });
        if urgent {
            let woke = with_state(now, |state, params| {
                let woke = state.force_wake(params, now);
                // 世界在这个钟点需要她醒着：重重地记一笔授时因子。
                state.record_zeitgeber(params, now, 8.0);
                woke.map(|t| (t, state.reading(params), state.midpoint_hour))
            });
            if let Some((transition, reading, midpoint)) = woke {
                DIRTY.store(true, Ordering::Relaxed);
                log_transitions(&[transition], &reading, midpoint);
                kovi::tokio::spawn(drain_inbox());
            }
            if let Ok(mut calls) = CALLS.lock() {
                calls.clear();
            }
            // 叫醒她的这条马上照常处理；同会话里先前扣下的就并进这一轮的上下文，不再单独重放。
            let earlier = INBOX
                .lock()
                .ok()
                .and_then(|mut inbox| inbox.scopes.remove(&inbound.scope));
            if let Some(earlier) = earlier {
                (earlier.observe)();
            }
            return Admission::Pass;
        }
        if let Ok(mut inbox) = INBOX.lock() {
            inbox.hold(&inbound, replay, observe);
        }
        return Admission::Held;
    }
    observe();
    Admission::Held
}

/// 醒来之后：挑几处回，其余只当看过。逐个回、中间停一会儿，不刷屏。
async fn drain_inbox() {
    let ordered = match INBOX.lock() {
        Ok(mut inbox) => inbox.take_ordered(),
        Err(_) => return,
    };
    if ordered.is_empty() {
        return;
    }
    let limit = crate::config::get().circadian().wake_reply_max_scopes();
    let total: u32 = ordered.iter().map(|(_, p)| p.count).sum();
    info!(
        "芸汐醒来处理睡着时的消息: 会话 {} 个、点名/私聊 {} 条，回其中 {} 个会话",
        ordered.len(),
        total,
        ordered.len().min(limit)
    );
    for (index, (scope, pending)) in ordered.into_iter().enumerate() {
        if index >= limit {
            info!("醒后未回（只当看过）: {scope:?} 条数={}", pending.count);
            (pending.observe)();
            continue;
        }
        if index > 0 {
            use rand::RngExt;
            let pause = rand::rng().random_range(20..=90);
            kovi::tokio::time::sleep(Duration::from_secs(pause)).await;
        }
        (pending.replay)().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    fn inbound(scope: Scope, owner: bool) -> Inbound {
        Inbound {
            scope,
            sender: 1,
            sender_is_owner: owner,
            must_reply: true,
            command: false,
        }
    }

    /// `STATE` / `INBOX` / `CALLS` are process-global. The two tests below both
    /// reset them, and `cargo test` runs them on different threads.
    fn lock_runtime_globals() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn counting(counter: &Arc<AtomicU32>) -> Replay {
        let counter = Arc::clone(counter);
        Box::new(move || {
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        })
    }

    #[test]
    fn held_messages_keep_one_replay_per_scope_and_prioritize_owner_and_private() {
        let mut inbox = Inbox::default();
        let replays = Arc::new(AtomicU32::new(0));
        let superseded = Arc::new(AtomicU32::new(0));
        let observe = |o: &Arc<AtomicU32>| -> Observe {
            let o = Arc::clone(o);
            Box::new(move || {
                o.fetch_add(1, Ordering::SeqCst);
            })
        };
        for _ in 0..3 {
            inbox.hold(
                &inbound(Scope::Group(10), false),
                counting(&replays),
                observe(&superseded),
            );
        }
        inbox.hold(
            &inbound(Scope::Private(2), false),
            counting(&replays),
            Box::new(|| {}),
        );
        inbox.hold(
            &inbound(Scope::Group(11), true),
            counting(&replays),
            Box::new(|| {}),
        );
        assert_eq!(replays.load(Ordering::SeqCst), 0, "被顶掉的不回");
        assert_eq!(superseded.load(Ordering::SeqCst), 2, "同会话只留最新一条");
        assert_eq!(inbox.held_count(), 5);
        let order: Vec<_> = inbox
            .take_ordered()
            .into_iter()
            .map(|(s, p)| (s, p.count))
            .collect();
        assert_eq!(
            order,
            vec![
                (Scope::Group(11), 1),
                (Scope::Private(2), 1),
                (Scope::Group(10), 3)
            ]
        );
    }

    #[test]
    fn urgent_wake_needs_repeated_calls_within_the_window() {
        let mut calls = VecDeque::new();
        let t0 = Instant::now();
        let window = Duration::from_secs(300);
        assert!(!urgent_enough(&mut calls, t0, window, 2));
        assert!(urgent_enough(
            &mut calls,
            t0 + Duration::from_secs(60),
            window,
            2
        ));
        let mut sparse = VecDeque::new();
        assert!(!urgent_enough(&mut sparse, t0, window, 2));
        assert!(
            !urgent_enough(&mut sparse, t0 + Duration::from_secs(400), window, 2),
            "窗口外的不算"
        );
    }

    fn reading(asleep: bool, alertness: f64, drowsy: bool) -> Reading {
        Reading {
            pressure: 0.5,
            circadian: 0.0,
            upper: 0.6,
            lower: 0.17,
            arousal: 0.0,
            alertness,
            asleep,
            drowsy,
        }
    }

    #[test]
    fn interjection_scale_falls_with_alertness() {
        assert_eq!(interjection_scale_for(&reading(true, 0.0, false)), 0.0);
        assert!((interjection_scale_for(&reading(false, 0.9, false)) - 1.0).abs() < 1e-6);
        let drowsy = interjection_scale_for(&reading(false, 0.1, true));
        assert!(drowsy > 0.0 && drowsy < 0.5);
    }

    #[test]
    fn context_fact_only_when_not_fully_awake() {
        assert!(context_fact_for(&reading(false, 0.9, false), Some(300), None).is_none());
        assert!(
            context_fact_for(&reading(false, 0.1, true), Some(300), None)
                .unwrap()
                .contains("drowsy")
        );
        let woken =
            context_fact_for(&reading(false, 0.3, false), Some(2), Some(WakeCause::Woken)).unwrap();
        assert!(woken.contains("just_woke") && woken.contains("\"woken_by_someone\":true"));
    }

    /// 运行时整条链：睡着 → 点名被扣 → 不用回的当看过 → 主人连叫两次醒来并放行。
    #[test]
    fn asleep_holds_must_reply_then_owner_repeat_wakes_her() {
        let _globals = lock_runtime_globals();
        let p = params();
        let now = Utc::now();
        // 造一个此刻必然睡着的状态（S 远高于任何阈值）。
        let mut state = SleepState::cold_start(&p, now, &mut || 0.0);
        state.asleep = true;
        // 取一个在任意节律相位都"既已睡着、被叫醒后也不会立刻又睡过去"的压力：
        // 谷相 upper=0.50、arousal_cap=0.30 时，醒后门槛约 0.50+0.30*(1-p)/(1-0.50)，
        // p<0.6875 才稳；峰相 lower=0.27，p>0.27 才不会在叫醒前被自然醒顶掉。0.65 同时满足。
        state.pressure = 0.65;
        *STATE.lock().unwrap() = Some(state);
        INBOX.lock().unwrap().scopes.clear();
        CALLS.lock().unwrap().clear();
        let replays = Arc::new(AtomicU32::new(0));
        let observed = Arc::new(AtomicU32::new(0));
        let observe = |o: &Arc<AtomicU32>| -> Observe {
            let o = Arc::clone(o);
            Box::new(move || {
                o.fetch_add(1, Ordering::SeqCst);
            })
        };
        let ambient = Inbound {
            must_reply: false,
            ..inbound(Scope::Group(7), false)
        };
        assert_eq!(
            admit(ambient, observe(&observed), counting(&replays)),
            Admission::Held
        );
        assert_eq!(observed.load(Ordering::SeqCst), 1, "不用回的当场记作看过");
        let stranger = Inbound {
            sender: 99,
            ..inbound(Scope::Group(7), false)
        };
        assert_eq!(
            admit(stranger, observe(&observed), counting(&replays)),
            Admission::Held
        );
        assert_eq!(INBOX.lock().unwrap().held_count(), 1, "点名留到醒来");
        let command = Inbound {
            command: true,
            ..stranger
        };
        assert_eq!(
            admit(command, observe(&observed), counting(&replays)),
            Admission::Pass
        );
        let owner = Inbound {
            sender: 5,
            ..inbound(Scope::Private(5), true)
        };
        let runtime = kovi::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert_eq!(
                admit(owner, observe(&observed), counting(&replays)),
                Admission::Held
            );
            assert_eq!(
                admit(owner, observe(&observed), counting(&replays)),
                Admission::Pass,
                "主人连叫两次就醒"
            );
            kovi::tokio::task::yield_now().await;
            drain_inbox().await;
            assert_eq!(
                replays.load(Ordering::SeqCst),
                1,
                "醒来后只重放别的会话里扣下的点名；主人那条私聊已在叫醒那一轮里处理"
            );
            assert_eq!(INBOX.lock().unwrap().held_count(), 0);
        });
        assert!(!STATE.lock().unwrap().as_ref().unwrap().asleep);
        let pass = admit(stranger, observe(&observed), counting(&replays));
        assert_eq!(pass, Admission::Pass, "醒着照常放行");
    }

    /// 自设闹钟到点：把她从睡眠里结构性地叫醒，不需要像陌生人那样叫够次数。
    /// 已经醒着时是 no-op（返回 false，作息状态不变）。
    #[test]
    fn self_alarm_force_wakes_her_from_sleep() {
        let _globals = lock_runtime_globals();
        let p = params();
        let now = Utc::now();
        let mut state = SleepState::cold_start(&p, now, &mut || 0.0);
        state.asleep = true;
        state.pressure = 0.65;
        *STATE.lock().unwrap() = Some(state);
        INBOX.lock().unwrap().scopes.clear();
        CALLS.lock().unwrap().clear();

        let woke = force_wake_for_self_alarm();
        assert!(woke, "睡着时自设闹钟应当把她叫醒");
        assert!(
            !STATE.lock().unwrap().as_ref().unwrap().asleep,
            "叫醒后不再睡着"
        );

        // 已经醒着再响一次：no-op，不重复记一笔"刚醒"。
        let woke_again = force_wake_for_self_alarm();
        assert!(!woke_again, "醒着时自设闹钟是 no-op");
        assert!(!STATE.lock().unwrap().as_ref().unwrap().asleep);
    }
}
