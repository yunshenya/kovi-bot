//! QQ 实时语音通话。
//!
//! QQ 的语音通话能力不在 OneBot 11 协议里，NapCat 也没有对应的公开接口。
//! 现实可行的做法是把通话媒体链路交给一个独立的 **NapCat AV 桥**（服务器上
//! 单独安装的 NapCat 外部插件 + 第二个加载 QQ 自带 AVSDK 的进程）：桥负责
//! 来电信令、自动接听和原生音频设备，并通过回环 HTTP 暴露一个最小的通话
//! 状态接口，同时把对端声音和芸汐的声音分别接到一套隔离的 PulseAudio
//! 虚拟设备上。
//!
//! 本模块因此只做四件事：
//!
//! 1. 轮询桥的 `GET /v1/calls/current`，把"接通"当成一次会话的开始；
//! 2. 从桥的 speaker monitor 采集对端声音并做能量 VAD 切段；
//! 3. 调用服务器上的本地语音服务做识别，再用芸汐的私聊人设和模型生成回复；
//! 4. 调用本地语音服务合成，流式写入桥的虚拟麦克风。
//!
//! 默认关闭；`qq_call.enabled = false` 时整个模块不会启动任何任务。

mod audio;
mod bridge;
pub(crate) mod diagnostics;
mod session;
mod vad;

use crate::config;
use crate::model::{MessageDestination, OutgoingSource, send_tracked_message_with_revalidation};
use crate::yunxi::host_perception::CallOutcome;
use bridge::{BridgeClient, CallPhase, CallState};
use diagnostics::{caller_label, phase_description};
use session::caller_is_allowed;
pub(crate) use session::deliver_typed_line;
use std::sync::Arc;
use std::time::Duration;

/// 同一类桥错误的最短重复日志间隔，避免桥长时间离线时刷日志。
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(300);

/// 漏接来电通知的发送超时（通知失败绝不能拖住通话状态机）。
const MISSED_NOTICE_TIMEOUT: Duration = Duration::from_secs(5);

/// 主动外呼后等"电话真的响起来"的窗口。桥受理 ≠ AVSDK 真的拨号。
const DIAL_CONFIRM_WINDOW: Duration = Duration::from_secs(6);

/// 同一个窗口的秒数形式。
///
/// 给需要把它写进话术的地方用（工具结果要说"几秒内没等到回执"）。暴露这一个常量
/// 而不是各处再写一遍 `6`：抄出来的那份永远不会跟着上面改。
pub(crate) const DIAL_CONFIRM_WINDOW_SECS: u64 = DIAL_CONFIRM_WINDOW.as_secs();

/// 外呼"进房之后又结束"的宽限窗。
///
/// 实测（2026-09-16 12:42:22）：AVSDK `20004`（进房）把桥的相位设成 `connected`，
/// **125 毫秒后**一条 S2C destroy 又把它改写成 `ended` 并写下 `endedAt`。那条 destroy
/// 是房间建立过程中的信令，不是挂断；没有宽限窗的话，每一通正常接通的外呼都会被
/// 立刻判成"已经挂断"，而且她根本来不及开口。
const OUTGOING_END_GRACE: Duration = Duration::from_secs(3);

/// 外呼期间问桥"进过房没有"的最小间隔。
///
/// `/v1/status` 比 `/v1/calls/current` 重（带事件与输出轨迹），而接通早一两秒不影响
/// 会话质量，所以对它的轮询比主轮询稀。
const ROOM_PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// 把桥的 ISO 8601 时间戳解析成时刻；解析不了返回 `None`。
fn parse_bridge_time(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&chrono::Utc))
}

/// 这通外呼是不是**已经接通**：桥在本次拨号之后进过房。
///
/// 为什么不看相位：进房写下的 `connected` 会被紧随其后的 destroy 覆盖掉（见
/// `OUTGOING_END_GRACE`），轮询抓不到；`enterRoomOutputAt` 是持久时间戳，抓得到。
///
/// 判据要求"进房时刻晚于**本次**拨号时刻"，这样上一通留下的旧时间戳不会被当成本次
/// 接通；任一侧解析不出来都算没接通——宁可少说，不要凭空宣称接通。
fn outgoing_answered(dialed_at: Option<&str>, room_entered_at: Option<&str>) -> bool {
    let (Some(dialed), Some(room)) = (dialed_at, room_entered_at) else {
        return false;
    };
    match (parse_bridge_time(dialed), parse_bridge_time(room)) {
        (Some(dialed), Some(room)) => room > dialed,
        _ => false,
    }
}

/// 进房之后这条 `endedAt` 是否已经出了宽限窗——出了才算这通真的结束。
fn outgoing_ended_after_grace(room_entered_at: &str, ended_at: &str) -> bool {
    let (Some(room), Some(ended)) = (
        parse_bridge_time(room_entered_at),
        parse_bridge_time(ended_at),
    ) else {
        return false;
    };
    let grace = chrono::Duration::from_std(OUTGOING_END_GRACE).unwrap_or_default();
    ended.signed_duration_since(room) >= grace
}

/// 认一认"这是哪一通外呼"：桥的拨号时刻，缺失时退回回执时刻。
///
/// 调度器靠它把"已经收尾过的那一通"记下来。**必须有这个身份**：`enterRoomOutputAt`
/// 是时间戳，通话结束后不会被清空，不认这一通的话下一轮会把它当成"刚接通"，
/// 于是同一通电话被反复开会话。
fn outgoing_call_key(state: &CallState) -> Option<String> {
    state
        .dialed_at
        .clone()
        .or_else(|| state.dial_reached_at.clone())
}

/// 这通外呼此刻是什么状态——只看持久时间戳，不看相位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutgoingDisposition {
    /// 还没接通（回执可能已到，但桥没进过房）。
    NotYetAnswered,
    /// 接通了，而且看起来还在通 → 该起会话。
    Live,
    /// 接通了，但**已经结束**：进房之后出现了一条出了宽限窗的 `endedAt`。
    ///
    /// 单独列出来是因为"接通"与"结束"都发生在两次轮询之间时，绝不能拿它当
    /// "刚接通"去开会话——那会对着一个已经没人的房间说上几十秒。
    Over,
}

/// 这通外呼的"结束"证据：`endedAt` 必须**晚于本次 `dialedAt`** 才算这一通的。
///
/// 桥的 `endedAt` 会留着上一通的值（通话结束不会清空），把它当成本通的结束，
/// 会把一通刚拨出去的电话立刻判成"没人接"——2026-09-16 13:07 就这么误报过一次：
/// 她刚拨出去（`dialedAt=05:07:04.098Z`），上一通的 `endedAt=04:43:34.946Z` 还在，
/// 于是同一秒就报了"外呼无人接听"，还把这一通标记成已收尾，真接通了也不会开会话。
fn outgoing_end(state: &CallState) -> Option<&str> {
    let dialed = parse_bridge_time(state.dialed_at.as_deref()?)?;
    let ended = parse_bridge_time(state.ended_at.as_deref()?)?;
    if ended > dialed {
        state.ended_at.as_deref()
    } else {
        None
    }
}

/// 判定这通外呼的状态。任一侧时间戳解析不出来都退回"还没接通"：宁可少说，
/// 也不要凭空宣称接通或结束。
fn outgoing_disposition(state: &CallState, room_entered_at: Option<&str>) -> OutgoingDisposition {
    if !outgoing_answered(state.dialed_at.as_deref(), room_entered_at) {
        return OutgoingDisposition::NotYetAnswered;
    }
    let room = room_entered_at.unwrap_or_default();
    match outgoing_end(state) {
        Some(ended) if outgoing_ended_after_grace(room, ended) => OutgoingDisposition::Over,
        _ => OutgoingDisposition::Live,
    }
}

/// 这一通是不是本进程看着拨出去的。
///
/// 桥的通话对象会跨进程存活（§18 的同一个坑），开机第一轮读到的 `dialedAt` 可能是
/// 上一通、甚至是几小时前那通的；那一通无论如何都不该被当成"刚刚接通"去起会话，
/// 也不该被当成"刚刚没人接"报给 Core。
fn dial_is_after(dialed_at: Option<&str>, started: chrono::DateTime<chrono::Utc>) -> bool {
    parse_bridge_time(dialed_at.unwrap_or_default()).is_some_and(|dialed| dialed >= started)
}

/// 桥的两个时间戳之间差了多久（用于"本进程没参与"的那一通算时长）。
fn call_duration_between(from: &str, to: &str) -> Option<Duration> {
    let (from, to) = (parse_bridge_time(from)?, parse_bridge_time(to)?);
    to.signed_duration_since(from).to_std().ok()
}

/// 把桥的时间戳换成本地时刻（写进通话摘要用）。
fn bridge_time_local(value: &str) -> Option<chrono::DateTime<chrono::Local>> {
    parse_bridge_time(value).map(|parsed| parsed.with_timezone(&chrono::Local))
}

/// 私聊指令 `#通话自检 [问题]` 的实现：不通话也能验证电话里的工具链路。
///
/// 试跑：清单与真通话一致（否则验不出"她本来会不会调"），但只有只读工具真跑，
/// 有副作用的动作只记录不执行。授权门槛和打电话一致——能在电话里用工具的人，
/// 才有必要自检。
pub(crate) async fn run_tool_self_test(
    bot: &std::sync::Arc<kovi::RuntimeBot>,
    requester: i64,
    question: &str,
) -> String {
    let config = config::get().qq_call().clone();
    if !config.enabled() {
        return "QQ 语音通话没启用，谈不上电话里的工具。".to_string();
    }
    if !config.phone_tools_enabled() {
        return "通话工具被关掉了（qq_call.phone_tools_enabled = false），\
                所以电话里她只能说话。"
            .to_string();
    }
    if !caller_is_allowed(&config, bot.get_main_admin().ok(), requester).await {
        return "你不在通话授权名单里，用不上通话工具，我也就不自检了。".to_string();
    }
    session::self_test(bot, &config, requester, question).await
}

/// 私聊指令 `#打给我` 的实现：让芸汐主动拨给发起者。
///
/// 实际可达这里的是管理员：**命令只由管理员下达**，`#打给我` 在私聊分发层属于受限命令，
/// 非管理员发的会被静默丢弃（见 `model/private.rs`）。这里另按通话名单判一次，规则是
/// "谁让我打，我就打给谁"，不接受任意号码，免得变成骚扰工具。**打完必须确认电话真的响了**：AVSDK 的外呼命令可能被丢弃，
/// 桥返回成功不代表拨出去了，所以这里几秒内轮询 AVSDK 回执，据实回复。
/// 通话通道是否已配置并允许外呼。
///
/// **只留这一处定义**，因为它同时决定三件事：注册表要不要声明 `call.start`、
/// 挑媒介时"能不能打"、以及工具执行前的那道判定。三处不一致就会出现"Core 以为能打、
/// 清单里却没有这个工具"（或反过来），而这类不一致没有任何运行时报错——所以它不能
/// 有两份实现。
pub(crate) fn outgoing_available() -> bool {
    let config = config::get();
    let call = config.qq_call();
    call.enabled() && call.outgoing_enabled()
}

/// 禁止外呼的时段。
///
/// 支持跨午夜（`23:00-08:00`）。判据用**当天的分钟数**而不是日期时间，比较简单也够用：
/// 时区取本机时区的当前时刻，调用方负责给。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QuietHours {
    start_minute: u32,
    end_minute: u32,
}

impl QuietHours {
    /// 解析 `"23:00-08:00"`。留空或格式非法返回 `None`（配置加载时会先报错拦住非法值）。
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let (start, end) = raw.trim().split_once('-')?;
        Some(Self {
            start_minute: parse_hh_mm(start)?,
            end_minute: parse_hh_mm(end)?,
        })
    }

    /// 这个时刻是否落在静默时段内。
    pub(crate) fn contains_minute(self, minute: u32) -> bool {
        if self.start_minute == self.end_minute {
            // 起止相同：视为"整天静默"。写成等价区间会让它变成"从不静默"，
            // 那和配置者的意图正好相反。
            return true;
        }
        if self.start_minute < self.end_minute {
            (self.start_minute..self.end_minute).contains(&minute)
        } else {
            // 跨午夜：22:00-08:00 = [22:00, 24:00) ∪ [00:00, 08:00)
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

fn parse_hh_mm(raw: &str) -> Option<u32> {
    let (hour, minute) = raw.trim().split_once(':')?;
    let hour: u32 = hour.trim().parse().ok()?;
    let minute: u32 = minute.trim().parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(hour * 60 + minute)
}

fn minute_of_day(now: chrono::DateTime<chrono::Local>) -> u32 {
    use chrono::Timelike;
    now.hour() * 60 + now.minute()
}

/// 外呼账本：每人每天打了几次、上次是什么时候。
///
/// **进程内、重启即清**。这是一个**频次闸门**，不是配额账本：它的作用是在配置真的开启
/// 之后拦住"短时间内反复拨同一个人"，而不是保证一个跨重启的精确日上限。默认两道限制都
/// 是关的（见 `QqCallConfig`），所以这份实现只在有人主动打开开关之后才起作用；真要精确
/// 的跨重启计数，应该落 Redis/Postgres，那是另一个决定。
#[derive(Debug, Default)]
struct DialLedger {
    entries: std::collections::HashMap<i64, DialRecord>,
}

#[derive(Debug, Clone, Copy)]
struct DialRecord {
    day: chrono::NaiveDate,
    count: u32,
    last_at: chrono::DateTime<chrono::Local>,
}

static DIAL_LEDGER: std::sync::LazyLock<std::sync::Mutex<DialLedger>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(DialLedger::default()));

/// 账本条数上限：它按人记，人不该无界增长。
const MAX_DIAL_LEDGER_ENTRIES: usize = 512;

fn with_ledger<T>(action: impl FnOnce(&mut DialLedger) -> T) -> T {
    let mut guard = DIAL_LEDGER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    action(&mut guard)
}

/// 现在这会儿，频次上允许拨给这个人吗（只查，不记账）。
fn rate_limit_allows(
    config: &config::QqCallConfig,
    peer: i64,
    now: chrono::DateTime<chrono::Local>,
) -> bool {
    let min_interval = config.outgoing_min_interval_secs();
    let daily_limit = config.outgoing_daily_limit();
    if min_interval == 0 && daily_limit == 0 {
        return true;
    }
    with_ledger(|ledger| {
        let Some(record) = ledger.entries.get(&peer) else {
            return true;
        };
        if min_interval > 0 {
            let elapsed = now
                .signed_duration_since(record.last_at)
                .num_seconds()
                .max(0) as u64;
            if elapsed < min_interval {
                return false;
            }
        }
        if daily_limit > 0 && record.day == now.date_naive() && record.count >= daily_limit {
            return false;
        }
        true
    })
}

/// 记一次真的拨出去了的外呼。
fn record_dial(peer: i64, now: chrono::DateTime<chrono::Local>) {
    with_ledger(|ledger| {
        if !ledger.entries.contains_key(&peer) && ledger.entries.len() >= MAX_DIAL_LEDGER_ENTRIES {
            // 丢最早的那个，保持有界而不是拒绝新的。
            if let Some(oldest) = ledger
                .entries
                .iter()
                .min_by_key(|(_, record)| record.last_at)
                .map(|(peer, _)| *peer)
            {
                ledger.entries.remove(&oldest);
            }
        }
        let entry = ledger.entries.entry(peer).or_insert(DialRecord {
            day: now.date_naive(),
            count: 0,
            last_at: now,
        });
        if entry.day != now.date_naive() {
            entry.day = now.date_naive();
            entry.count = 0;
        }
        entry.count += 1;
        entry.last_at = now;
    });
}

/// 静默时段与频次闸门。两道都默认关着（用户 2026-09-16 的决定），但开关一动就生效。
fn outgoing_guard(
    config: &config::QqCallConfig,
    peer: i64,
    now: chrono::DateTime<chrono::Local>,
) -> Option<DialOutcome> {
    if config
        .outgoing_quiet_hours()
        .is_some_and(|quiet| quiet.contains_minute(minute_of_day(now)))
    {
        return Some(DialOutcome::QuietHours);
    }
    if !rate_limit_allows(config, peer, now) {
        return Some(DialOutcome::RateLimited);
    }
    None
}

/// 现在能不能拨给这个人——**只查，不拨**。
///
/// 给"这次主动接触该用哪种媒介"那一步用：先问能不能，再决定用不用电话。反过来的话，
/// 选了电话才发现拨不出去，就只能要么放弃这次接触、要么把一句"喂，是我"当正文发出去，
/// 两种都不好。判据与 `dial_peer` 同一套（通道开关、外呼开关、通话名单、是否正通话）。
pub(crate) async fn can_dial(
    config: &config::QqCallConfig,
    main_admin: Option<i64>,
    peer: i64,
) -> bool {
    if !config.enabled() || !config.outgoing_enabled() {
        return false;
    }
    if !caller_is_allowed(config, main_admin, peer).await {
        return false;
    }
    if outgoing_guard(config, peer, chrono::Local::now()).is_some() {
        return false;
    }
    let Ok(client) = BridgeClient::new(config) else {
        return false;
    };
    match client.current_call().await {
        Ok(state) => !state.phase().is_live(),
        // 桥读不到时保守判"不能打"：宁可发消息，也不要拨一个状态未知的号。
        Err(_) => false,
    }
}

/// 待用开场白：从"拨出去"到桥报告"接通"之间隔着另一条任务链（调度器在轮询桥状态），
/// 所以投递这一侧只能把要说的话先存下，等会话真的建立时再取。
///
/// 带 TTL 而不是永久保存：一通没接的电话不该把开场白留到几小时后那通**来电**上用。
/// 键是被叫 QQ 号——与调度器认领外呼通话用的 `dialedUin` 是同一个值。
static PENDING_OPENINGS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<i64, (String, std::time::Instant)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 开场白在待用区最多停留多久。
const PENDING_OPENING_TTL: Duration = Duration::from_secs(300);
/// 待用开场白的条数上限：这是宿主自产的短字符串，但也不该无界。
const MAX_PENDING_OPENINGS: usize = 64;

fn with_pending_openings<T>(
    action: impl FnOnce(&mut std::collections::HashMap<i64, (String, std::time::Instant)>) -> T,
) -> T {
    let mut guard = PENDING_OPENINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = std::time::Instant::now();
    guard.retain(|_, (_, stored)| now.duration_since(*stored) < PENDING_OPENING_TTL);
    action(&mut guard)
}

/// 取走这个人的待用开场白（取走即删除：一句话只该被一通电话用一次）。
fn take_opening(peer: i64) -> Option<String> {
    with_pending_openings(|openings| openings.remove(&peer).map(|(opening, _)| opening))
}

/// 记住这次拨号要说的第一句话。
fn remember_opening(peer: i64, opening: &str) {
    let opening = opening.trim();
    if opening.is_empty() {
        return;
    }
    with_pending_openings(|openings| {
        if openings.len() >= MAX_PENDING_OPENINGS {
            // 先丢最早的那个，保持有界而不是拒绝新的。
            if let Some(oldest) = openings
                .iter()
                .min_by_key(|(_, (_, stored))| *stored)
                .map(|(peer, _)| *peer)
            {
                openings.remove(&oldest);
            }
        }
        openings.insert(peer, (opening.to_owned(), std::time::Instant::now()));
    });
}

/// 本进程拨出去过、还没报过收尾的号码。
///
/// 判断"这一通是不是我们自己拨的"**不能看桥的 `dialedUin`**：桥是常驻进程（QQ 客户端
/// 里的 AVSDK 插件），它的通话状态跨 bot 重启存活，上一个进程留下的被叫号会在新进程
/// 启动时被当成"刚刚发生的事"。判据必须是进程内的——重启即空，只可能来自本进程真的
/// 拿到过 AVSDK 回执的那次拨号。
static DIALED_THIS_PROCESS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<i64, std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 外呼记录最多留多久。
///
/// 正常情况下收尾时会消费掉；这个上限只兜住"桥始终没报告收尾"的异常情形——否则一条
/// 陈旧记录会把很久以后桥里另一段残留状态认成自己拨的那一通。
/// 取值比一次通话允许的最长时长（`qq_call.max_call_seconds`，默认 1800 秒）宽裕。
const DIAL_RECORD_TTL: Duration = Duration::from_secs(3600);
/// 外呼记录的条数上限。
const MAX_DIAL_RECORDS: usize = 64;

fn with_dial_records<T>(
    action: impl FnOnce(&mut std::collections::HashMap<i64, std::time::Instant>) -> T,
) -> T {
    let mut guard = DIALED_THIS_PROCESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = std::time::Instant::now();
    guard.retain(|_, stored| now.duration_since(*stored) < DIAL_RECORD_TTL);
    action(&mut guard)
}

/// 记下"这一通是本进程拨出去的"。只有拿到 AVSDK 回执才记。
fn remember_dial(peer: i64) {
    with_dial_records(|records| {
        if records.len() >= MAX_DIAL_RECORDS
            && let Some(oldest) = records
                .iter()
                .min_by_key(|(_, stored)| **stored)
                .map(|(peer, _)| *peer)
        {
            // 与待用开场白同样处理：丢最早的，保持有界而不是拒绝新的。
            records.remove(&oldest);
        }
        records.insert(peer, std::time::Instant::now());
    });
}

/// 取走这个号码的外呼记录（取走即删除：一通电话只报一次收尾）。
fn take_dial(peer: i64) -> bool {
    with_dial_records(|records| records.remove(&peer).is_some())
}

/// 这一通的收尾该不该报给 Core；该报的话报谁。
///
/// **只报这个进程亲眼见过的那一通**，两个来源二选一：
///
/// - 见过它活跃（振铃 / 进房）——`traced`；
/// - 这一通是本进程拨出去的——`DIALED_THIS_PROCESS`（呼出的通话不会让桥进入
///   ringing/connected，所以它永远走不到 `traced`）。
///
/// 桥那份终态是跨进程存活的：启动时读到的 `ended` 属于上一个进程，它既不是"刚刚结束
/// 的通话"，也不该变成她记忆里一通没接的电话（2026-09-16：每次重启都凭空多出一通
/// "对方打来、未接听、通话 0 秒"）。同理，桥残留的 `dialedUin` 也不能当成自己拨过。
///
/// 判成"该报"时**顺手消费掉**这条外呼记录：桥可能在同一个终态上反复上报。
fn call_end_to_report(traced: bool, state: &CallState) -> Option<i64> {
    if traced {
        let peer = state.dialed_uin.or_else(|| state.caller())?;
        if let Some(dialed) = state.dialed_uin {
            take_dial(dialed);
        }
        return Some(peer);
    }
    let dialed = state.dialed_uin?;
    take_dial(dialed).then_some(dialed)
}

/// 一次外呼尝试的结局。
///
/// 抽出来是为了让两条触发路径共用**同一份**判定：管理员私聊命令 `#打给我`
/// 和她的 `call.start` 工具。措辞不同（命令像回话，工具像工具结果），但"能不能打、
/// 打没打出去"必须只有一个答案——否则迟早出现"命令说成功了、工具说没拨出去"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DialOutcome {
    /// AVSDK 回了执，邀请真的发出去了（真机上是手机随即响铃）。
    Dialed,
    /// 桥受理了拨号请求，但在确认窗口内没等到 AVSDK 回执——多半没拨出去。
    /// 不假装成功：文档里那条"不会假装成功"就是针对这种情况。
    NoReceipt,
    /// `qq_call.enabled = false`。
    Disabled,
    /// `qq_call.outgoing_enabled = false`。
    OutgoingDisabled,
    /// 目标不在通话授权名单里（主/副管理员 ∪ 数据库名单 ∪ 静态配置）。
    NotAuthorized,
    /// 现在正通着话（可能还没进房）。
    AlreadyInCall,
    /// 落在配置的静默时段里（`qq_call.outgoing_quiet_hours`）。
    QuietHours,
    /// 撞上频次闸门（每人每天上限 / 最短间隔）。
    RateLimited,
    /// 桥不可用，或拨号请求本身失败。
    BridgeUnavailable(String),
}

impl DialOutcome {
    /// 拨号邀请是否真的发出去了。
    pub(crate) fn reached_peer(&self) -> bool {
        matches!(self, Self::Dialed)
    }

    /// 稳定的事件/日志取值。不要用 `Debug`：那个以后改字段名会悄悄改掉指标口径。
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Dialed => "dialed",
            Self::NoReceipt => "no_receipt",
            Self::Disabled => "disabled",
            Self::OutgoingDisabled => "outgoing_disabled",
            Self::NotAuthorized => "not_authorized",
            Self::AlreadyInCall => "already_in_call",
            Self::QuietHours => "quiet_hours",
            Self::RateLimited => "rate_limited",
            Self::BridgeUnavailable(_) => "bridge_unavailable",
        }
    }
}

/// 拨给某个人。**这是唯一的外呼入口**，`#打给我` 与 `call.start` 都走它，
/// 免得"禁用开关"或"授权名单"只在其中一条路径上生效。
///
/// `peer` 必须是调用方自己解析出来的 QQ 号，**绝不能来自模型填的参数**：
/// "打给谁"的决定必须在进来之前就绑定好。
pub(crate) async fn dial_peer(
    config: &config::QqCallConfig,
    main_admin: Option<i64>,
    peer: i64,
) -> DialOutcome {
    dial_peer_with_opening(config, main_admin, peer, None).await
}

/// 拨给某个人，并指定接通后她开口说的第一句话。
///
/// 开场白在**拨号之前**就存下、拨不出去就撤销：接通可能发生在确认回执之后不到一秒，
/// 存晚了会有"会话已经开始、开场白还没到"的窗口。撤销是因为一通没拨出去的电话不该把
/// 这句话留到之后那通**来电**上用。
pub(crate) async fn dial_peer_with_opening(
    config: &config::QqCallConfig,
    main_admin: Option<i64>,
    peer: i64,
    opening: Option<&str>,
) -> DialOutcome {
    if let Some(opening) = opening {
        remember_opening(peer, opening);
    }
    let outcome = dial_peer_inner(config, main_admin, peer, DIAL_CONFIRM_WINDOW).await;
    if !outcome.reached_peer() {
        with_pending_openings(|openings| openings.remove(&peer));
    }
    // 每一次外呼尝试都留一条可事后复盘的记录：拨给谁、成没成、为什么。
    // 打电话是不可撤销的动作，事后要能回答"这通是谁让它打的、结果怎样"。
    println!(
        "[INFO] QQ 语音外呼尝试：peer={peer} outcome={} reached={}",
        outcome.as_str(),
        outcome.reached_peer()
    );
    outcome
}

async fn dial_peer_inner(
    config: &config::QqCallConfig,
    main_admin: Option<i64>,
    peer: i64,
    // 等 AVSDK 回执的窗口。抽成参数是为了测试能用短窗口跑"没回执"那条路——否则每个
    // 用例都要等满 6 秒。生产两个入口都传 `DIAL_CONFIRM_WINDOW`。
    confirm_window: Duration,
) -> DialOutcome {
    if !config.enabled() {
        return DialOutcome::Disabled;
    }
    if !config.outgoing_enabled() {
        return DialOutcome::OutgoingDisabled;
    }
    if !caller_is_allowed(config, main_admin, peer).await {
        return DialOutcome::NotAuthorized;
    }
    let now = chrono::Local::now();
    // 静默时段与频次：默认两道都关着，但配置一动就在这里挡住。
    if let Some(blocked) = outgoing_guard(config, peer, now) {
        return blocked;
    }
    let client = match BridgeClient::new(config) {
        Ok(client) => client,
        Err(error) => return DialOutcome::BridgeUnavailable(error.to_string()),
    };
    if let Ok(state) = client.current_call().await
        && state.phase().is_live()
    {
        return DialOutcome::AlreadyInCall;
    }
    if let Err(error) = client.dial(peer).await {
        return DialOutcome::BridgeUnavailable(error.to_string());
    }
    // 确认电话真的拨出去了：桥受理 ≠ AVSDK 真的拨号。判据是插件记下的外呼回执
    // （AVSDK 回报"对方是否在线"），因为呼出的通话不会让桥进入 ringing/connected。
    let deadline = std::time::Instant::now() + confirm_window;
    while std::time::Instant::now() < deadline {
        kovi::tokio::time::sleep(Duration::from_millis(400)).await;
        if let Ok(state) = client.current_call().await
            && (state.phase().is_live() || state.dial_reached_at.is_some())
        {
            // 只有真的拨出去了才记账：没拨出去的不该占用频次额度。
            record_dial(peer, now);
            // 同一份"真的拨出去了"的判据也用来认领这一通的收尾：呼出的通话不会进
            // ringing/connected，调度器只能靠这条进程内记录认出"是我们拨的"。
            remember_dial(peer);
            return DialOutcome::Dialed;
        }
    }
    DialOutcome::NoReceipt
}

pub(crate) async fn request_outgoing_call(bot: &kovi::RuntimeBot, requester: i64) -> String {
    let config = config::get().qq_call().clone();
    match dial_peer(&config, bot.get_main_admin().ok(), requester).await {
        DialOutcome::Dialed => "好，我打给你啦，接一下～".to_string(),
        DialOutcome::NoReceipt => {
            "我让桥拨了，但没等到 AVSDK 的回执，多半是没拨出去——这个我还在查。".to_string()
        }
        DialOutcome::Disabled => "QQ 语音通话没启用，打不了电话。".to_string(),
        DialOutcome::OutgoingDisabled => {
            "主动外呼被关掉了（qq_call.outgoing_enabled = false）。".to_string()
        }
        DialOutcome::NotAuthorized => "你不在通话授权名单里，我不能打给你。".to_string(),
        DialOutcome::AlreadyInCall => "现在正通着话呢，等这通结束我再打给你。".to_string(),
        DialOutcome::QuietHours => "现在是配置里的静默时段，我不往外打电话。".to_string(),
        DialOutcome::RateLimited => {
            "今天打给你的次数已经到上限（或间隔太短），先不打了。".to_string()
        }
        DialOutcome::BridgeUnavailable(error) => format!("打不出去：{error}"),
    }
}

/// 启动 QQ 语音通话调度器。默认关闭，未启用时立即返回。
pub(crate) async fn start_scheduler(bot: Arc<kovi::RuntimeBot>) {
    let config = config::get().qq_call().clone();
    if !config.enabled() {
        println!("[INFO] QQ 语音通话已关闭");
        return;
    }
    let client = match BridgeClient::new(&config) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("[ERROR] QQ 语音通话无法启动: {error}");
            return;
        }
    };
    println!(
        "[INFO] QQ 语音通话已启用（桥 {}，轮询 {} 毫秒）",
        config.bridge_url(),
        config.poll_interval_ms()
    );

    let poll_interval = Duration::from_millis(config.poll_interval_ms());
    // 已处理的通话标识。桥重启或来电者变化时会换一个新值，避免同一次通话
    // 被反复启动；通话结束后由"阶段不再活跃"清空。
    let mut identity: Option<String> = None;
    let mut handled = false;
    let mut last_error: Option<String> = None;
    let mut last_error_at: Option<std::time::Instant> = None;
    // 上一次看到的阶段。桥的报告是轮询出来的，只有变化才值得写日志：否则
    // "一直停在 ringing"这类关键事实会被淹没在重复输出里。
    let mut observed_phase = CallPhase::Idle;
    // 这一次通话是否已经记进"最近一次通话"摘要，避免桥在同一阶段反复上报时
    // 覆盖第一次来电的时间。
    let mut traced = false;
    // 已确认"我们自己这通外呼进过房"的时间戳；会话跑完就清空。
    let mut outgoing_room: Option<String> = None;
    // 上一次问桥"进过房没有"的时刻（`/v1/status` 比主轮询重，要节流）。
    let mut last_room_probe: Option<std::time::Instant> = None;
    // 已经处理完的那一通（会话跑过、或已报无人接听）。**必须记**：`enterRoomOutputAt`
    // 是时间戳，不会随通话结束而清空，不认这一通的话下一轮会把它再当成"刚接通"，
    // 于是同一通电话被反复开会话。
    let mut outgoing_settled: Option<String> = None;
    // 调度器起来的时刻：它之前的通话不属于"我们看到的"（桥的通话对象跨进程存活）。
    let scheduler_started = chrono::Utc::now();

    loop {
        match client.current_call().await {
            Ok(state) => {
                last_error = None;
                last_error_at = None;
                let phase = state.phase();
                // 外呼与来电是两套判据：桥给外呼的 `phase` 不能用（进房的 `connected`
                // 会被紧随其后的 destroy 覆盖，见 `OUTGOING_END_GRACE`），只能看
                // `dialedAt` / `enterRoomOutputAt` / `endedAt` 这几个持久时间戳。
                if let Some(dialed) = state.dialed_uin {
                    let key = outgoing_call_key(&state);
                    // 这一通是不是**本进程看着拨出去**的。桥的通话对象跨进程存活，开机
                    // 第一轮读到的可能是上一通甚至几小时前那通——它既不该被当作"刚接通"
                    // 去起会话，也不该被当作"刚刚没人接"报给 Core（同 §18 的判据）。
                    let fresh = dial_is_after(state.dialed_at.as_deref(), scheduler_started);
                    if !fresh && key.is_some() {
                        // 不属于我们看到的这一段：记下来、别再反复探测。
                        outgoing_settled = key.clone();
                    }
                    if key.is_some() && key == outgoing_settled {
                        // 这一通已经收尾过了（桥会在同一个终态上反复上报），等下一次拨号。
                        kovi::tokio::time::sleep(poll_interval).await;
                        continue;
                    }
                    if outgoing_room.is_none() {
                        let due = last_room_probe
                            .map(|at| at.elapsed() >= ROOM_PROBE_INTERVAL)
                            .unwrap_or(true);
                        // 桥说这通结束了就把探测提前到这一轮，别等节流窗。
                        // **只认属于本通的结束证据**：相位对外呼是上一通留下的陈旧值，
                        // `endedAt` 也可能是（见 `outgoing_end`）。
                        let looks_over = outgoing_end(&state).is_some();
                        let mut probed: Option<OutgoingDisposition> = None;
                        // 这一轮读到的进房时间：最终判成什么都要留一份，"接通但已结束"
                        // 那条路要靠它算时长。
                        let mut probed_room: Option<String> = None;
                        if due || looks_over {
                            last_room_probe = Some(std::time::Instant::now());
                            match client.room_entered_at().await {
                                Ok(room) => {
                                    let disposition = outgoing_disposition(&state, room.as_deref());
                                    if disposition != OutgoingDisposition::NotYetAnswered {
                                        probed_room = room.clone();
                                    }
                                    if disposition == OutgoingDisposition::Live {
                                        outgoing_room = room;
                                    }
                                    probed = Some(disposition);
                                }
                                // 桥抖了一下：这一轮什么都不下结论——尤其不能报"没接通"。
                                Err(error) => {
                                    let message = error.to_string();
                                    if last_error.as_deref() != Some(message.as_str()) {
                                        eprintln!(
                                            "[WARN] QQ 语音通话无法读取桥的进房时间: {message}"
                                        );
                                        last_error = Some(message);
                                    }
                                }
                            }
                        }
                        if outgoing_room.is_none() && looks_over && fresh {
                            match probed {
                                // 确认过：本次拨号之后桥没进过房，而这通已经结束 → 真的没人接。
                                // 这正是"她主动打了但没接通，要不要改发消息"要报给 Core 的那条。
                                Some(OutgoingDisposition::NotYetAnswered) => {
                                    println!("[INFO] QQ 语音通话外呼无人接听: peer={dialed}");
                                    diagnostics::note_call_ended("外呼无人接听");
                                    record_core_call_ended(
                                        &state,
                                        diagnostics::last_call_allowed(),
                                        false,
                                        false,
                                    )
                                    .await;
                                    outgoing_settled = key.clone();
                                    observed_phase = phase;
                                }
                                // 进过房、但已经结束：不能拿它当"刚接通"去开会话（那会对着
                                // 没人的房间说几十秒）。时长按**桥的时间戳**算，不用 `now()`。
                                Some(OutgoingDisposition::Over) => {
                                    if let (Some(room), Some(ended)) =
                                        (probed_room.as_deref(), state.ended_at.as_deref())
                                    {
                                        let duration = call_duration_between(room, ended);
                                        println!(
                                            "[INFO] QQ 语音通话外呼已结束（本进程未参与会话，时长 {} 秒）: peer={dialed}",
                                            duration.map(|value| value.as_secs()).unwrap_or(0)
                                        );
                                        diagnostics::begin_call(Some(dialed), None, true);
                                        if let Some(entered) = bridge_time_local(room) {
                                            diagnostics::mark_connected_at(entered);
                                        }
                                        diagnostics::finish_call("外呼结束", duration);
                                        record_core_call_ended(
                                            &state,
                                            diagnostics::last_call_allowed(),
                                            true,
                                            false,
                                        )
                                        .await;
                                        outgoing_settled = key.clone();
                                        observed_phase = phase;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(room) = outgoing_room.take() {
                        // 接通了：从这一刻起由会话接管，她终于能在电话里说话。
                        println!("[INFO] QQ 语音通话外呼已接通（进房 {room}）: peer={dialed}");
                        // 外呼同样要开一份通话摘要：会话收尾时把**真实时长**写进去，
                        // 否则报到 Core 的永远是"0 秒"（`finish_call` 只改已有记录）。
                        // 授权在拨号前已经查过，所以这里记 `true`。
                        diagnostics::begin_call(Some(dialed), None, true);
                        diagnostics::mark_connected();
                        // 外呼没有"来电者"：用桥记下的被叫号当对端，否则会按未知来电
                        // 处理并婉拒——等于自己拒接自己。
                        let mut effective = state.clone();
                        effective.caller_uin = Some(dialed.to_string());
                        effective.caller_name = None;
                        let opening = take_opening(dialed);
                        let liveness = session::SessionLiveness::OutgoingRoom {
                            entered_at: room,
                            ended_at_at_start: state.ended_at.clone(),
                        };
                        if let Err(error) = session::run(
                            Arc::clone(&bot),
                            &config,
                            &client,
                            &effective,
                            opening,
                            liveness,
                        )
                        .await
                        {
                            eprintln!("[ERROR] QQ 语音通话异常结束: {error}");
                        }
                        // 会话结束就是这通结束：报一次（diagnostics 里有会话写的真实时长）。
                        record_core_call_ended(
                            &state,
                            diagnostics::last_call_allowed(),
                            true,
                            false,
                        )
                        .await;
                        outgoing_settled = key;
                        observed_phase = CallPhase::Idle;
                        identity = None;
                        handled = false;
                        traced = false;
                        last_room_probe = None;
                    }
                    kovi::tokio::time::sleep(poll_interval).await;
                    continue;
                }
                if phase != observed_phase {
                    report_phase_change(
                        phase,
                        observed_phase,
                        &state,
                        &config,
                        &bot,
                        traced,
                        handled,
                    )
                    .await;
                    traced = phase.is_live();
                    observed_phase = phase;
                }
                if !phase.is_live() {
                    identity = None;
                    handled = false;
                } else if phase == CallPhase::Connected {
                    if identity.as_deref() != state.invite_at.as_deref() {
                        identity = state.invite_at.clone();
                        handled = false;
                    }
                    if !handled {
                        handled = true;
                        // 主动拨出去的通话没有"来电者"：用桥记下的被叫号当对端，
                        // 否则会按未知来电处理并婉拒——等于自己拒接自己。
                        let mut effective = state.clone();
                        if let Some(dialed) = state.dialed_uin {
                            println!("[INFO] QQ 语音通话是主动外呼（被叫 {dialed}）");
                            effective.caller_uin = Some(dialed.to_string());
                            effective.caller_name = None;
                        }
                        // 外呼时存下的开场白在这里被取走；来电没有存过，取到 None。
                        let opening = state.dialed_uin.and_then(take_opening);
                        // 走到这里的都是来电：外呼在上面那条分支里就接管了。
                        if let Err(error) = session::run(
                            Arc::clone(&bot),
                            &config,
                            &client,
                            &effective,
                            opening,
                            session::SessionLiveness::IncomingPhase,
                        )
                        .await
                        {
                            eprintln!("[ERROR] QQ 语音通话异常结束: {error}");
                        }
                        continue;
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                let now = std::time::Instant::now();
                let should_log = last_error.as_deref() != Some(message.as_str())
                    || last_error_at
                        .map(|at| now.duration_since(at) >= ERROR_LOG_INTERVAL)
                        .unwrap_or(true);
                if should_log {
                    eprintln!("[ERROR] QQ 语音通话无法读取桥状态: {message}");
                    last_error_at = Some(now);
                }
                last_error = Some(message);
            }
        }
        kovi::tokio::time::sleep(poll_interval).await;
    }
}

/// 这通电话该怎么记进认知层。
///
/// 纯函数，方便把三种结局的判据钉住。**只分三种**是因为桥分不出更细的：外呼一律回
/// `ended`，它自己也分不出"对方拒接"和"接通后很快挂断"（见 `docs/qq-call.md`）。
/// 编一个更细的枚举会把猜测说成事实。
///
/// - `allowed == Some(false)` 且是别人打来的 → 名单外婉拒（外呼不可能出现这种，
///   拨号前就查过名单）；
/// - 进过房 → `Completed`；
/// - 其余 → `Unanswered`（外呼没接 / 来电漏接）。
fn call_outcome(initiated_by_self: bool, allowed: Option<bool>, connected: bool) -> CallOutcome {
    if !initiated_by_self && allowed == Some(false) {
        return CallOutcome::Refused;
    }
    if connected {
        CallOutcome::Completed
    } else {
        CallOutcome::Unanswered
    }
}

/// 把通话结束通报给 Core。
///
/// 判据全在 [`call_end_to_report`] 里：**只报本进程亲眼见过的那一通**。桥的终态跨进程
/// 存活，启动时读到的那份属于上一个进程，不能当成"刚刚结束"，更不能变成她记忆里一通
/// 没接的电话。
///
/// 只记日志、绝不影响通话收尾（`record_call_ended` 自己吞掉所有失败）。
async fn record_core_call_ended(
    state: &CallState,
    allowed: Option<bool>,
    connected: bool,
    traced: bool,
) {
    let Some(peer) = call_end_to_report(traced, state) else {
        return;
    };
    let initiated_by_self = state.dialed_uin.is_some();
    let outcome = call_outcome(initiated_by_self, allowed, connected);
    crate::yunxi::events::record_call_ended(
        peer,
        initiated_by_self,
        outcome,
        diagnostics::last_call_duration_secs(),
    )
    .await;
}

/// 这次阶段变化算不算"漏接"。
///
/// 两个条件缺一不可：**上一阶段还在通话中**（说明这个进程亲眼见过它振铃——
/// 光看 `!connected` 会把"启动时桥里残留的上一次结束状态"误判成漏接，2026-09-12
/// 就这么给一通其实接通了的电话发过通知），以及**这一通从未进房**。
fn is_missed_call(previous: CallPhase, connected: bool) -> bool {
    previous.is_live() && !connected
}

/// 漏接来电通知：桥看到过邀请、但整通从未进房时，主动私聊告诉主管理员。
///
/// 以前这种失败完全静默——你只能从"她没接"察觉；日志里也只有一行 WARN。
/// 通知带上来电者（解析不出来就不编造）并附一条诊断行（停在哪一阶段、endReason），
/// 发送用带幂等键的受跟踪通道，且带超时——通知失败绝不能拖住通话状态机。
async fn notify_missed_call(
    bot: &kovi::RuntimeBot,
    config: &crate::config::QqCallConfig,
    state: &CallState,
    previous: CallPhase,
) {
    if !config.notify_missed_calls() {
        return;
    }
    let Ok(admin) = bot.get_main_admin() else {
        return;
    };
    let caller = state.caller();
    let caller_name = state.caller_name.as_deref();
    eprintln!(
        "[WARN] QQ 语音通话漏接（有过邀请但从未进房，阶段停在 {}，endReason={:?}）: {}",
        previous.as_str(),
        state.end_reason,
        caller_label(caller, caller_name)
    );
    let idempotency = format!(
        "qq_call:missed:{}",
        state.invite_at.as_deref().unwrap_or("unknown")
    );
    let notice = diagnostics::missed_call_notice(caller, caller_name);
    let result = kovi::tokio::time::timeout(
        MISSED_NOTICE_TIMEOUT,
        send_tracked_message_with_revalidation(
            bot,
            MessageDestination::Private(admin),
            kovi::Message::from(notice),
            OutgoingSource::Proactive,
            Some(&idempotency),
            || async { true },
        ),
    )
    .await;
    match result {
        Ok(Ok(_)) => println!("[INFO] 漏接来电已私聊通知主管理员"),
        Ok(Err(error)) => eprintln!("[WARN] 漏接来电通知发送失败: {error}"),
        Err(_) => eprintln!("[WARN] 漏接来电通知发送超时"),
    }
}

/// 来电、有没有真正进房、名单里有没有这位来电者。
/// 把桥的阶段变化写进日志，并在"来电/进房/结束"三个关键点留下可见痕迹。
///
/// 机器人无法接听电话（桥自动接听），所以用户能看到的只有这里：桥有没有上报
/// 来电、有没有真正进房、名单里有没有这位来电者。
async fn report_phase_change(
    phase: CallPhase,
    previous: CallPhase,
    state: &CallState,
    config: &crate::config::QqCallConfig,
    bot: &kovi::RuntimeBot,
    traced: bool,
    // 这一通里我们是否真的起过一次会话。外呼的通知观察窗口不进 ringing/connected，
    // 所以"进过房"对外呼只能靠这个判据，不能读诊断里那份（那可能是上一通的）。
    session_ran: bool,
) {
    let caller = state.caller();
    let caller_name = state.caller_name.as_deref();
    let label = diagnostics::call_label(state.dialed_uin, caller, caller_name);
    // 先取"这通有没有进过房"与授权结果：下面 note_call_ended / begin_call 会把它清掉。
    // 外呼读不到有效的授权记录（外呼没有"来电者"，`begin_call` 不会被调用），所以
    // 那个字段只用于别人打来的电话，判据见 `call_outcome`。
    let connected = diagnostics::last_call_connected() || session_ran;
    let allowed = diagnostics::last_call_allowed();

    // 这次通话的第一次可见阶段：记下来电者与授权结果，供 `#通话状态` 事后回看。
    if phase.is_live() && !traced {
        let allowed = match caller {
            Some(caller) => caller_is_allowed(config, bot.get_main_admin().ok(), caller).await,
            None => false,
        };
        diagnostics::begin_call(caller, caller_name, allowed);
    }

    match phase {
        CallPhase::Ringing => {
            let authorization = match diagnostics::last_call_allowed() {
                Some(true) => "已授权",
                Some(false) => "未授权",
                None => "未知",
            };
            println!(
                "[INFO] QQ 语音通话来电振铃: {label}；通话授权: {authorization}（桥会自动接听，名单外只播报婉拒）"
            );
        }
        CallPhase::Accepting | CallPhase::Accepted => println!(
            "[INFO] QQ 语音通话桥正在接听: {label}（阶段 {}）",
            phase.as_str()
        ),
        CallPhase::Connected => {
            diagnostics::mark_connected();
            println!("[INFO] QQ 语音通话已进房: {label}（桥已接好音频设备）");
        }
        CallPhase::Ending => {
            println!("[INFO] QQ 语音通话正在挂断: {label}（桥已受理挂断请求，等待房间销毁）")
        }
        CallPhase::Ended => {
            match state.dialed_uin {
                Some(_) => {
                    // 兜底分支：外呼现在在调度器里就被接管了（它的相位不可用，见
                    // `OUTGOING_END_GRACE`），走不到这里。留着是为了让"带着 `dialedUin`
                    // 走到 `Ended`"仍然有个明确说法，而不是落进"来电没接住"。
                    println!("[INFO] QQ 语音通话外呼已收尾: {label}");
                    diagnostics::note_call_ended("外呼收尾");
                }
                None => {
                    println!("[INFO] QQ 语音通话桥报告已挂断: {label}");
                    diagnostics::note_call_ended("桥报告已挂断");
                }
            }
            if is_missed_call(previous, connected) {
                notify_missed_call(bot, config, state, previous).await;
            }
            record_core_call_ended(state, allowed, connected, traced).await;
        }
        CallPhase::Idle if previous.is_live() => {
            if diagnostics::last_call_connected() {
                println!("[INFO] QQ 语音通话已结束: {label}");
                diagnostics::note_call_ended("桥回到空闲");
            } else {
                println!(
                    "[WARN] QQ 语音通话结束但从未进房（阶段停在 {}）: {label}——桥的音频会话没有建立",
                    previous.as_str()
                );
                diagnostics::note_call_ended("未进房就结束");
                notify_missed_call(bot, config, state, previous).await;
            }
            record_core_call_ended(state, allowed, connected, traced).await;
        }
        CallPhase::Error => eprintln!("[ERROR] QQ 语音通话桥报告错误阶段: {label}"),
        CallPhase::Unknown => eprintln!(
            "[WARN] QQ 语音通话桥上报了未知阶段 {}: {label}",
            phase_description(phase)
        ),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{DialOutcome, can_dial, dial_peer, dial_peer_inner};
    use crate::config;
    use std::time::Duration;

    /// 通话桥的**测试替身**：真 HTTP、真鉴权、真 JSON 形状。
    ///
    /// 为什么用真服务而不是给 `BridgeClient` 加 trait seam：加 seam 要改生产代码的形态，
    /// 而真服务顺带验证了客户端实际用的**路径、鉴权头与 JSON 解析**——"到底拨没拨出去"
    /// 这条判据就落在解析出来的 `dialedUin` / `dialReachedAt` 上，替身把这些字段的形状
    /// 一起钉住了。本仓已有先例（表情包后台的端到端测试起真 HTTP）。
    ///
    /// 它同时是**记录器**：`dialed()` 记下每一次真正的拨号请求。只断言返回值的话，
    /// "被拒绝时一次都没拨"这类测试是空转的——有了记录才咬得住（2026-09-16 的教训）。
    const FAKE_BRIDGE_TOKEN: &str = "fake-bridge-token-0123456789abcdef";

    #[derive(Clone)]
    struct FakeBridgeState {
        token: String,
        dials: std::sync::Arc<std::sync::Mutex<Vec<i64>>>,
        reached: std::sync::Arc<std::sync::atomic::AtomicBool>,
        phase: std::sync::Arc<std::sync::Mutex<String>>,
        /// 三个持久时间戳：外呼的判据全在它们身上（相位对不通）。
        dialed_at: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        ended_at: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        enter_room: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    }

    struct FakeBridge {
        base_url: String,
        state: FakeBridgeState,
        server: kovi::tokio::task::JoinHandle<()>,
    }

    impl FakeBridge {
        async fn start() -> Self {
            use std::sync::{Arc, Mutex, atomic::AtomicBool};

            let state = FakeBridgeState {
                token: FAKE_BRIDGE_TOKEN.to_string(),
                dials: Arc::new(Mutex::new(Vec::new())),
                reached: Arc::new(AtomicBool::new(false)),
                phase: Arc::new(Mutex::new("idle".to_string())),
                dialed_at: Arc::new(Mutex::new(None)),
                ended_at: Arc::new(Mutex::new(None)),
                enter_room: Arc::new(Mutex::new(None)),
            };
            let app = axum::Router::new()
                .route("/v1/calls/current", axum::routing::get(fake_current_call))
                .route("/v1/status", axum::routing::get(fake_status))
                .route("/v1/calls/dial", axum::routing::post(fake_dial))
                .with_state(state.clone());
            let listener = kovi::tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("替身应能监听回环端口");
            let address = listener.local_addr().expect("应能读到端口");
            let server = kovi::tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                base_url: format!("http://{address}"),
                state,
                server,
            }
        }

        /// 桥收到过哪些拨号请求（按顺序）。
        fn dialed(&self) -> Vec<i64> {
            self.state
                .dials
                .lock()
                .map(|dials| dials.clone())
                .unwrap_or_default()
        }

        /// 让桥从此回报 AVSDK 回执（`dialReachedAt`），确认循环据此判成功。
        fn report_receipt(&self) {
            self.state
                .reached
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn set_phase(&self, phase: &str) {
            if let Ok(mut current) = self.state.phase.lock() {
                *current = phase.to_string();
            }
        }

        /// 让桥把三个时间戳报出来：拨号时刻、结束时刻、最近一次进房时刻。
        fn set_call_times(
            &self,
            dialed_at: Option<&str>,
            ended_at: Option<&str>,
            enter_room: Option<&str>,
        ) {
            for (slot, value) in [
                (&self.state.dialed_at, dialed_at),
                (&self.state.ended_at, ended_at),
                (&self.state.enter_room, enter_room),
            ] {
                if let Ok(mut current) = slot.lock() {
                    *current = value.map(str::to_owned);
                }
            }
        }
    }

    impl Drop for FakeBridge {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn bridge_request_authorized(headers: &axum::http::HeaderMap, state: &FakeBridgeState) -> bool {
        headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value == format!("Bearer {}", state.token))
    }

    async fn fake_current_call(
        axum::extract::State(state): axum::extract::State<FakeBridgeState>,
        headers: axum::http::HeaderMap,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        if !bridge_request_authorized(&headers, &state) {
            // 替身也认真鉴权：客户端要是把 token 带错了，测试必须失败而不是静默通过。
            return axum::http::StatusCode::UNAUTHORIZED.into_response();
        }
        let phase = state
            .phase
            .lock()
            .map(|phase| phase.clone())
            .unwrap_or_else(|_| "idle".to_string());
        let mut body = serde_json::json!({ "data": { "phase": phase } });
        if state.reached.load(std::sync::atomic::Ordering::SeqCst) {
            let dialed = state
                .dials
                .lock()
                .ok()
                .and_then(|dials| dials.last().copied())
                .unwrap_or_default();
            body["data"]["dialedUin"] = serde_json::json!(dialed);
            body["data"]["dialReachedAt"] = serde_json::json!("2026-09-16T00:00:00Z");
        }
        if let Some(dialed_at) = state.dialed_at.lock().ok().and_then(|value| value.clone()) {
            body["data"]["dialedAt"] = serde_json::json!(dialed_at);
        }
        if let Some(ended_at) = state.ended_at.lock().ok().and_then(|value| value.clone()) {
            body["data"]["endedAt"] = serde_json::json!(ended_at);
        }
        axum::Json(body).into_response()
    }

    /// 进房时刻只出现在 `/v1/status`（`call` 对象里没有），所以外呼的"接通"判据
    /// 必须能从这个端点读到它。
    async fn fake_status(
        axum::extract::State(state): axum::extract::State<FakeBridgeState>,
        headers: axum::http::HeaderMap,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        if !bridge_request_authorized(&headers, &state) {
            return axum::http::StatusCode::UNAUTHORIZED.into_response();
        }
        let enter_room = state.enter_room.lock().ok().and_then(|value| value.clone());
        axum::Json(serde_json::json!({
            "data": { "avHost": { "enterRoomOutputAt": enter_room } }
        }))
        .into_response()
    }

    async fn fake_dial(
        axum::extract::State(state): axum::extract::State<FakeBridgeState>,
        headers: axum::http::HeaderMap,
        axum::Json(payload): axum::Json<serde_json::Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        if !bridge_request_authorized(&headers, &state) {
            return axum::http::StatusCode::UNAUTHORIZED.into_response();
        }
        if let Some(uin) = payload.get("uin").and_then(serde_json::Value::as_i64)
            && let Ok(mut dials) = state.dials.lock()
        {
            dials.push(uin);
        }
        axum::Json(serde_json::json!({ "ok": true })).into_response()
    }

    /// 装入一份指向替身的 `qq_call` 配置，**Drop 时还原**。
    ///
    /// 漏还原会把全局配置留在测试状态、污染并行跑的其它测试，所以还原放进 Drop 而不是写在
    /// 测试末尾（测试一旦 panic 就走到不了末尾）。
    ///
    /// token 用临时文件而不是环境变量：`set_var` 是进程级的，比配置本身还难还原。
    struct BridgeConfigGuard {
        previous: Option<crate::config::ModelConfig>,
        token_path: std::path::PathBuf,
    }

    impl BridgeConfigGuard {
        fn install(base_url: &str, extra_qq_call: &str) -> Self {
            let token_path = std::env::temp_dir().join(format!(
                "kovi-fake-bridge-token-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::write(&token_path, format!("{FAKE_BRIDGE_TOKEN}\n"))
                .expect("应能写 token 文件");
            let previous = crate::config::get();
            let source = format!(
                "[qq_call]\nenabled = true\nbridge_url = \"{base_url}\"\n\
                 bridge_token_env = \"KOVI_TEST_UNSET_BRIDGE_TOKEN\"\n\
                 bridge_token_file = \"{}\"\n\
                 pulse_server = \"unix:/tmp/kovi-test-pulse\"\n{extra_qq_call}",
                token_path.display()
            );
            crate::config::install(
                crate::config::validate_candidate(&source).expect("候选配置应合法"),
            )
            .expect("应安装测试配置");
            Self {
                previous: Some(previous),
                token_path,
            }
        }
    }

    impl Drop for BridgeConfigGuard {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.take() {
                let _ = crate::config::install(previous);
            }
            let _ = std::fs::remove_file(&self.token_path);
        }
    }

    /// 拨号端到端：真 HTTP、真鉴权、真回执字段。
    ///
    /// 这是 code review 后补的测试——此前 `qq_call` 的桥路径**一条测试都没有**，
    /// 而"她能不能打电话"整条链就压在它上面。
    // 这把锁是**跨测试串行化**用的，整个测试期间必须持有（配置是进程级全局）。
    // 测试内的任务不会去拿同一把锁，所以不存在「等自己」的死锁。
    #[allow(clippy::await_holding_lock)]
    #[test]
    fn dial_peer_dials_through_the_bridge_and_needs_the_receipt() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let _serial = config::config_test_lock();
            let bridge = FakeBridge::start().await;
            let _config = BridgeConfigGuard::install(&bridge.base_url, "");
            let peer = 3_052_405_886_i64;

            // 没有回执：桥受理了，但 AVSDK 没回报 → **不许假装成功**。
            let no_receipt = dial_peer_inner(
                &config::get().qq_call().clone(),
                Some(peer),
                peer,
                Duration::from_millis(200),
            )
            .await;
            assert_eq!(no_receipt, DialOutcome::NoReceipt);
            assert!(!no_receipt.reached_peer(), "没回执不能算联系上了");
            assert_eq!(bridge.dialed(), vec![peer], "拨号请求本身应该发出去了");

            // 回执到了：同一个桥、第二次拨号 → 成功，而且又拨了一次。
            bridge.report_receipt();
            let dialed = dial_peer(&config::get().qq_call().clone(), Some(peer), peer).await;
            assert_eq!(dialed, DialOutcome::Dialed);
            assert!(dialed.reached_peer());
            assert_eq!(bridge.dialed(), vec![peer, peer]);
            // 同一次成功也要留下"这一通是本进程拨的"记录：呼出的通话不会进
            // ringing/connected，调度器只能靠它认领收尾——少了它，那通没接的电话
            // 永远不会被报给 Core（T3 的"改发消息"那条路就废了）。
            assert!(
                super::take_dial(peer),
                "成功拨号必须留下可认领的记录，否则收尾报不出来"
            );
        });
    }

    /// 被拒绝时**一次都不许拨**——只断言返回值的话这条测试是空转的。
    // 这把锁是**跨测试串行化**用的，整个测试期间必须持有（配置是进程级全局）。
    // 测试内的任务不会去拿同一把锁，所以不存在「等自己」的死锁。
    #[allow(clippy::await_holding_lock)]
    #[test]
    fn refusals_never_reach_the_bridge() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let _serial = config::config_test_lock();
            let peer = 3_052_405_887_i64;

            // 名单外：主管理员是别人，peer 不在授权名单里。
            let bridge = FakeBridge::start().await;
            let _config = BridgeConfigGuard::install(&bridge.base_url, "");
            let refused = dial_peer(&config::get().qq_call().clone(), Some(1), peer).await;
            assert_eq!(refused, DialOutcome::NotAuthorized);
            assert!(bridge.dialed().is_empty(), "名单外不该拨号");
            assert!(
                !can_dial(&config::get().qq_call().clone(), Some(1), peer).await,
                "选媒介时的判据必须与真拨号一致"
            );
            drop(_config);

            // 正在通话中：桥报告进了房。
            let bridge = FakeBridge::start().await;
            bridge.set_phase("connected");
            let _config = BridgeConfigGuard::install(&bridge.base_url, "");
            let busy = dial_peer(&config::get().qq_call().clone(), Some(peer), peer).await;
            assert_eq!(busy, DialOutcome::AlreadyInCall);
            assert!(bridge.dialed().is_empty(), "通话中不该再拨");
            assert!(!can_dial(&config::get().qq_call().clone(), Some(peer), peer).await);
            drop(_config);

            // 静默时段：`00:00-00:00` 按"整天静默"处理（起止相同是那条有意的规则）。
            let bridge = FakeBridge::start().await;
            let _config = BridgeConfigGuard::install(
                &bridge.base_url,
                "outgoing_quiet_hours = \"00:00-00:00\"\n",
            );
            let quiet = dial_peer(&config::get().qq_call().clone(), Some(peer), peer).await;
            assert_eq!(quiet, DialOutcome::QuietHours);
            assert!(bridge.dialed().is_empty(), "静默时段不该拨号");
            assert!(!can_dial(&config::get().qq_call().clone(), Some(peer), peer).await);
        });
    }

    /// 授权通过、桥空闲、有回执 → `can_dial` 与真拨号都同意（同一条判据的两个用法）。
    // 这把锁是**跨测试串行化**用的，整个测试期间必须持有（配置是进程级全局）。
    // 测试内的任务不会去拿同一把锁，所以不存在「等自己」的死锁。
    #[allow(clippy::await_holding_lock)]
    #[test]
    fn can_dial_agrees_with_a_real_dial() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let _serial = config::config_test_lock();
            let bridge = FakeBridge::start().await;
            bridge.report_receipt();
            let _config = BridgeConfigGuard::install(&bridge.base_url, "");
            let peer = 3_052_405_888_i64;

            assert!(
                can_dial(&config::get().qq_call().clone(), Some(peer), peer).await,
                "选媒介时说能打"
            );
            assert!(bridge.dialed().is_empty(), "can_dial 只查不拨");
            let outcome = dial_peer(&config::get().qq_call().clone(), Some(peer), peer).await;
            assert_eq!(outcome, DialOutcome::Dialed, "真拨号也必须成功");
            assert_eq!(bridge.dialed(), vec![peer]);
        });
    }

    /// 待用开场白：一句话只给一通电话用一次，而且只给它对应的那个人。
    #[test]
    fn a_pending_opening_is_used_once_and_only_for_its_peer() {
        use super::{remember_opening, take_opening};
        remember_opening(1001, "喂，是我，刚想起件事");
        assert_eq!(take_opening(1001).as_deref(), Some("喂，是我，刚想起件事"));
        assert_eq!(take_opening(1001), None, "取过就该没了");
        assert_eq!(take_opening(1002), None, "不能串到别人身上");
    }

    /// 空开场白不占位——否则一通没有话可说的外呼会挤掉真正有开场白的那通。
    #[test]
    fn a_blank_opening_is_not_stored() {
        use super::{remember_opening, take_opening};
        remember_opening(2001, "   ");
        assert_eq!(take_opening(2001), None);
        remember_opening(2001, "");
        assert_eq!(take_opening(2001), None);
    }

    /// 过期与超量都由写入路径收口，不会无限攒着。
    ///
    /// 过期判据用的是单调时钟，测试直接把它写旧，而不是去 sleep。
    #[test]
    fn pending_openings_expire_and_stay_bounded() {
        use super::{
            MAX_PENDING_OPENINGS, PENDING_OPENING_TTL, PENDING_OPENINGS, remember_opening,
            take_opening,
        };
        use std::time::Duration;

        // 塞一条"早就过期"的，下一次读写就该把它清掉。
        {
            let mut guard = PENDING_OPENINGS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(
                3001,
                (
                    "过期的开场白".to_string(),
                    std::time::Instant::now() - PENDING_OPENING_TTL - Duration::from_secs(1),
                ),
            );
        }
        assert_eq!(take_opening(3001), None, "过期条目不该还能用");

        // 超出上限时丢最早的，长度保持有界。
        for peer in 0..(MAX_PENDING_OPENINGS as i64 + 10) {
            remember_opening(4000 + peer, "在吗");
        }
        let length = PENDING_OPENINGS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        assert!(
            length <= MAX_PENDING_OPENINGS,
            "待用开场白必须有界，实际 {length}"
        );
        // 最早的已经被挤掉，最后写进去的还在。
        assert_eq!(take_opening(4000), None, "最早的应该被挤掉");
        assert!(
            take_opening(4000 + MAX_PENDING_OPENINGS as i64 + 9).is_some(),
            "最后写入的应该还在"
        );
    }

    /// `reached_peer` 只对"真的拨出去了"为真——拨号失败时靠它撤销开场白。
    #[test]
    fn only_a_dialed_outcome_counts_as_reaching_the_peer() {
        use super::DialOutcome;
        assert!(DialOutcome::Dialed.reached_peer());
        for outcome in [
            DialOutcome::NoReceipt,
            DialOutcome::Disabled,
            DialOutcome::OutgoingDisabled,
            DialOutcome::NotAuthorized,
            DialOutcome::AlreadyInCall,
            DialOutcome::BridgeUnavailable("bridge down".to_string()),
        ] {
            assert!(
                !outcome.reached_peer(),
                "{outcome:?} 没拨出去，不能被当成联系上了"
            );
        }
    }

    #[test]
    fn missed_call_needs_a_live_previous_phase() {
        use super::is_missed_call;
        // 真的漏接：亲眼见它振铃，却从未进房。
        assert!(is_missed_call(CallPhase::Ringing, false));
        assert!(is_missed_call(CallPhase::Accepting, false));
        // 接通过就不算漏接。
        assert!(!is_missed_call(CallPhase::Ringing, true));
        // 启动时桥里残留的结束状态（上一阶段是 Idle）不算——那会误报。
        assert!(!is_missed_call(CallPhase::Idle, false));
    }

    use super::bridge::{BridgeClient, CallPhase, CallState};

    /// 回归：2026-09-16 12:42 那通外呼——桥的相位是 `ended`（进房写下的 `connected`
    /// 被 125 毫秒后那条 destroy 覆盖了），但**进房时间戳晚于本次拨号**，所以它是接通了。
    ///
    /// 改之前这里判成"没接通、0 秒"：她给用户发了"没接通"，而电话其实正连着；会话也
    /// 因此从没启动，接通之后她那侧全程静音。
    #[test]
    fn a_phase_that_says_ended_does_not_undo_a_real_room_entry() {
        use super::outgoing_answered;
        let dialed = "2026-09-16T04:42:12.710Z";
        let entered = "2026-09-16T04:42:22.264Z";
        assert!(
            outgoing_answered(Some(dialed), Some(entered)),
            "进房晚于本次拨号就是接通"
        );

        // 上一通留下的旧进房时间戳不算本次接通。
        assert!(!outgoing_answered(
            Some(dialed),
            Some("2026-09-13T14:29:33.608Z")
        ));
        // 缺一边、或者解析不出来，一律算"没接通"：宁可少说，不要凭空宣称接通。
        assert!(!outgoing_answered(None, Some(entered)));
        assert!(!outgoing_answered(Some(dialed), None));
        assert!(!outgoing_answered(Some("not a time"), Some(entered)));
        assert!(!outgoing_answered(Some(dialed), Some("not a time")));
    }

    /// 进房那一刻紧跟的 destroy 是房间建立的信令，不是挂断；出了宽限窗的才算。
    #[test]
    fn only_a_destroy_outside_the_grace_window_ends_an_outgoing_call() {
        use super::outgoing_ended_after_grace;
        let entered = "2026-09-16T04:42:22.264Z";
        // 实测那条：进房后 125 毫秒。
        assert!(!outgoing_ended_after_grace(
            entered,
            "2026-09-16T04:42:22.389Z"
        ));
        // 真正挂断：72 秒之后。
        assert!(outgoing_ended_after_grace(
            entered,
            "2026-09-16T04:43:34.946Z"
        ));
        // 解析不了就不下结论（当作没结束，交给采集与时长上限兜底）。
        assert!(!outgoing_ended_after_grace(entered, "nope"));
    }

    /// 进房时刻走 `/v1/status` 的 `avHost.enterRoomOutputAt`：替身把路径与形状一起钉住。
    // 这把锁是**跨测试串行化**用的，整个测试期间必须持有（配置是进程级全局）。
    // 测试内的任务不会去拿同一把锁，所以不存在「等自己」的死锁。
    #[allow(clippy::await_holding_lock)]
    #[test]
    fn the_room_entry_time_is_read_from_the_status_endpoint() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let _serial = config::config_test_lock();
            let bridge = FakeBridge::start().await;
            let _config = BridgeConfigGuard::install(&bridge.base_url, "");
            let client = BridgeClient::new(&config::get().qq_call().clone()).expect("桥客户端");

            assert_eq!(
                client.room_entered_at().await.expect("应能读状态"),
                None,
                "没进过房就是 None"
            );
            bridge.set_call_times(
                Some("2026-09-16T04:42:12.710Z"),
                Some("2026-09-16T04:42:22.389Z"),
                Some("2026-09-16T04:42:22.264Z"),
            );
            assert_eq!(
                client
                    .room_entered_at()
                    .await
                    .expect("应能读状态")
                    .as_deref(),
                Some("2026-09-16T04:42:22.264Z")
            );
        });
    }

    /// 本进程没见过的通话，收尾一律不报——这是 2026-09-16 那次的回归测试。
    ///
    /// 桥（QQ 客户端里的 AVSDK 插件）是常驻进程，通话状态跨 bot 重启存活：每次重启都会
    /// 读到上一次通话的 `ended`。那不是"刚刚结束的通话"——既不该变成她记忆里一通没接的
    /// 电话，也不该凭空触发一轮"要不要改发消息"的规划。
    #[test]
    fn a_call_this_process_never_watched_is_not_reported() {
        use super::call_end_to_report;
        let _serial = config::config_test_lock();

        // 上一通是别人打来的：桥残留 `callerUin`。
        let incoming: CallState = serde_json::from_str(
            r#"{"phase":"ended","callerUin":"3052405886","callerName":"小猫","endReason":12}"#,
        )
        .expect("可解析");
        assert_eq!(
            call_end_to_report(false, &incoming),
            None,
            "没见过的来电不该上报"
        );

        // 上一通是她自己拨的：桥残留 `dialedUin`。**这个变体更重**——它会判成"必办"，
        // 一开机就跑一轮规划、可能真的发出一条"刚才没打通"的消息。
        let outgoing: CallState =
            serde_json::from_str(r#"{"phase":"ended","dialedUin":3052405886}"#).expect("可解析");
        assert_eq!(
            call_end_to_report(false, &outgoing),
            None,
            "桥残留的被叫号不等于本进程拨过"
        );
    }

    /// 亲眼见过的、以及本进程真的拨出去的那一通，收尾必须照报。
    #[test]
    fn a_witnessed_or_self_dialed_call_is_reported() {
        use super::{call_end_to_report, remember_dial, take_dial};
        let _serial = config::config_test_lock();

        // 见过它振铃的来电。
        let incoming: CallState =
            serde_json::from_str(r#"{"phase":"ended","callerUin":"3052405886"}"#).expect("可解析");
        assert_eq!(call_end_to_report(true, &incoming), Some(3_052_405_886));

        // 自己拨出去、桥只回 `ended` 的那一通（呼出的通话不进 ringing/connected）。
        let outgoing: CallState =
            serde_json::from_str(r#"{"phase":"ended","dialedUin":1824074367}"#).expect("可解析");
        assert!(!take_dial(1_824_074_367), "前置条件：这条拨号记录还没写过");
        assert_eq!(
            call_end_to_report(false, &outgoing),
            None,
            "没拨过就不能认领"
        );
        remember_dial(1_824_074_367);
        assert_eq!(call_end_to_report(false, &outgoing), Some(1_824_074_367));
        assert_eq!(
            call_end_to_report(false, &outgoing),
            None,
            "同一次收尾只报一次：桥可能在同一个终态上反复上报"
        );
    }

    /// 外呼记录同样由写入路径收口：过期清掉、超量丢最早，不会无限攒着。
    #[test]
    fn dial_records_expire_and_stay_bounded() {
        use super::{
            DIAL_RECORD_TTL, DIALED_THIS_PROCESS, MAX_DIAL_RECORDS, remember_dial, take_dial,
        };
        let _serial = config::config_test_lock();

        // 塞一条"早就过期"的：下一次读写就该把它清掉（判据用单调时钟，不去 sleep）。
        {
            let mut guard = DIALED_THIS_PROCESS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(
                5001,
                std::time::Instant::now() - DIAL_RECORD_TTL - Duration::from_secs(1),
            );
        }
        assert!(!take_dial(5001), "过期条目不该还能认领");

        for peer in 0..(MAX_DIAL_RECORDS as i64 + 10) {
            remember_dial(6000 + peer);
        }
        let length = DIALED_THIS_PROCESS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        assert!(
            length <= MAX_DIAL_RECORDS,
            "外呼记录必须有界，实际 {length}"
        );
        assert!(!take_dial(6000), "最早的应该被挤掉");
        assert!(
            take_dial(6000 + MAX_DIAL_RECORDS as i64 + 9),
            "最后写入的应该还在"
        );
    }

    /// 桥的通话对象跨进程存活：开机第一轮读到的 `enterRoomOutputAt` 可能是**上一通**
    /// 留下的（它是时间戳，通话结束不会清空）。那一通既不能被当成"刚接通"去开会话，
    /// 也不能被当成"刚刚没人接"。
    #[test]
    fn a_stale_outgoing_call_is_not_treated_as_a_fresh_answer() {
        use super::{OutgoingDisposition, dial_is_after, outgoing_disposition};

        let live: CallState = serde_json::from_str(
            r#"{"phase":"ended","dialedUin":3052405886,"dialedAt":"2026-09-16T04:42:12.710Z","endedAt":"2026-09-16T04:42:22.389Z"}"#,
        )
        .expect("可解析");
        let room = Some("2026-09-16T04:42:22.264Z");
        assert_eq!(
            outgoing_disposition(&live, room),
            OutgoingDisposition::Live,
            "进房后 125 毫秒那条 destroy 是建立信令，不算结束"
        );

        // 同一通真的结束之后（线上那次是 72 秒后）：接通了、但已经结束。
        let over: CallState = serde_json::from_str(
            r#"{"phase":"ended","dialedUin":3052405886,"dialedAt":"2026-09-16T04:42:12.710Z","endedAt":"2026-09-16T04:43:34.946Z"}"#,
        )
        .expect("可解析");
        assert_eq!(
            outgoing_disposition(&over, room),
            OutgoingDisposition::Over,
            "已结束的通话不能拿它当'刚接通'去开会话"
        );

        // 没进过房就是还没接通。
        assert_eq!(
            outgoing_disposition(&over, Some("2026-09-13T14:29:33.608Z")),
            OutgoingDisposition::NotYetAnswered
        );

        // 新鲜度：调度器起来之前的拨号不属于"我们看到的这一段"。
        let started = super::parse_bridge_time("2026-09-16T12:38:00Z").expect("时刻");
        assert!(
            !dial_is_after(Some("2026-09-16T04:42:12.710Z"), started),
            "上一通不是本进程看着拨出去的"
        );
        assert!(dial_is_after(Some("2026-09-16T12:39:00Z"), started));
        assert!(!dial_is_after(None, started));
        assert!(!dial_is_after(Some("not a time"), started));
    }

    /// 回归（2026-09-16 13:07）：桥里还留着上一通的 `endedAt` 与进房时刻，新的一通
    /// 刚拨出去就被判成"没人接"。**证据必须能归属到本通**（晚于 `dialedAt`）。
    #[test]
    fn a_previous_calls_evidence_does_not_apply_to_a_brand_new_call() {
        use super::{OutgoingDisposition, outgoing_disposition, outgoing_end};

        // 这一通刚拨出去（05:07:04.098Z），桥里还留着上一通的一切。
        let fresh: CallState = serde_json::from_str(
            r#"{"phase":"ended","dialedUin":3052405886,"dialedAt":"2026-09-16T05:07:04.098Z","endedAt":"2026-09-16T04:43:34.946Z"}"#,
        )
        .expect("可解析");
        assert!(
            outgoing_end(&fresh).is_none(),
            "上一通的结束时刻不算这一通结束"
        );
        assert_eq!(
            outgoing_disposition(&fresh, Some("2026-09-16T04:42:22.264Z")),
            OutgoingDisposition::NotYetAnswered,
            "上一通的进房时刻也不算这一通接通"
        );

        // 同一通真接通了：进房 05:07:07.568Z，157 毫秒后那条建立期 destroy 不算结束，
        // 这一通该起会话——线上那次就是因为误判成"无人接听"而没起。
        let answered: CallState = serde_json::from_str(
            r#"{"phase":"ended","dialedUin":3052405886,"dialedAt":"2026-09-16T05:07:04.098Z","endedAt":"2026-09-16T05:07:07.725Z"}"#,
        )
        .expect("可解析");
        assert_eq!(
            outgoing_disposition(&answered, Some("2026-09-16T05:07:07.568Z")),
            OutgoingDisposition::Live,
            "进房之后 157 毫秒那条 destroy 是建立信令，这一通该起会话"
        );
    }

    #[test]
    fn connected_phase_drives_a_session() {
        let state: CallState = serde_json::from_str(
            r#"{"phase":"connected","inviteAt":"2026-09-10T12:00:00.000Z","callerUin":"10001","callerName":"朋友"}"#,
        )
        .expect("桥的接通响应应可解析");
        assert_eq!(state.phase(), CallPhase::Connected);
        assert_eq!(state.caller(), Some(10001));
        assert_eq!(state.caller_name.as_deref(), Some("朋友"));
    }

    #[test]
    fn ringing_does_not_start_a_session() {
        let state: CallState = serde_json::from_str(r#"{"phase":"ringing"}"#).expect("可解析");
        assert!(state.phase().is_live());
        assert_ne!(state.phase(), CallPhase::Connected);
    }
}
