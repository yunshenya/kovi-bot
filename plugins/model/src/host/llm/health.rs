//! 模型供应商的可用性：进程级状态，**唯一写入点是网关**（回合状态机里那次
//! `round_trip_model_request`；搬进 `host` 后，它的调用点将是这里自己）。
//!
//! ## 为什么需要它
//!
//! 2026-09-23 起生产上的对话模型账户余额转负，上游对**每一次**调用都回
//! `HTTP 402 Payment Required: 余额不足`，一直到 09-24 深夜都是如此。这件事在日志里
//! 并非不可见——三天 1,219 条 `[ERROR]`——但**没有任何一个信号说「模型不可用」**：
//! `health_check` 只探 PostgreSQL 与「密钥字符串在不在」，于是每 5 分钟照旧打印
//! `[HEALTH] 系统运行正常`，连打了近两天。也就是说：**故障被自己的重复淹掉了**，
//! 翻日志的人看到的是一片同样的三行，而不是「她哑了」。
//!
//! 这一层补两件事，各有一个明确读者：
//!
//! 1. **一个可读的结论**（[`outage`]）：连续失败多少次、哪个状态码、从什么时候开始、
//!    期间挡下多少次——`health_check` 直接读它（于是 `[HEALTH]` 与 `#health` 都说得
//!    出这句话），而不是自己去探一次网络；
//! 2. **一个有界的出网闸**（[`breaker_error`]）：供应商已经明确拒收（鉴权/计费类的
//!    终态错误）时不再每次调用都出网，冷却窗口内直接失败。
//!
//! ## 判据只用观测到的结果，不猜
//!
//! 只有在「连续若干次调用**全部**是终态失败，且此后没有一次成功」时才说不可用。
//! 空闲期没有调用 ⇒ 不报警；也不会因为「太久没有读数」而误报。反过来，一旦真的
//! 出现过终态失败，就一直说到下一次成功为止——这正是运维需要的那句话。

use chrono::{DateTime, Local};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tracing::info;

/// 连续多少次终态失败才认定「供应商不可用」。
///
/// 3 而不是 1：单次 401/403 可能只是密钥轮换的中间态，而「连着三次同一种终态拒绝」
/// 已经不是抖动。这个数与 `model.fallback.max_model_attempts` 无关——那个管的是
/// **一次调用内部**的重试，这里管的是**跨调用**的观测。
const OUTAGE_STREAK: u32 = 3;

/// 熔断的冷却窗口：第一次 60 秒，之后每次翻倍，封顶 5 分钟。
///
/// 封顶取 5 分钟，因为它同时是**恢复延迟的上界**：账户充值之后她最多哑 5 分钟就自己
/// 接上。取更短则什么也拦不住（生产在这条线上一天 880 次调用，平均每 100 秒一次），
/// 取更长则充值后要干等。
const BREAKER_BASE_COOLDOWN: Duration = Duration::from_secs(60);
const BREAKER_MAX_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// 熔断期间「仍不可用」这条汇总日志的最小间隔。挡下的调用本身不逐条打日志——
/// 那正是这一层要消灭的东西。
const SUPPRESSED_LOG_WINDOW: Duration = Duration::from_secs(10 * 60);

/// 探活窗口：冷却到点后只放**一条**调用出去试，其余在窗口内继续挡下。
///
/// 少了它，冷却到点等于把闸整个打开——并发的那几条会一起冲向一个刚刚还在拒绝的
/// 供应商，「有界出网」就不成立了。
///
/// **代价写清楚**：探活期间进来的调用（包括一条本来会成功的用户可见回复）也会被
/// 挡下，所以这个窗口就是这条闸的误伤半径，必须短。30 秒是按「一次探活的往返通常
/// 不到 1 秒、而整请求超时是 60 秒」取的：正常情况足够让探活得结论；同时它也是
/// 下限保护——探活那条要是卡住了，过了窗口再放一条，闸不会永久关死。
const PROBE_WINDOW: Duration = Duration::from_secs(30);

/// **供应商明确拒绝**的状态码：鉴权与计费类，重试也好、换个时间也好，都不会变。
///
/// 显式列举而**不是**「所有不可重试的 4xx」：400 / 404 / 413 / 422 说的是
/// 「这一次的请求有问题」（超上下文、endpoint 配错、图片撑爆请求体），供应商本身
/// 好得很。把它们也算进来，连续三次请求体错误就会把整条链路熔断掉——把一次局部
/// 错误升级成「这一段时间不许调模型」，而且健康检查会跟着报假警。
pub(crate) fn is_provider_rejection(status: u16) -> bool {
    matches!(status, 401..=403)
}

/// 给主人的**一句处置建议**：按状态码分开，不写一句通用的兜底话。
///
/// 为什么必须分开：2026-12-03 生产上撞到的是 `401 API key is disabled`（上游把
/// 那把密钥停用了），而当时告警给的是"通常是账户余额不足（HTTP 402），充值后会自动
/// 恢复"——**照它做就是把钱充进一个根本不缺钱的账户**，真正要做的换密钥反而没提。
/// 一句错建议比没有建议更贵：它会把排查引到另一条路上。
pub(crate) fn advice_for(status: u16) -> &'static str {
    match status {
        402 => "余额不足（HTTP 402）：充值后会自动恢复，不需要重启。",
        401 => "401 是上游拒收这把密钥（被停用、过期或没有权限），充值不会解决它。",
        403 => "403 是上游拒绝了这次访问（密钥无权限、被封禁或区域限制），充值通常也不会解决它。",
        _ => "",
    }
}

/// 供应商不可用的快照。字段都是给人读的：状态码、上游原文、时间、次数。
#[derive(Debug, Clone)]
pub(crate) struct ProviderOutage {
    /// 最近一次的 HTTP 状态码。
    pub(crate) status: u16,
    /// 上游返回的原文（已由网关截断）。
    pub(crate) detail: String,
    /// 连续终态失败的次数。
    pub(crate) consecutive: u32,
    /// 这一段连续失败的起点。
    pub(crate) since: DateTime<Local>,
    /// 最近一次失败的时刻。
    pub(crate) last_at: DateTime<Local>,
    /// 这一段里被熔断挡下、**根本没有出网**的调用次数。
    pub(crate) suppressed: u64,
    /// 故障段序号：进程内单调递增，每进入一段新的不可用加一。
    ///
    /// 给需要「这一段已经通知过人了」的消费方用（余额告警）：它们按 60 秒的节奏
    /// 轮询，没有段号就只能靠时间去猜，而时间猜法在冷却抖动时会重复发消息。
    ///
    /// **不随 [`reset_state`] 归零**：reload 只是重置观察基线，不是恢复；归零会让
    /// 下一段故障的编号与上一段重复，按段去重的告警就会沉默。
    pub(crate) segment: u64,
}

impl ProviderOutage {
    /// 给 `[HEALTH]` / `#health` / 管理员私聊用的一句话。
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        let mut text = format!(
            "外部对话模型不可用：连续 {} 次调用失败（HTTP {} {}），自 {} 起没有一次成功",
            self.consecutive,
            self.status,
            self.detail,
            self.since.format("%m-%d %H:%M:%S"),
        );
        if self.suppressed > 0 {
            text.push_str(&format!(
                "；期间已挡下 {} 次重复调用（最近一次 {}）",
                self.suppressed,
                self.last_at.format("%H:%M:%S"),
            ));
        }
        text
    }
}

struct State {
    /// 连续终态失败次数；一次成功就归零。
    streak: u32,
    status: u16,
    detail: String,
    /// 当前这一段连续失败的起点（`streak == 0` 时无意义）。
    since: Option<DateTime<Local>>,
    last_at: Option<DateTime<Local>>,
    /// 当前冷却长度；每次熔断翻倍，成功后退回基值。
    cooldown: Duration,
    /// 熔断窗口的结束时刻；`None` 表示闸是开的（允许出网）。
    open_until: Option<Instant>,
    /// 探活窗口的结束时刻：冷却到点后只放**一条**调用出去试，其余在窗口内继续挡下。
    probing_until: Option<Instant>,
    suppressed: u64,
    last_suppressed_log: Option<Instant>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            streak: 0,
            status: 0,
            detail: String::new(),
            since: None,
            last_at: None,
            cooldown: BREAKER_BASE_COOLDOWN,
            open_until: None,
            probing_until: None,
            suppressed: 0,
            last_suppressed_log: None,
        }
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

/// 故障段号的单调计数器。
///
/// 与 `State` 分开：`reset_state()` 会清零 `State`（换号 / 改配置），但段号**不能
/// 回退**——回退会让 reload 之后的下一段故障撞上上一段的编号，而告警正是按段号
/// 去重的，撞号的结果是"新故障被当成通知过的旧故障"而沉默。
static OUTAGE_SEGMENT: AtomicU64 = AtomicU64::new(0);

fn lock() -> MutexGuard<'static, State> {
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 清空供应商可用性状态。**切换账号 / 端点 / 模型后必须调用。**
///
/// 这份状态没有 (provider, 账号, 模型) 维度，是进程级单份；换号后继续沿用
/// 旧号的连续失败，会把新号一起挡在冷却里最长 5 分钟。切换是人为的低频动作，
/// 直接清零比给状态加维度简单得多，也不会误伤。
///
/// 测试里要先拿 `STATE_TEST_LOCK`：否则一个配置/凭据用例在健康用例的
/// `record_terminal_failure` 与 `breaker_error` 之间清状态，会让后者随机变绿。
pub(crate) fn reset_state() {
    #[cfg(test)]
    {
        let _guard = STATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_state_unlocked();
    }
    #[cfg(not(test))]
    reset_state_unlocked();
}

fn reset_state_unlocked() {
    *lock() = State::default();
}

/// 记一次**成功**的调用：清掉连续段，闸回退到基值。
///
/// 只在网关真的拿到并解析出一份可用响应时调用；HTTP 200 但解析失败不算——
/// 那种情况供应商是通的，问题在别处（网关那行 `terminal=parse_error` 管它）。
pub(crate) fn record_call_success() {
    let mut state = lock();
    let recovered = state.streak >= OUTAGE_STREAK;
    let failures = state.streak;
    state.streak = 0;
    state.status = 0;
    state.detail.clear();
    state.since = None;
    state.last_at = None;
    state.cooldown = BREAKER_BASE_COOLDOWN;
    state.open_until = None;
    state.probing_until = None;
    // 挡下的计数属于**刚刚结束的那一段**。不归零的话，下一段故障的汇总会带着
    // 上一段的次数，而 `since` 是新段的——两个字段指向不同的段，读数就没法归因了。
    state.suppressed = 0;
    drop(state);
    if recovered {
        RECOVERED_SEQ.fetch_add(1, Ordering::AcqRel);
        info!("模型供应商已恢复：此前连续失败 {failures} 次，现在一次成功调用已接上");
    }
}

/// 真·恢复次数：每次「从不可用转回可用」（一次成功调用）加一。
///
/// 与 [`State`] 分开是刻意的：[`reset_state`] 会清零整个 `State`（换号 / 改配置
/// 后重置观察基线），那**不是**恢复，只是重新开始观察。恢复信号如果住在 `State`
/// 里，一次 `POST /api/config/reload` 就会让看门狗误报「已恢复」——2026-11-28 在
/// 余额仍然耗尽的情况下真的发生过一次。独立计数器只由真实成功推进。
static RECOVERED_SEQ: AtomicU64 = AtomicU64::new(0);

/// 当前的真·恢复次数；消费方用「是否比上次看到的大」判断恢复。
pub(crate) fn recovered_seq() -> u64 {
    RECOVERED_SEQ.load(Ordering::Acquire)
}

/// 记一次**终态**失败（HTTP 401/402/403 这类重试也不会变的上游拒绝）。
///
/// 调用方只该在确定「不会再重试同一个状态码」时调它——网关那处 `retryable=false`
/// 的分支。可重试的失败（5xx / 429 / 超时）不进这一层：它们会自己变好，
/// 拿来判定「不可用」就是误报。
///
/// 返回值 = **这个失败是否已经由本层报过**。进入不可用那一刻喊一次、此后按窗口
/// 汇总，所以"已经在不可用段里"的那些调用不该再各自打一行日志——那正是把结论
/// 重新淹掉的方式。调用方拿这个布尔值决定要不要报（见 `ModelCallFailure`）。
pub(crate) fn record_terminal_failure(status: u16, detail: &str) -> bool {
    let now = Instant::now();
    let mut state = lock();
    // 落到这一次失败之前就已经在"不可用"段里了 ⇒ 已经报过。
    let already_reported = state.streak >= OUTAGE_STREAK;
    state.streak = state.streak.saturating_add(1);
    state.status = status;
    state.detail = detail.to_owned();
    state.last_at = Some(Local::now());
    if state.since.is_none() {
        state.since = state.last_at;
    }
    if state.streak < OUTAGE_STREAK {
        return already_reported;
    }
    // 认定不可用：开闸（挡下后续调用），并把冷却翻倍备用。
    // 刚跨过门槛的那一下才是"新的一段"：告警按段去重，段号只在这里推进，
    // 后续同一段的失败不会让它变，于是消费方不会重复通知。
    if state.streak == OUTAGE_STREAK {
        OUTAGE_SEGMENT.fetch_add(1, Ordering::AcqRel);
    }
    let cooldown_secs = state.cooldown.as_secs();
    state.open_until = Some(now + state.cooldown);
    state.cooldown = (state.cooldown * 2).min(BREAKER_MAX_COOLDOWN);
    state.last_suppressed_log = Some(now);
    // 只在**进入**这一段时喊一次；之后由 [`breaker_error`] 按窗口汇总。
    if state.streak != OUTAGE_STREAK {
        return already_reported;
    }
    let since = state
        .since
        .map(|at| at.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "?".to_owned());
    let detail = state.detail.clone();
    drop(state);
    eprintln!(
        "[ERROR] 模型供应商连续 {OUTAGE_STREAK} 次拒绝（HTTP {status} {detail}）\
         ——判定为不可用，接下来 {cooldown_secs} 秒不再出网；连续段自 {since} 起"
    );
    // 这一次是"进入不可用"那一下，由本层报掉了。
    true
}

/// 熔断闸：`Some(错误文案)` 表示**这次调用不出网**，直接按失败返回。
///
/// 返回的文案与真实失败同类（调用方靠 `is_model_error_response` 的前缀识别），
/// 但如实写明「未发出」，免得事后把挡下的调用当成上游的失败。
pub(crate) fn breaker_error() -> Option<String> {
    let now = Instant::now();
    let mut state = lock();
    if let Some(open_until) = state.open_until {
        if now < open_until {
            return Some(suppress(&mut state, now, open_until));
        }
        // 冷却到点：不是"把闸整个打开"，而是**放一条探活**出去。
        state.open_until = None;
        state.probing_until = Some(now + PROBE_WINDOW);
        return None;
    }
    // 探活那条还在飞：其余调用继续挡下。窗口过后还没结论就再放一条，
    // 免得探活自己卡住时闸被永久关死。
    if let Some(probing_until) = state.probing_until {
        if now < probing_until {
            return Some(suppress(&mut state, now, probing_until));
        }
        state.probing_until = Some(now + PROBE_WINDOW);
    }
    None
}

/// 记一次挡下：计数、按窗口汇总打日志，并给出调用方看到的错误文案。
fn suppress(state: &mut State, now: Instant, until: Instant) -> String {
    state.suppressed = state.suppressed.saturating_add(1);
    let should_log = state
        .last_suppressed_log
        .is_none_or(|last| now.duration_since(last) >= SUPPRESSED_LOG_WINDOW);
    if should_log {
        state.last_suppressed_log = Some(now);
    }
    let (streak, status, detail, suppressed, remaining) = (
        state.streak,
        state.status,
        state.detail.clone(),
        state.suppressed,
        until.saturating_duration_since(now).as_secs(),
    );
    if should_log {
        eprintln!(
            "[WARN] 模型供应商仍不可用（HTTP {status} {detail}）：\
             本次调用未发出，本段累计挡下 {suppressed} 次；{remaining} 秒后放行一次探活"
        );
    }
    format!(
        "模型请求未发出：供应商连续 {streak} 次拒绝（HTTP {status} {detail}），\
         熔断中，{remaining} 秒后放行一次探活"
    )
}

/// 当前的不可用快照；可用（或尚无定论）时返回 `None`。
pub(crate) fn outage() -> Option<ProviderOutage> {
    let state = lock();
    if state.streak < OUTAGE_STREAK {
        return None;
    }
    Some(ProviderOutage {
        status: state.status,
        detail: state.detail.clone(),
        consecutive: state.streak,
        since: state.since.unwrap_or_else(Local::now),
        last_at: state.last_at.unwrap_or_else(Local::now),
        suppressed: state.suppressed,
        segment: OUTAGE_SEGMENT.load(Ordering::Acquire),
    })
}

/// 这些用例共用一份全局状态，必须串行。
///
/// 锁与它保护的东西住在一起：凡是会改这份状态的测试（本模块的，
/// 以及 `model::utils` 里那条端到端验网关的）都先调 [`reset_for_test`]。
#[cfg(test)]
pub(crate) static STATE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// 清空供应商状态并返回串行锁。测试专用。
#[cfg(test)]
pub(crate) fn reset_for_test() -> MutexGuard<'static, ()> {
    let guard = STATE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *lock() = State::default();
    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这些用例共用一份全局状态，必须串行跑；各自再先把状态清干净。
    fn reset() -> MutexGuard<'static, ()> {
        reset_for_test()
    }

    #[test]
    fn a_single_terminal_failure_is_not_an_outage() {
        let _guard = reset();
        record_terminal_failure(402, "余额不足");
        assert!(
            outage().is_none(),
            "一次拒绝还不构成不可用——单次 401/403 可能只是密钥轮换的中间态"
        );
        assert!(
            breaker_error().is_none(),
            "没到门槛就不该挡调用；挡了等于把一个可恢复的失败变成静默"
        );
    }

    #[test]
    fn three_consecutive_terminal_failures_open_the_breaker_and_report_an_outage() {
        let _guard = reset();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        let outage = outage().expect("连续终态失败应判为不可用");
        assert_eq!(outage.status, 402);
        assert_eq!(outage.detail, "余额不足");
        assert_eq!(outage.consecutive, OUTAGE_STREAK);
        assert!(
            breaker_error().is_some(),
            "判定不可用之后必须真的挡下一次调用（否则这一层只是记账）"
        );
    }

    /// **变异对照**：把 `record_call_success` 里的 `streak = 0` 去掉 ⇒ 这条红。
    #[test]
    fn one_success_clears_the_outage_and_lets_calls_through_again() {
        let _guard = reset();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        assert!(outage().is_some());
        record_call_success();
        assert!(
            outage().is_none(),
            "成功一次就必须把不可用收回去——否则充了值她也一直说自己坏了"
        );
        assert!(breaker_error().is_none(), "恢复之后闸要开");
    }

    /// 换账号 / 换端点后必须能把旧号的连续失败清零。
    ///
    /// 变异：把 `reset_state_unlocked` 改成空函数 ⇒ 这条红。
    #[test]
    fn reset_state_clears_an_open_breaker() {
        let _guard = reset();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        assert!(breaker_error().is_some(), "先要真的进入冷却");
        super::reset_state_unlocked();
        assert!(breaker_error().is_none(), "清零后闸必须开");
        assert!(outage().is_none(), "清零后不能再报不可用");
    }

    /// **变异对照**：把 `record_call_success` 里新加的 `suppressed = 0` 去掉 ⇒ 这条红。
    #[test]
    fn the_suppressed_count_belongs_to_one_segment_only() {
        let _guard = reset();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        for _ in 0..4 {
            let _ = breaker_error();
        }
        assert_eq!(outage().expect("在不可用中").suppressed, 4);
        record_call_success();
        // 第二段故障：计数必须从零开始，否则汇总里的次数与 `since` 指向不同的段。
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        assert_eq!(
            outage().expect("第二段").suppressed,
            0,
            "挡下的次数属于「刚刚结束的那一段」；不归零就没法归因"
        );
    }

    /// 段号是告警去重的唯一依据：同一段只该让上层通知一次，断开后重新进入要换号。
    ///
    /// **变异对照**：把 `record_terminal_failure` 里的段号自增去掉 ⇒ 第二段
    /// 断言红（第二段仍报 1）；把它挪到"每次失败都加"⇒ 第一段不重复那句红。
    #[test]
    fn the_segment_number_changes_only_when_a_new_outage_begins() {
        let _guard = reset();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        let first = outage().expect("第一段").segment;
        assert!(first >= 1, "进入不可用就必须有段号（{first}）");
        // 同一段里继续失败、被挡下的调用都不该换段：换了上层就会重复通知。
        for _ in 0..2 {
            record_terminal_failure(402, "余额不足");
            let _ = breaker_error();
        }
        assert_eq!(
            outage().expect("仍在第一段").segment,
            first,
            "同一段里的后续失败不能推进段号，否则告警会重复发"
        );
        record_call_success();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        assert_eq!(
            outage().expect("第二段").segment,
            first + 1,
            "恢复后再次不可用是新的一段，必须换号才能再通知一次"
        );
    }

    /// reload 不是恢复：`reset_state` 清零 streak 后 `outage()` 会变回 `None`，
    /// 但供应商并没有好，恢复信号不能因此推进。
    ///
    /// 2026-11-28 真实发生过：余额仍然耗尽时执行了一次 `POST /api/config/reload`，
    /// 看门狗当场给主人发了「模型已恢复」——而下一分钟就又是 402。
    ///
    /// **变异对照**：把 `recovered_seq` 改回读 `outage().is_none()` ⇒ 这条红。
    #[test]
    fn a_config_reload_is_not_a_recovery() {
        let _guard = reset();
        let before = recovered_seq();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        // 等价于 config::install() 里的 health::reset_state()
        super::reset_state_unlocked();
        assert!(outage().is_none(), "reload 之后观察基线清零");
        assert_eq!(
            recovered_seq(),
            before,
            "reload 只是重新开始观察，不是供应商恢复"
        );

        // 真的成功一次才推进恢复信号。
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        record_call_success();
        assert_eq!(recovered_seq(), before + 1, "只有真实成功才能推进恢复计数");
    }

    /// 段号跨 reload 必须继续单调：撞号会让下一段故障被「按段去重」当成旧故障而沉默。
    ///
    /// **变异对照**：把段号放回 `State`（随 `reset_state` 归零）⇒ 这条红。
    #[test]
    fn segment_number_keeps_climbing_across_a_reload() {
        let _guard = reset();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        let first = outage().expect("第一段").segment;
        super::reset_state_unlocked();
        assert!(outage().is_none());
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        assert_eq!(
            outage().expect("第二段").segment,
            first + 1,
            "reload 之后的下一段必须是新号，否则新故障会被当成已通知过的旧段"
        );
    }

    /// 半开：冷却到点必须放行**一条**探活，其余在窗口内继续挡下。
    ///
    /// **变异对照**：把 `breaker_error` 里冷却到点那一支改成直接 `return None`
    /// （"整个打开"）⇒ 第三次调用那句断言红。
    #[test]
    fn the_breaker_lets_exactly_one_probe_through_after_the_cooldown() {
        let _guard = reset();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        assert!(breaker_error().is_some(), "冷却期内应当挡下");
        // 把冷却窗口推到过去，模拟「到点了」。
        lock().open_until = Some(Instant::now() - Duration::from_secs(1));
        assert!(
            breaker_error().is_none(),
            "冷却到点必须放行一次——否则充了值她也哑着，这是这一层唯一的严重失效形态"
        );
        assert!(
            breaker_error().is_some(),
            "放行的只是**一条**探活：并发的那几条不能一起冲向一个刚刚还在拒绝的供应商"
        );
        // 探活窗口过期还没结论时再放一条，闸不会永久关死。
        lock().probing_until = Some(Instant::now() - Duration::from_secs(1));
        assert!(
            breaker_error().is_none(),
            "探活自己卡住时要在窗口过后再放一条，否则闸永久关死"
        );
        assert!(breaker_error().is_some(), "第二个窗口也只能放行一条");
        lock().probing_until = Some(Instant::now() - Duration::from_secs(1));
        assert_eq!((0..4).filter(|_| breaker_error().is_none()).count(), 1);
        record_call_success();
        assert!((0..4).all(|_| breaker_error().is_none()));
    }

    /// **终态集合必须收窄到鉴权/计费类**（变异：把 `is_provider_rejection` 改成
    /// `!status.is_success()` ⇒ 第二组断言红）。
    ///
    /// 400 / 404 / 413 / 422 说的是「这一次的请求有问题」（超上下文、endpoint 配错、
    /// 图片撑爆请求体），供应商本身好得很；把它们也算成不可用，连续三次请求体错误
    /// 就会把整条链路熔断掉，健康检查也跟着报假警。
    #[test]
    fn only_auth_and_billing_statuses_count_as_a_provider_rejection() {
        let _guard = reset();
        for status in [401, 402, 403] {
            assert!(
                is_provider_rejection(status),
                "HTTP {status} 是鉴权/计费类拒绝，重试与等待都不会变"
            );
        }
        for status in [400, 404, 408, 413, 422, 429, 500, 502, 503] {
            assert!(
                !is_provider_rejection(status),
                "HTTP {status} 不是「供应商不可用」：它要么是这一次的请求有问题，\
                 要么本来就会自己变好"
            );
        }
    }

    #[test]
    fn suppressed_calls_are_counted_and_surface_in_the_summary() {
        let _guard = reset();
        for _ in 0..OUTAGE_STREAK {
            record_terminal_failure(402, "余额不足");
        }
        for _ in 0..5 {
            let _ = breaker_error();
        }
        let outage = outage().expect("仍在不可用中");
        assert_eq!(
            outage.suppressed, 5,
            "挡下的次数要能读到——否则「日志变少了」和「调用变少了」分不开"
        );
        let summary = outage.summary();
        assert!(summary.contains("402"), "汇总里要带状态码：{summary}");
        assert!(
            summary.contains("挡下 5 次"),
            "汇总里要带挡下的次数：{summary}"
        );
    }

    /// 告警里的处置建议必须跟着状态码走。
    ///
    /// **变异对照**：把 `advice_for` 改回"一句通用的余额不足" ⇒ 第一条用例红；
    /// 把 402/401 两支对调 ⇒ 两条都红。
    #[test]
    fn advice_follows_the_status_code_instead_of_assuming_a_balance_problem() {
        let unauthorized = advice_for(401);
        assert!(
            unauthorized.contains("密钥"),
            "401 说的是密钥被拒，建议必须指向密钥：{unauthorized}"
        );
        assert!(
            !unauthorized.contains("余额"),
            "401 不是余额问题——写成余额会让人去充一个不缺钱的账户：{unauthorized}"
        );
        let payment = advice_for(402);
        assert!(payment.contains("余额"), "402 才是余额问题：{payment}");
        assert!(
            !payment.contains("密钥"),
            "402 不该把排查引到密钥上：{payment}"
        );
        let forbidden = advice_for(403);
        assert!(
            forbidden.contains("403"),
            "403 的建议要说明自己是 403：{forbidden}"
        );
        assert!(
            !forbidden.contains("余额"),
            "403 通常也不是余额问题：{forbidden}"
        );
    }
}
