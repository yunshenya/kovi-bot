// SPDX-License-Identifier: GPL-3.0-only
//! 抖音续火花：工具契约 + 日计划器 + 模板渲染。
//!
//! 分三层，这一层只放**纯逻辑**：
//! - 工具名、sidecar 的数据形状、文本清洗；
//! - 「今天几点发」的纯函数计划（时区、抖动、补跑窗口、失败重试）；
//! - 模板渲染与结果摘要。
//!
//! 真正发消息的是宿主（`plugins/model/src/host/douyin_spark.rs`），它把
//! 回环 HTTP 的细节留在自己那一层；定时由宿主的后台回合驱动。这样计划器
//! 可以在没有抖音账号、没有浏览器的情况下被测到。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use chrono::TimeZone;
use serde::{Deserialize, Serialize};

use crate::token_guard::DEFAULT_TZ;

/// 只读：登录态、白名单里每个人的火花天数。
pub const SPARK_STATUS_TOOL: &str = "dy_spark_status";
/// 发送：给白名单里的会话各发一条私信。
pub const SPARK_SEND_TOOL: &str = "dy_spark_send";
/// 登录：让 sidecar 出一张二维码，发到当前私聊。
pub const SPARK_LOGIN_TOOL: &str = "dy_spark_login";
/// 扫码后到了「身份验证」页：把主人发来的短信验证码填进去。
pub const SPARK_LOGIN_CODE_TOOL: &str = "dy_spark_login_code";
/// 列出抖音私信里的会话与火花进度（只读）。
pub const SPARK_FRIENDS_TOOL: &str = "dy_spark_friends";

pub const SPARK_TOOLS: &[&str] = &[
    SPARK_STATUS_TOOL,
    SPARK_SEND_TOOL,
    SPARK_LOGIN_TOOL,
    SPARK_LOGIN_CODE_TOOL,
    SPARK_FRIENDS_TOOL,
];

/// 默认发送时刻：晚上十点。太早会撞上主人还在用手机，太晚容易跨天。
pub const DEFAULT_HHMM: &str = "22:00";
/// 发送时间最多往后抖多少分钟。只往后抖：提前发会让「今天」这个概念错位。
pub const MAX_JITTER_MINUTES: u32 = 120;
/// 错过发送时刻后仍然补跑多久。跨天前留出的最后窗口。
pub const DEFAULT_CATCHUP_MINUTES: i64 = 180;
/// 一次最多给多少个会话发。防止配置抄错把整个好友列表刷一遍。
pub const MAX_TARGETS: usize = 20;
/// 单条私信的字数上限（按字符，不是字节）。
pub const MAX_TEXT_CHARS: usize = 200;
/// 单条模板的字数上限。
pub const MAX_TEMPLATE_CHARS: usize = 400;

/// 一个会话 today 的火花状态。字段全部来自抖音，不自己推算。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SparkTargetState {
    /// 会话显示名（备注优先，和 sidecar 里的白名单是同一个字符串）。
    pub target: String,
    /// 抖音会话列表里能不能找到这个人。
    #[serde(default)]
    pub found: bool,
    /// 已连续互动天数；`None` 表示 sidecar 没读到。
    #[serde(default)]
    pub spark_days: Option<u32>,
    /// 抖音自己给的状态文本（如「今天已互动」「重燃中」）。
    #[serde(default)]
    pub state: Option<String>,
}

/// `GET /status` 的响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SparkStatus {
    #[serde(default)]
    pub logged_in: bool,
    /// sidecar 正在用的浏览器（排查「为什么没发出去」时有用）。
    #[serde(default)]
    pub browser: Option<String>,
    #[serde(default)]
    pub targets: Vec<SparkTargetState>,
}

/// 一个会话的发送结果。`ok` 与 `skipped` 互斥：跳过不是失败。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SparkTargetResult {
    pub target: String,
    #[serde(default)]
    pub ok: bool,
    /// 今天已经发过，sidecar 主动跳过。
    #[serde(default)]
    pub skipped: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub spark_days: Option<u32>,
}

/// `POST /send` 的响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SparkSendReport {
    /// 实际发出去的文本。模板渲染在宿主侧完成，这里回显是为了让报告和日志
    /// 能对上「到底发了哪一句」。
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub results: Vec<SparkTargetResult>,
}

impl SparkSendReport {
    /// 真正发出去的条数（跳过的不算）。
    #[must_use]
    pub fn sent(&self) -> usize {
        self.results.iter().filter(|r| r.ok).count()
    }

    /// 今天已经发过而跳过的条数。
    #[must_use]
    pub fn skipped(&self) -> usize {
        self.results.iter().filter(|r| r.skipped).count()
    }

    /// 失败的条数（既没成功也没跳过）。
    #[must_use]
    pub fn failed(&self) -> usize {
        self.results.iter().filter(|r| !r.ok && !r.skipped).count()
    }
}

/// 一条待发的私信：发给谁、发什么。
///
/// 一次扫码登录的现场：二维码 + 它多久过期。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparkLoginQr {
    pub session_id: String,
    /// PNG 的 base64（不带 `data:` / `base64://` 前缀）。
    pub qr_base64: String,
    /// sidecar 那张码的有效期。轮询按它超时。
    #[serde(default = "default_login_ttl")]
    pub expires_in_seconds: u64,
}

fn default_login_ttl() -> u64 {
    120
}

/// 扫码进度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SparkLoginState {
    #[default]
    Waiting,
    Confirmed,
    Expired,
    /// 扫码后到了「身份验证」页：sidecar 已经替人点了「接收短信验证码」，
    /// 等主人把手机收到的码发回来。
    SmsSent,
    /// 验证码不对或验证失败，这张码不能再用了。
    Failed,
}

/// 私信列表里的一个会话。`spark` 是抖音自己标的进度（`点亮中 1/3`），
/// 拿不到时为空串。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparkFriend {
    pub name: String,
    #[serde(default)]
    pub spark: String,
}

/// 逐目标传文本而不是「一句话发给所有人」：每天给几个朋友发一模一样的
/// 内容，既是风控最讨厌的形状，也不像真人。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparkMessage {
    pub target: String,
    pub text: String,
}

/// 上一次跑完的结果，给 `dy_spark_status` 和提示词看。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SparkLastResult {
    /// 毫秒时间戳。
    pub at: f64,
    /// 本地时间的人话（`12-03 22:01`），模型不用自己换算。
    pub at_text: String,
    /// 这一轮是否全部成功（被 sidecar 跳过算成功）。
    pub ok: bool,
    /// 给主人看的摘要，和 QQ 里那条报告同一句话。
    pub summary: String,
}

/// 进程内的续火花状态。
///
/// 以前它藏在 `surf_entry` 的私有静态里，`dy_spark_status` 看不见——芸汐
/// 只能从历史里猜「今天发没发」。挪到这里之后，后台任务和工具读同一份。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SparkRuntime {
    /// 已经跑过一轮的本地日期（`2026-12-03`）。
    pub sent_date: String,
    /// 下一次重试的时刻；`0.0` 表示没有。
    pub retry_at: f64,
    /// 正在跑。后台回合之间不能并发做同一件事。
    pub running: bool,
    /// 上一次发登录二维码的时间；用来做冷却。
    pub login_offered_at: f64,
    /// 正在等主人扫码。
    pub login_polling: bool,
    /// 上一次的结果。
    pub last_result: Option<SparkLastResult>,
    /// 工具路径刚发出去、还没人认领的扫码会话。
    pub login_session: String,
    /// 这个会话的截止时间（毫秒）；到点还没扫完就不必再轮询。
    pub login_session_until: f64,
}

static RUNTIME: OnceLock<Mutex<SparkRuntime>> = OnceLock::new();

impl SparkRuntime {
    /// 重启后清掉「此刻正在做」的瞬时标记。
    ///
    /// `running` / `login_polling` 描述的是**进程内**正在发生的事；从库里读
    /// 回来的时候那些任务早就不在了。清掉是安全的：下一拍会按 sent_date /
    /// retry_at 重新判断，而 sidecar 的发送台账仍然拦着重复发送。
    #[must_use]
    pub fn after_restart(mut self) -> Self {
        self.running = false;
        self.login_polling = false;
        self.login_session.clear();
        self.login_session_until = 0.0;
        self
    }
}

/// 用落库的状态覆盖进程内那份（启动时调一次）。
pub fn replace_runtime(next: SparkRuntime) {
    with_runtime(|state| *state = next.after_restart());
}

/// 读改写进程内状态。锁中毒时继续用里面的值——比丢掉状态安全。
pub fn with_runtime<T>(f: impl FnOnce(&mut SparkRuntime) -> T) -> T {
    let mut guard = RUNTIME
        .get_or_init(|| Mutex::new(SparkRuntime::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

/// 一份拷贝，给工具层拼 JSON。
#[must_use]
pub fn runtime_snapshot() -> SparkRuntime {
    with_runtime(|state| state.clone())
}

/// 后台轮询要不要接手这个扫码会话；返回剩余秒数。
///
/// 工具路径发完码就结束了，由后台任务接手轮询；已经在轮询、会话为空或
/// 已过期时都不接手。
#[must_use]
pub fn pending_login_poll_seconds(
    session: &str,
    until: f64,
    polling: bool,
    now: f64,
) -> Option<u64> {
    if session.is_empty() || polling || until <= now {
        return None;
    }
    Some(((until - now) / 1000.0).ceil().max(10.0) as u64)
}

/// 本地时间的人话：`12-03 22:01`。
#[must_use]
pub fn local_stamp(now: f64) -> String {
    local_at(now).format("%m-%d %H:%M").to_string()
}

/// `dy_spark_status` 的返回体：登录态 + 每人天数 + 后台运行状态。
#[must_use]
pub fn status_view(
    status: &SparkStatus,
    runtime: &SparkRuntime,
    send_hhmm: Option<&str>,
    now: f64,
) -> serde_json::Value {
    serde_json::json!({
        "logged_in": status.logged_in,
        "browser": status.browser,
        "send_hhmm": send_hhmm.unwrap_or(""),
        "targets": status
            .targets
            .iter()
            .map(|item| serde_json::json!({
                "target": item.target,
                "found": item.found,
                "spark_days": item.spark_days,
                "state": item.state,
            }))
            .collect::<Vec<_>>(),
        "runtime": {
            "sent_today": !runtime.sent_date.is_empty()
                && runtime.sent_date == local_date_key(now),
            "sent_date": runtime.sent_date,
            "retry_at": runtime.retry_at,
            "retry_at_text": if runtime.retry_at > 0.0 {
                local_stamp(runtime.retry_at)
            } else {
                String::new()
            },
            "running": runtime.running,
            "login_polling": runtime.login_polling,
            "login_offered_at_text": if runtime.login_offered_at > 0.0 {
                local_stamp(runtime.login_offered_at)
            } else {
                String::new()
            },
            "last_result": runtime.last_result,
        },
    })
}

pub type SparkFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// 配置里的每日计划。工具层用它在不碰配置文件的前提下算出「下次几点」。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SparkPlanHint {
    /// `HH:MM`（已归一化）。
    pub hhmm: String,
    /// 发送时刻之后最多随机延后多少分钟。
    pub jitter_minutes: u32,
    /// 错过发送时刻后还能补跑多久（毫秒）。
    pub catch_up_ms: i64,
}

/// 宿主实现的 sidecar 客户端。文本由调用方给（模型或模板）。
pub trait SparkProvider: Send + Sync {
    /// 查状态。`targets` 是**生效**名单（工具覆盖优先于配置）：状态里的火花
    /// 天数按它来查，所以不能再用「安装时冻结的那份配置」。
    fn status<'a>(&'a self, targets: &'a [String]) -> SparkFuture<'a, SparkStatus>;
    fn send<'a>(&'a self, messages: &'a [SparkMessage]) -> SparkFuture<'a, SparkSendReport>;
    /// 配置里的目标名单。工具层用它把「一句话」铺成逐目标的私信。
    fn targets(&self) -> Vec<String>;
    /// 开一次扫码登录，返回二维码。
    fn login_start<'a>(&'a self) -> SparkFuture<'a, SparkLoginQr>;
    /// 问一次扫码进度。
    fn login_poll<'a>(&'a self, session_id: &'a str) -> SparkFuture<'a, SparkLoginState>;
    /// 把主人发来的短信验证码填进「身份验证」页并点「验证」。
    fn login_code<'a>(&'a self, session_id: &'a str, code: &'a str) -> SparkFuture<'a, ()>;
    /// 列出私信里的会话与火花进度。只读。
    fn friends<'a>(&'a self) -> SparkFuture<'a, Vec<SparkFriend>>;
    /// 配置里的每日计划（时刻、抖动、补跑窗口），给状态查询和 `scheduled_tasks` 用。
    fn plan_hint(&self) -> SparkPlanHint;
}

static PROVIDER: OnceLock<Arc<dyn SparkProvider>> = OnceLock::new();

/// 安装宿主后端。进程内只装一次；第二次返回 `false`。
pub fn install(provider: Arc<dyn SparkProvider>) -> bool {
    PROVIDER.set(provider).is_ok()
}

pub fn provider() -> Option<&'static Arc<dyn SparkProvider>> {
    PROVIDER.get()
}

pub fn is_spark_tool(name: &str) -> bool {
    SPARK_TOOLS.contains(&name)
}

/// `"22:00"` / `"22:00:00"` → `(22, 0, "22:00")`。
///
/// 非法值回落到 [`DEFAULT_HHMM`]，和问候一样：配置写错不该让整个功能消失，
/// 但它必须落在日志里（调用方负责告警）。
pub fn parse_hhmm(value: &str) -> (u32, u32, String) {
    let text = value.trim();
    let mut parts = text.split(':');
    let (Some(hh), Some(mm), None) = (parts.next(), parts.next(), parts.next()) else {
        return fallback_hhmm();
    };
    let (Ok(hh), Ok(mm)) = (hh.parse::<u32>(), mm.parse::<u32>()) else {
        return fallback_hhmm();
    };
    if hh > 23 || mm > 59 {
        return fallback_hhmm();
    }
    (hh, mm, format!("{hh:02}:{mm:02}"))
}

fn fallback_hhmm() -> (u32, u32, String) {
    (22, 0, DEFAULT_HHMM.to_string())
}

/// 当天在配置时刻之后的固定抖动（毫秒）。
///
/// 用日期键做哈希，**同一天每次调用都得到同一个值**——否则每 60 秒一拍都会
/// 重新掷一次骰子，「几点发」就变成了「永远在下一拍发」。只在 `[0, jitter]`
/// 区间取，不提前。
#[must_use]
pub fn daily_jitter_ms(date_key: &str, jitter_minutes: u32) -> i64 {
    let span_minutes = u64::from(jitter_minutes.min(MAX_JITTER_MINUTES));
    if span_minutes == 0 {
        return 0;
    }
    let span_ms = span_minutes * 60_000;
    // FNV-1a：稳定、无依赖、跨进程一致（重启后同一时刻仍然成立）。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in date_key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash % span_ms) as i64
}

/// 一轮失败的性质。决定「还要不要补一次」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundFailure {
    /// 暂时性失败（sidecar 卡住、HTTP 错误）：当天还能补一次。
    Transient,
    /// 名单为空 / 一个都没找到：配置问题，重试不会变好。
    NothingToSend,
    /// 登录态失效：只能等主人扫码。
    LoginExpired,
}

/// 失败之后怎么处置。
#[derive(Debug, Clone, PartialEq)]
pub enum AfterFailure {
    /// 今天到此为止，`date` 是要写进 `sent_date` 的那一天。
    Done { date: String },
    /// 到这个时刻再补一次。
    RetryAt(f64),
}

/// 一轮失败后的状态迁移。纯函数，方便把「一天只补一次」这条规则钉住。
///
/// - 配置问题（名单为空）和登录失效不重试：前者重试不会变好，后者只能等扫码；
/// - 暂时性失败只补一次：补跑也失败就收工；
/// - 补跑跨过零点时，「跑过一轮」的日期记在**原来那一轮**的日期上，不能把
///   第二天 22:00 的那一轮也吞掉。
#[must_use]
pub fn after_failure(
    failure: RoundFailure,
    retrying: bool,
    now: f64,
    retry_ms: f64,
    last_retry_at: f64,
) -> AfterFailure {
    match failure {
        RoundFailure::NothingToSend | RoundFailure::LoginExpired => AfterFailure::Done {
            date: local_date_key(now),
        },
        RoundFailure::Transient if retrying => {
            let failed_at = if last_retry_at > retry_ms {
                last_retry_at - retry_ms
            } else {
                now
            };
            AfterFailure::Done {
                date: local_date_key(failed_at),
            }
        }
        RoundFailure::Transient => AfterFailure::RetryAt(now + retry_ms),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparkMode {
    /// 还没到点。
    Scheduled,
    /// 当天错过了发送时刻，但在补跑窗口内。
    Catchup,
    /// 上一次失败后的重试。
    Retry,
    /// 今天已经发过（或已经过了补跑窗口），等明天。
    Tomorrow,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SparkPlan {
    /// 下一次应该动手的时间（毫秒时间戳）。
    pub fire_at: f64,
    pub mode: SparkMode,
}

impl SparkPlan {
    /// 后台回合是否应该现在就跑。
    ///
    /// 判据是「计划时刻到了、且不是明天」：`Scheduled` 在时间走到的下一拍
    /// 同样算到期，调用方不必先重算一次计划再判断。
    #[must_use]
    pub fn is_due(&self, now: f64) -> bool {
        !matches!(self.mode, SparkMode::Tomorrow) && self.fire_at <= now + 1_000.0
    }
}

/// 当天的发送计划（不含一次性时刻；要一次性用
/// [`plan_daily_renewal_minutes`]）。
///
/// - `sent_today`：今天已经成功跑过一轮（含全部跳过）→ 明天再说；
/// - `retry_at`：上一次失败后约定的重试时刻，`0.0` 表示没有；
/// - `jitter_ms`：当天固定的延后量，见 [`daily_jitter_ms`]。
#[must_use]
pub fn plan_daily_renewal(
    now: f64,
    hh: u32,
    mm: u32,
    jitter_ms: i64,
    catch_up_ms: f64,
    sent_today: bool,
    retry_at: f64,
) -> SparkPlan {
    let input = DailyRenewal {
        hh,
        mm,
        jitter_minutes: 0,
        catch_up_ms,
        sent_today,
        retry_at,
        one_off: 0.0,
        skip_today: false,
        paused_until: 0.0,
    };
    plan_with(now, &input, jitter_ms, jitter_ms)
}

/// 一次计划计算的输入。参数到了八个之后，位置参数开始容易传错（`hh` 与
/// `jitter` 都是数字），所以收成一个结构体。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DailyRenewal {
    pub hh: u32,
    pub mm: u32,
    /// 发送时刻之后最多随机延后多少分钟，按各自那天的日期键计算。
    pub jitter_minutes: u32,
    pub catch_up_ms: f64,
    pub sent_today: bool,
    pub retry_at: f64,
    /// 一次性时刻（毫秒），`0.0` = 没有。它只覆盖自己那一天，也不再叠加
    /// 抖动——主人点名了「九点」就不该被随机推到九点十几分。
    pub one_off: f64,
    /// 今天这一天跳过（主人说「今天别发」）。
    pub skip_today: bool,
    /// 暂停到这个时刻（毫秒），`0.0` = 没有。到点自动恢复。
    pub paused_until: f64,
}

/// 和 [`plan_daily_renewal`] 一样，但抖动按**各自那天**的日期键计算。
///
/// 后台回合和状态查询都必须走这一条：`plan.fire_at` 在 `Tomorrow` 模式下会被
/// 显示成「明天几点发」，拿今天的抖动去算明天会差几十分钟到两小时。
#[must_use]
pub fn plan_daily_renewal_minutes(now: f64, input: &DailyRenewal) -> SparkPlan {
    let today_jitter = daily_jitter_ms(&local_date_key(now), input.jitter_minutes);
    let tomorrow_jitter = daily_jitter_ms(&local_date_key(now + DAY_MS), input.jitter_minutes);
    plan_with(now, input, today_jitter, tomorrow_jitter)
}

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

fn plan_with(
    now: f64,
    input: &DailyRenewal,
    today_jitter_ms: i64,
    tomorrow_jitter_ms: i64,
) -> SparkPlan {
    // 暂停优先于一切：暂停期间连重试也不做；下次触发落在恢复那天的目标时刻。
    if input.paused_until > now {
        let resume = input.paused_until;
        let jitter = daily_jitter_ms(&local_date_key(resume), input.jitter_minutes);
        return SparkPlan {
            fire_at: crate::schedule::target_today(
                resume,
                input.hh,
                input.mm,
                jitter,
                input.one_off,
            ),
            mode: SparkMode::Tomorrow,
        };
    }
    // 今天跳过：不补跑、不重试，等明天。
    if input.skip_today {
        return SparkPlan {
            fire_at: crate::schedule::target_tomorrow(
                now,
                input.hh,
                input.mm,
                tomorrow_jitter_ms,
                input.one_off,
            ),
            mode: SparkMode::Tomorrow,
        };
    }
    let target =
        crate::schedule::target_today(now, input.hh, input.mm, today_jitter_ms, input.one_off);
    if input.sent_today {
        return SparkPlan {
            fire_at: crate::schedule::target_tomorrow(
                now,
                input.hh,
                input.mm,
                tomorrow_jitter_ms,
                input.one_off,
            ),
            mode: SparkMode::Tomorrow,
        };
    }
    // 过期重试的判据是「今天零点以前」：昨天中午留下的重试不该在今天突然发出去，
    // 但 23:40 失败后约在次日 00:25 的那次重试是有效的——不能拿「日期不同」当过期
    // （2026-11-24 线上就是这条写错，导致 23:40 之后每一拍照跑一次）。
    if input.retry_at > 0.0 && input.retry_at > crate::schedule::day_start_after(now, 0) {
        return SparkPlan {
            fire_at: if input.retry_at > now {
                input.retry_at
            } else {
                now
            },
            mode: SparkMode::Retry,
        };
    }
    if now < target {
        return SparkPlan {
            fire_at: target,
            mode: SparkMode::Scheduled,
        };
    }
    if now <= target + input.catch_up_ms.max(0.0) {
        return SparkPlan {
            fire_at: now,
            mode: SparkMode::Catchup,
        };
    }
    SparkPlan {
        fire_at: crate::schedule::target_tomorrow(
            now,
            input.hh,
            input.mm,
            tomorrow_jitter_ms,
            input.one_off,
        ),
        mode: SparkMode::Tomorrow,
    }
}

fn local_at(ms: f64) -> chrono::DateTime<chrono_tz::Tz> {
    DEFAULT_TZ
        .timestamp_millis_opt(ms as i64)
        .single()
        .unwrap_or_else(|| {
            DEFAULT_TZ
                .timestamp_millis_opt(0)
                .single()
                .expect("epoch 一定可解析")
        })
}

/// 当天的日期键（`2026-12-03`），给抖动和「今天发过没有」用。
#[must_use]
pub fn local_date_key(now: f64) -> String {
    local_at(now).format("%Y-%m-%d").to_string()
}

/// 清洗要发出去的文本：去掉控制字符（保留换行）、统一换行、去首尾空白，
/// 按字符截断到 [`MAX_TEXT_CHARS`]。清洗后为空返回 `None`。
#[must_use]
pub fn sanitize_text(text: &str) -> Option<String> {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\r' => {}
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    let collapsed = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if collapsed.is_empty() {
        return None;
    }
    Some(collapsed.chars().take(MAX_TEXT_CHARS).collect())
}

/// 渲染一条模板。
///
/// 支持 `{name}`（会话名）、`{days}`（火花天数，没有就是 0）、`{date}`
/// （`12月3日`）。不认识的占位符原样保留——静默吞掉会让配置错误看不见。
#[must_use]
pub fn render_template(template: &str, name: &str, days: Option<u32>, now: f64) -> String {
    let local = local_at(now);
    let date = format!("{}月{}日", local.format("%-m"), local.format("%-d"));
    template
        .replace("{name}", name)
        .replace("{days}", &days.unwrap_or(0).to_string())
        .replace("{date}", &date)
        .chars()
        .take(MAX_TEXT_CHARS)
        .collect()
}

/// 从模板池里挑一条：按当天日期 + 序号轮换，同一天多次调用结果稳定。
#[must_use]
pub fn pick_template(templates: &[String], now: f64) -> Option<&str> {
    if templates.is_empty() {
        return None;
    }
    let key = local_date_key(now);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let index = (hash as usize) % templates.len();
    templates.get(index).map(String::as_str)
}

/// 给主人看的摘要：`成功 2 / 跳过 1 / 失败 1（张三：没找到会话）`。
#[must_use]
pub fn summarize(report: &SparkSendReport) -> String {
    let sent = report.sent();
    let skipped = report.skipped();
    let failed = report.failed();
    let mut parts = vec![format!("成功 {sent}")];
    if skipped > 0 {
        parts.push(format!("跳过 {skipped}"));
    }
    if failed > 0 {
        let detail = report
            .results
            .iter()
            .filter(|r| !r.ok && !r.skipped)
            .map(|r| match r.error.as_deref() {
                Some(error) if !error.trim().is_empty() => {
                    format!("{}：{}", r.target, error.trim())
                }
                _ => r.target.clone(),
            })
            .collect::<Vec<_>>()
            .join("；");
        parts.push(format!("失败 {failed}（{detail}）"));
    }
    parts.join(" / ")
}

/// 模板池的合法性检查：去空白、去重复、截断、最多 [`MAX_TARGETS`] 条。
/// 返回 `(清洗后的模板, 被丢弃的原因)`，让配置校验能把问题说出来。
#[must_use]
pub fn normalize_templates(raw: &[String]) -> (Vec<String>, Vec<String>) {
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            dropped.push("空模板".to_string());
            continue;
        }
        if trimmed.chars().count() > MAX_TEMPLATE_CHARS {
            dropped.push(format!(
                "模板超过 {MAX_TEMPLATE_CHARS} 字：{}…",
                trimmed.chars().take(20).collect::<String>()
            ));
            continue;
        }
        if kept.iter().any(|existing: &String| existing == trimmed) {
            continue;
        }
        kept.push(trimmed.to_string());
    }
    (kept, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-03 21:00 Asia/Shanghai。
    fn at(hour: u32, minute: u32) -> f64 {
        DEFAULT_TZ
            .with_ymd_and_hms(2026, 12, 3, hour, minute, 0)
            .single()
            .expect("合法本地时间")
            .timestamp_millis() as f64
    }

    const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
    const CATCH_UP: f64 = DEFAULT_CATCHUP_MINUTES as f64 * 60_000.0;

    fn renewal(
        hh: u32,
        mm: u32,
        jitter: u32,
        sent: bool,
        retry: f64,
        one_off: f64,
    ) -> DailyRenewal {
        DailyRenewal {
            hh,
            mm,
            jitter_minutes: jitter,
            catch_up_ms: CATCH_UP,
            sent_today: sent,
            retry_at: retry,
            one_off,
            skip_today: false,
            paused_until: 0.0,
        }
    }

    #[test]
    fn parses_hhmm_and_falls_back_to_22() {
        assert_eq!(parse_hhmm("22:00"), (22, 0, "22:00".to_string()));
        assert_eq!(parse_hhmm(" 7:05 "), (7, 5, "07:05".to_string()));
        assert_eq!(parse_hhmm("24:00"), (22, 0, "22:00".to_string()));
        assert_eq!(parse_hhmm("22:60"), (22, 0, "22:00".to_string()));
        assert_eq!(parse_hhmm("晚上"), (22, 0, "22:00".to_string()));
        assert_eq!(parse_hhmm("22:00:30"), (22, 0, "22:00".to_string()));
    }

    #[test]
    fn jitter_is_stable_within_a_day_and_zero_when_disabled() {
        let a = daily_jitter_ms("2026-12-03", 60);
        let b = daily_jitter_ms("2026-12-03", 60);
        assert_eq!(a, b, "同一天两次调用必须得到同一个抖动");
        assert!((0..60 * 60_000).contains(&a));
        assert_eq!(daily_jitter_ms("2026-12-03", 0), 0);
        // 跨天应当（大概率）不同。只断言范围，避免依赖具体哈希。
        let c = daily_jitter_ms("2026-12-04", 60);
        assert!((0..60 * 60_000).contains(&c));
    }

    #[test]
    fn before_the_hour_it_waits_for_the_target() {
        let plan = plan_daily_renewal(at(21, 0), 22, 0, 0, CATCH_UP, false, 0.0);
        assert_eq!(plan.mode, SparkMode::Scheduled);
        assert!(!plan.is_due(at(21, 0)));
        assert!(plan.is_due(at(22, 0)));
    }

    #[test]
    fn just_after_the_hour_it_catches_up_once() {
        let now = at(22, 10);
        let plan = plan_daily_renewal(now, 22, 0, 0, CATCH_UP, false, 0.0);
        assert_eq!(plan.mode, SparkMode::Catchup);
        assert!(plan.is_due(now), "补跑窗口内必须立刻可跑");
    }

    #[test]
    fn after_the_catch_up_window_it_waits_for_tomorrow() {
        // 补跑窗口按配置（这里 30 分钟）算；23:00 已经错过 22:30，只能等明天。
        let now = at(23, 0);
        let plan = plan_daily_renewal(now, 22, 0, 0, 30.0 * 60_000.0, false, 0.0);
        assert_eq!(plan.mode, SparkMode::Tomorrow);
        assert!(!plan.is_due(now));
        assert!((plan.fire_at - (at(22, 0) + DAY_MS)).abs() < 1_000.0);
    }

    #[test]
    fn after_midnight_the_next_target_is_tonight_not_last_night() {
        // 00:30 属于第二天：今晚 22:00 才是下一个目标，不能拿昨天的窗口补发。
        let now = at(22, 0) + 2.5 * 60.0 * 60_000.0;
        let plan = plan_daily_renewal(now, 22, 0, 0, CATCH_UP, false, 0.0);
        assert_eq!(plan.mode, SparkMode::Scheduled);
        assert!(!plan.is_due(now));
        assert!((plan.fire_at - (at(22, 0) + DAY_MS)).abs() < 1_000.0);
    }

    #[test]
    fn sent_today_means_tomorrow_even_inside_the_catch_up_window() {
        let now = at(22, 30);
        let plan = plan_daily_renewal(now, 22, 0, 0, CATCH_UP, true, 0.0);
        assert_eq!(plan.mode, SparkMode::Tomorrow);
        assert!(!plan.is_due(now), "今天发过就不许再发");
    }

    #[test]
    fn a_one_off_only_moves_the_run_on_its_own_day() {
        let now = at(14, 0);
        let tomorrow_morning = at(9, 0) + DAY_MS;

        // 今天还没跑：今天的 22:00 照旧，一次性是明天的事。
        let plan =
            plan_daily_renewal_minutes(now, &renewal(22, 0, 0, false, 0.0, tomorrow_morning));
        assert_eq!(plan.mode, SparkMode::Scheduled);
        assert!((plan.fire_at - at(22, 0)).abs() < 1_000.0, "{plan:?}");

        // 今天跑过之后：下一次是明天 09:00，而不是明天 22:00。
        let plan = plan_daily_renewal_minutes(now, &renewal(22, 0, 0, true, 0.0, tomorrow_morning));
        assert_eq!(plan.mode, SparkMode::Tomorrow);
        assert!(
            (plan.fire_at - tomorrow_morning).abs() < 1_000.0,
            "{plan:?}"
        );

        // 到了那一天：09:00 就是目标，且不叠抖动。
        let morning = tomorrow_morning - 60.0 * 60_000.0;
        let plan =
            plan_daily_renewal_minutes(morning, &renewal(22, 0, 120, false, 0.0, tomorrow_morning));
        assert_eq!(plan.mode, SparkMode::Scheduled);
        assert!(
            (plan.fire_at - tomorrow_morning).abs() < 1_000.0,
            "{plan:?}"
        );

        // 到了那天的窗口内还没跑：立刻补跑，而不是等 22:00。
        let late = tomorrow_morning + 10.0 * 60_000.0;
        let plan =
            plan_daily_renewal_minutes(late, &renewal(22, 0, 0, false, 0.0, tomorrow_morning));
        assert_eq!(plan.mode, SparkMode::Catchup, "{plan:?}");
    }

    #[test]
    fn skipping_today_waits_for_tomorrow_instead_of_catching_up() {
        let before = at(21, 0);
        let plan = plan_daily_renewal_minutes(
            before,
            &DailyRenewal {
                skip_today: true,
                ..renewal(22, 0, 0, false, 0.0, 0.0)
            },
        );
        assert_eq!(plan.mode, SparkMode::Tomorrow);
        assert!(
            (plan.fire_at - (at(22, 0) + DAY_MS)).abs() < 1_000.0,
            "跳过今天之后的下一次是明天 22:00：{plan:?}"
        );

        // 已经过了 22:00、还在补跑窗口里，也不能补：今天就是不发。
        let in_window = at(22, 30);
        let plan = plan_daily_renewal_minutes(
            in_window,
            &DailyRenewal {
                skip_today: true,
                ..renewal(22, 0, 0, false, 0.0, 0.0)
            },
        );
        assert_eq!(plan.mode, SparkMode::Tomorrow);
        assert!(!plan.is_due(in_window), "跳过之后补跑窗口也不该触发");
    }

    #[test]
    fn a_pause_hides_the_task_until_it_expires() {
        let now = at(21, 0);
        let resume = at(22, 0) + 2.0 * DAY_MS;
        let input = DailyRenewal {
            paused_until: resume,
            ..renewal(22, 0, 0, false, 0.0, 0.0)
        };
        let plan = plan_daily_renewal_minutes(now, &input);
        assert_eq!(plan.mode, SparkMode::Tomorrow, "暂停期间不跑");
        assert!(!plan.is_due(now));
        assert_eq!(
            crate::schedule::local_date_key(plan.fire_at),
            crate::schedule::local_date_key(resume),
            "下次触发要落在恢复那一天：{plan:?}"
        );

        // 恢复时刻正好是当天的目标时刻：到点就跑（Catchup 立即触发）。
        let plan = plan_daily_renewal_minutes(resume, &input);
        assert_eq!(plan.mode, SparkMode::Catchup, "{plan:?}");
        assert!((plan.fire_at - resume).abs() < 1_000.0);
    }

    #[test]
    fn a_retry_from_an_earlier_day_is_ignored() {
        let now = at(10, 0);
        let yesterday_retry = at(23, 0) - DAY_MS;
        let plan = plan_daily_renewal_minutes(now, &renewal(22, 0, 0, false, yesterday_retry, 0.0));
        assert_eq!(
            plan.mode,
            SparkMode::Scheduled,
            "昨天的重试不该在今天零点/上午突然发出去：{plan:?}"
        );
        assert!((plan.fire_at - at(22, 0)).abs() < 1_000.0);
    }

    #[test]
    fn a_retry_fires_at_its_own_time_not_the_daily_target() {
        let now = at(22, 30);
        let retry_at = at(23, 0);
        let plan = plan_daily_renewal(now, 22, 0, 0, CATCH_UP, false, retry_at);
        assert_eq!(plan.mode, SparkMode::Retry);
        assert!(!plan.is_due(now), "还没到重试时刻");
        assert!(plan.is_due(retry_at));
    }

    #[test]
    fn jitter_only_delays_never_advances() {
        let now = at(21, 59);
        let plan = plan_daily_renewal(now, 22, 0, 30 * 60_000, CATCH_UP, false, 0.0);
        assert_eq!(plan.mode, SparkMode::Scheduled);
        assert!(
            plan.fire_at >= at(22, 0),
            "抖动只能往后，提前发会把日期概念弄错"
        );
    }

    #[test]
    fn a_retry_after_midnight_is_honored_instead_of_catch_up_looping() {
        // 23:40 失败、45 分钟后重试落在次日 00:25。2026-11-24 线上把它当成
        // 「不是今天的重试」忽略掉，于是落回补跑窗口，每 60 秒发一次。
        let now = at(23, 40);
        let retry_at = now + 45.0 * 60_000.0;
        let plan = plan_daily_renewal_minutes(now, &renewal(22, 0, 0, false, retry_at, 0.0));
        assert_eq!(plan.mode, SparkMode::Retry, "{plan:?}");
        assert!(!plan.is_due(now), "还没到重试时刻");
        assert!(plan.is_due(retry_at), "到点要能跑");

        let plan = plan_daily_renewal_minutes(now, &renewal(22, 0, 0, false, 0.0, 0.0));
        assert_eq!(plan.mode, SparkMode::Catchup, "没排重试时才走补跑");
    }

    #[test]
    fn config_errors_are_terminal_and_a_retry_failure_stops_for_the_day() {
        let now = at(22, 30);
        let retry_ms = 45.0 * 60_000.0;
        assert_eq!(
            after_failure(RoundFailure::NothingToSend, false, now, retry_ms, 0.0),
            AfterFailure::Done {
                date: local_date_key(now)
            },
            "名单为空重试也不会变好，报一次就够"
        );
        assert_eq!(
            after_failure(RoundFailure::LoginExpired, false, now, retry_ms, 0.0),
            AfterFailure::Done {
                date: local_date_key(now)
            }
        );
        assert_eq!(
            after_failure(RoundFailure::Transient, false, now, retry_ms, 0.0),
            AfterFailure::RetryAt(now + retry_ms),
            "第一次暂时性失败才排补跑"
        );
        assert_eq!(
            after_failure(RoundFailure::Transient, true, now, retry_ms, now),
            AfterFailure::Done {
                date: local_date_key(now)
            },
            "补跑也失败就收工，不能每 45 分钟一直发"
        );
    }

    #[test]
    fn a_retry_that_crossed_midnight_does_not_eat_the_next_day() {
        // 23:40 失败、00:25 补跑也失败：只记 11-24 跑过，11-25 的 22:00 照常。
        let failed_at = at(23, 40);
        let retry_at = failed_at + 45.0 * 60_000.0;
        let after = after_failure(
            RoundFailure::Transient,
            true,
            retry_at,
            45.0 * 60_000.0,
            retry_at,
        );
        assert_eq!(
            after,
            AfterFailure::Done {
                date: local_date_key(failed_at)
            },
            "补跑跨零点时，不能把第二天记成已跑过"
        );
        assert_ne!(local_date_key(failed_at), local_date_key(retry_at));
    }

    #[test]
    fn sanitize_keeps_newlines_and_drops_control_characters() {
        assert_eq!(
            sanitize_text("  早\r\n今天也续上\x07  ").as_deref(),
            Some("早\n今天也续上")
        );
        assert_eq!(sanitize_text("   "), None);
        assert_eq!(sanitize_text("\u{0}\u{1}"), None);
    }

    #[test]
    fn sanitize_truncates_by_characters() {
        let long = "字".repeat(MAX_TEXT_CHARS + 20);
        let out = sanitize_text(&long).expect("非空");
        assert_eq!(out.chars().count(), MAX_TEXT_CHARS);
    }

    #[test]
    fn render_substitutes_known_placeholders_and_keeps_unknown_ones() {
        let text = render_template(
            "{name}，火花 {days} 天啦（{date}）{unknown}",
            "小明",
            Some(58),
            at(22, 0),
        );
        assert_eq!(text, "小明，火花 58 天啦（12月3日）{unknown}");
        let zero = render_template("{days}", "小明", None, at(22, 0));
        assert_eq!(zero, "0");
    }

    #[test]
    fn pick_template_is_stable_within_a_day() {
        let pool = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let first = pick_template(&pool, at(9, 0)).expect("非空池");
        let second = pick_template(&pool, at(23, 0)).expect("非空池");
        assert_eq!(first, second, "同一天不能换模板");
        assert!(pick_template(&[], at(9, 0)).is_none());
    }

    #[test]
    fn pending_login_poll_only_runs_for_a_live_unclaimed_session() {
        let now = at(12, 0);
        assert_eq!(
            pending_login_poll_seconds("", now + 60_000.0, false, now),
            None,
            "没有待认领的会话"
        );
        assert_eq!(
            pending_login_poll_seconds("s1", now, false, now),
            None,
            "过期的会话不再轮询"
        );
        assert_eq!(
            pending_login_poll_seconds("s1", now + 60_000.0, true, now),
            None,
            "已经在轮询，别起第二个"
        );
        assert_eq!(
            pending_login_poll_seconds("s1", now + 60_000.0, false, now),
            Some(60),
            "剩下的秒数就是轮询窗口"
        );
    }

    #[test]
    fn after_restart_clears_transient_flags_only() {
        let runtime = SparkRuntime {
            sent_date: "2026-12-03".into(),
            retry_at: at(22, 45),
            running: true,
            login_offered_at: at(22, 10),
            login_polling: true,
            last_result: Some(SparkLastResult {
                at: at(22, 1),
                at_text: "12-03 22:01".into(),
                ok: false,
                summary: "失败 1".into(),
            }),
            ..Default::default()
        };
        let restored = runtime.after_restart();
        assert!(!restored.running, "重启后不能认为任务还在跑");
        assert!(!restored.login_polling, "重启后不能认为还在等扫码");
        assert_eq!(restored.sent_date, "2026-12-03");
        assert_eq!(restored.retry_at, at(22, 45));
        assert_eq!(restored.login_offered_at, at(22, 10));
        assert_eq!(
            restored
                .last_result
                .as_ref()
                .map(|item| item.summary.as_str()),
            Some("失败 1"),
            "上次结果要留着，她才能回答「昨天怎么失败了」"
        );
    }

    #[test]
    fn status_view_reports_shared_runtime() {
        let status = SparkStatus {
            logged_in: false,
            browser: Some("chromium".into()),
            targets: vec![SparkTargetState {
                target: "小明".into(),
                found: true,
                spark_days: Some(58),
                state: Some("今天已互动".into()),
            }],
        };
        let runtime = SparkRuntime {
            sent_date: local_date_key(at(12, 0)),
            retry_at: 0.0,
            running: false,
            login_offered_at: at(12, 0),
            login_polling: true,
            last_result: Some(SparkLastResult {
                at: at(12, 0),
                at_text: local_stamp(at(12, 0)),
                ok: true,
                summary: "成功 1".into(),
            }),
            ..Default::default()
        };
        let view = status_view(&status, &runtime, Some("22:00"), at(12, 0));
        assert_eq!(view["logged_in"], false);
        assert_eq!(view["send_hhmm"], "22:00");
        assert_eq!(view["targets"][0]["spark_days"], 58);
        assert_eq!(view["runtime"]["sent_today"], true);
        assert_eq!(view["runtime"]["login_polling"], true);
        assert_eq!(view["runtime"]["last_result"]["ok"], true);
        assert_eq!(view["runtime"]["last_result"]["summary"], "成功 1");
    }

    #[test]
    fn status_view_does_not_claim_today_after_a_day_rolls_over() {
        let status = SparkStatus::default();
        let runtime = SparkRuntime {
            sent_date: local_date_key(at(12, 0) - DAY_MS),
            ..Default::default()
        };
        let view = status_view(&status, &runtime, None, at(12, 0));
        assert_eq!(view["runtime"]["sent_today"], false, "昨天的日期不算今天");
        assert_eq!(view["send_hhmm"], "", "没配时间时不编一个");
    }

    #[test]
    fn summarize_counts_sent_skipped_and_failed() {
        let report = SparkSendReport {
            text: Some("早".into()),
            results: vec![
                SparkTargetResult {
                    target: "A".into(),
                    ok: true,
                    ..Default::default()
                },
                SparkTargetResult {
                    target: "B".into(),
                    skipped: true,
                    ..Default::default()
                },
                SparkTargetResult {
                    target: "C".into(),
                    error: Some("没找到会话".into()),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(report.sent(), 1);
        assert_eq!(report.skipped(), 1);
        assert_eq!(report.failed(), 1);
        assert_eq!(
            summarize(&report),
            "成功 1 / 跳过 1 / 失败 1（C：没找到会话）"
        );
    }

    #[test]
    fn normalize_templates_drops_blanks_and_duplicates() {
        let raw = vec![
            "  ".to_string(),
            "早".to_string(),
            "早".to_string(),
            "晚安".to_string(),
        ];
        let (kept, dropped) = normalize_templates(&raw);
        assert_eq!(kept, vec!["早".to_string(), "晚安".to_string()]);
        assert_eq!(dropped.len(), 1);
    }
}
