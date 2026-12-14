// SPDX-License-Identifier: GPL-3.0-only
//! 她自己的安排（`plans` / `surf_plans`）。
//!
//! 一条安排回答三个问题：**她打算在什么时候做什么、怎么算做完、做完没有**。
//! 早安 / 续火花这类固定动作仍由 [`crate::schedule`] 与各自的计划器负责；
//! 这张表承接「额外冒出来的一件事」，两者共用 `background_once` 的 60s 唤醒通道。
//!
//! 2026-11-25 与主人确认的三条口径：
//! - 她能自己新建安排，不必主人先开口；
//! - 全权自主：没有人工审批，只受每日预算与安静时段（[`Limits`]）限制；
//! - 普通任务用命令验证。自主探索和游戏只认本轮指定工具的成功回执，不执行命令。
//!
//! 状态机：
//! ```text
//! planned --到点--> running --plans done--> verifying --验证通过--> done
//!    ^                  |--plans fail--> failed
//!    |                  `--回合结束没有回执--> planned（attempts+1，10 分钟后重试）
//!    `-- attempts >= 3 --> blocked
//! ```

use chrono::{TimeZone, Timelike};
use chrono_tz::Tz;

use crate::js::Val;
use crate::schedule;
use crate::token_guard::DEFAULT_TZ;

/// 验证命令要跑在她的 Ubuntu 上（workshopd）；把入口从这里转出去，
/// `workshop_chat` 本身仍留在 crate 内部。
pub use crate::workshop_chat::{VerifyResult, run_verify};

/// 工具名。
pub const PLAN_TOOL: &str = "plans";

/// 到点叫她去做一件事（必须有可执行判据）。
pub const KIND_TASK: &str = "task";
/// 到点直接把一句话发出去（提醒）。不叫醒模型，也不需要判据。
pub const KIND_REMINDER: &str = "reminder";
/// 宿主投递进来的通知（工坊任务完成）：到点叫醒她，不需要判据。
pub const KIND_WATCH: &str = "watch";
/// 每天固定跑的后台动作（早安 / 抖音续火花）：只存它们的时刻覆盖与名单，
/// 执行仍由各自的计划器负责。这张表是它们的**唯一持久化位置**。
pub const KIND_ROUTINE: &str = "routine";
/// 自查窗口：到点叫醒她，让她自己决定要不要给自己排点新事。
/// 不是待办，也没有判据——看过就算完，每天按时滚到下一次。
pub const KIND_CHECKIN: &str = "checkin";
/// 一天里的自查时刻（本地时间）。别太密，留出「想」的时间。
pub const CHECKIN_SLOTS: [&str; 3] = ["10:30", "15:30", "20:30"];
/// 每天最多允许她新排几条自己的任务（自查与对话里的 `plans add` 都算）。
pub const MAX_SELF_PLANS_PER_DAY: u32 = 2;

pub const STATUS_PLANNED: &str = "planned";
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_VERIFYING: &str = "verifying";
pub const STATUS_DONE: &str = "done";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_BLOCKED: &str = "blocked";
pub const STATUS_CANCELLED: &str = "cancelled";
pub const STATUS_PAUSED: &str = "paused";

pub const REPEAT_NONE: &str = "none";
pub const REPEAT_DAILY: &str = "daily";

/// 连续这么多次没回执 / 验证不过，就进 `blocked`。
pub const MAX_ATTEMPTS: u32 = 3;
/// 没做成之后隔多久重试。
pub const RETRY_GAP_MS: f64 = 10.0 * 60_000.0;
/// 同时挂着的安排上限：挡住模型一次生成几十条。
pub const MAX_ACTIVE: usize = 50;
pub const MAX_TITLE_CHARS: usize = 80;
pub const MAX_GOAL_CHARS: usize = 2_000;
pub const MAX_VERIFY_CHARS: usize = 500;
pub const MAX_DONE_WHEN_CHARS: usize = 300;
/// 最多排到一年后；再远就是「想」而不是「安排」了。
const MAX_HORIZON_MS: f64 = 400.0 * 24.0 * 60.0 * 60_000.0;
const DAY_MS: f64 = 24.0 * 60.0 * 60_000.0;

/// 每日预算与安静时段。上限内不打扰主人，超了就等到下一天。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// 她自己排的事每天最多叫醒几次（按「今天开始跑过的计划」计）。
    pub max_self_runs_per_day: u32,
    /// 安静时段的起止（本地时间的分钟数）。安静时段内不启动她自己排的新回合；
    /// 主人安排的事不受影响。
    pub quiet_start_min: i64,
    pub quiet_end_min: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_self_runs_per_day: 20,
            quiet_start_min: 60,   // 01:00
            quiet_end_min: 7 * 60, // 07:00
        }
    }
}

impl Limits {
    /// 从 `[plans]` 配置里的 `HH:MM` 构造；任何一项不合法就退回默认值，
    /// 不让一个手误把整条调度关掉。
    pub fn from_config(max_self_runs_per_day: u32, quiet_start: &str, quiet_end: &str) -> Self {
        let default = Self::default();
        let start = schedule::parse_hhmm_strict(quiet_start)
            .map(|hhmm| minute_of_hhmm(&hhmm))
            .unwrap_or(default.quiet_start_min);
        let end = schedule::parse_hhmm_strict(quiet_end)
            .map(|hhmm| minute_of_hhmm(&hhmm))
            .unwrap_or(default.quiet_end_min);
        Self {
            max_self_runs_per_day: if max_self_runs_per_day == 0 {
                default.max_self_runs_per_day
            } else {
                max_self_runs_per_day
            },
            quiet_start_min: start,
            quiet_end_min: end,
        }
    }
}

fn minute_of_hhmm(hhmm: &str) -> i64 {
    let (hh, mm) = schedule::hhmm_parts(hhmm);
    i64::from(hh) * 60 + i64::from(mm)
}

/// 本地时区的时刻。`ms` 只来自本进程的时钟与数据库，越界时回落到纪元。
pub fn local(ms: f64) -> chrono::DateTime<Tz> {
    let utc = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC);
    utc.with_timezone(&DEFAULT_TZ)
}

/// 本地时间的当天 0 点（毫秒）。
pub fn local_day_start(now: f64) -> f64 {
    let dt = local(now);
    let secs =
        f64::from(dt.hour()) * 3_600.0 + f64::from(dt.minute()) * 60.0 + f64::from(dt.second());
    now - secs * 1_000.0 - f64::from(dt.timestamp_subsec_millis())
}

fn local_minute_of_day(now: f64) -> i64 {
    let dt = local(now);
    i64::from(dt.hour()) * 60 + i64::from(dt.minute())
}

fn in_quiet_hours(now: f64, limits: &Limits) -> bool {
    let (start, end) = (limits.quiet_start_min, limits.quiet_end_min);
    if start == end {
        return false;
    }
    let minute = local_minute_of_day(now);
    if start < end {
        minute >= start && minute < end
    } else {
        minute >= start || minute < end
    }
}

/// `HH:MM` 在 `now` 之后的下一次本地时刻。
pub fn next_daily_at(now: f64, hhmm: &str) -> Option<f64> {
    let (hh, mm) = schedule::hhmm_parts(hhmm);
    let day = local(now).date_naive();
    let at = DEFAULT_TZ
        .from_local_datetime(&day.and_hms_opt(hh, mm, 0)?)
        .single()?
        .timestamp_millis() as f64;
    if at > now {
        Some(at)
    } else {
        Some(at + DAY_MS)
    }
}

fn required_text(args: &Val, name: &str, max_chars: usize) -> Result<String, String> {
    let value = args.get(name).to_string_or_empty();
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(format!("{name} 不能为空"));
    }
    if value.chars().count() > max_chars {
        return Err(format!("{name} 太长了（最多 {max_chars} 字）"));
    }
    Ok(value)
}

fn optional_text(args: &Val, name: &str, max_chars: usize) -> Result<String, String> {
    let value = args.get(name).to_string_or_empty();
    let value = value.trim().to_string();
    if value.chars().count() > max_chars {
        return Err(format!("{name} 太长了（最多 {max_chars} 字）"));
    }
    Ok(value)
}

fn parse_due_text(text: &str, now: f64) -> Result<f64, String> {
    if let Some((date, hhmm)) = text.split_once(' ') {
        return schedule::once_at(now, date.trim(), hhmm.trim());
    }
    let Some(hhmm) = schedule::parse_hhmm_strict(text) else {
        return Err(format!(
            "时间「{text}」看不懂：写成 \"YYYY-MM-DD HH:MM\" 或 \"HH:MM\"（如 18:30）"
        ));
    };
    next_daily_at(now, &hhmm).ok_or_else(|| "算不出这个时刻".to_string())
}

/// 解析 `dueAtMs` / `dueInMinutes` / `dueAt`。改期时也用它。
pub fn parse_due(args: &Val, now: f64) -> Result<f64, String> {
    let due = if args.has("dueAtMs") && args.get("dueAtMs").to_number().is_finite() {
        args.get("dueAtMs").to_number()
    } else if args.has("dueInMinutes") && args.get("dueInMinutes").to_number().is_finite() {
        now + args.get("dueInMinutes").to_number() * 60_000.0
    } else if !args.get("dueAt").to_string_or_empty().trim().is_empty() {
        parse_due_text(args.get("dueAt").to_string_or_empty().trim(), now)?
    } else {
        return Err(
            "要给一个时间：dueAt（\"2026-11-25 18:00\" 或 \"18:00\"）或 dueInMinutes".into(),
        );
    };
    if !due.is_finite() || due <= now + 30_000.0 {
        return Err("时间必须比现在晚（至少 1 分钟后）".into());
    }
    if due - now > MAX_HORIZON_MS {
        return Err("排得太远了，最多一年内".into());
    }
    Ok(due)
}

/// 从工具参数构造一行新安排。`key` 是调用者所在会话（由工具层校验必须是主人私聊）。
pub fn build_row(args: &Val, key: &str, now: f64) -> Result<Val, String> {
    let kind = match args.get("kind").to_string_or_empty().trim() {
        "" | KIND_TASK => KIND_TASK,
        KIND_REMINDER => KIND_REMINDER,
        other => return Err(format!("kind 只能是 task 或 reminder，收到「{other}」")),
    };
    let goal = required_text(args, "goal", MAX_GOAL_CHARS)?;
    let title = if kind == KIND_REMINDER && args.get("title").to_string_or_empty().trim().is_empty()
    {
        format!("提醒：{}", goal.chars().take(40).collect::<String>())
    } else {
        required_text(args, "title", MAX_TITLE_CHARS)?
    };
    let done_when = optional_text(args, "doneWhen", MAX_DONE_WHEN_CHARS)?;
    let verify = if kind == KIND_TASK {
        required_text(args, "verify", MAX_VERIFY_CHARS)?
    } else {
        let verify = optional_text(args, "verify", MAX_VERIFY_CHARS)?;
        if !verify.is_empty() {
            return Err("提醒不需要 verify：到点把这句话发出去就是全部".into());
        }
        verify
    };
    let due = parse_due(args, now)?;
    let repeat = match args.get("repeatKind").to_string_or_empty().trim() {
        "" | REPEAT_NONE => REPEAT_NONE,
        REPEAT_DAILY => REPEAT_DAILY,
        other => return Err(format!("repeatKind 只能是 none 或 daily，收到「{other}」")),
    };
    let repeat_hhmm = if repeat == REPEAT_DAILY {
        local(due).format("%H:%M").to_string()
    } else {
        String::new()
    };
    let id = format!("plan-{}", uuid::Uuid::new_v4().simple());
    Ok(Val::obj()
        .with("id", id)
        .with("key", key)
        .with("source", "self")
        .with("kind", kind)
        .with("title", title)
        .with("goal", goal)
        .with("doneWhen", done_when)
        .with("verify", verify)
        .with("dueAt", due)
        .with("repeatKind", repeat)
        .with("repeatHhmm", repeat_hhmm)
        .with("status", STATUS_PLANNED)
        .with("attempts", 0.0)
        .with("lastError", "")
        .with("lastResult", "")
        .with("createdAt", now)
        .with("updatedAt", now)
        .with("startedAt", 0.0)
        .with("finishedAt", 0.0))
}

/// 一条提醒（`qq_set_reminder` 用它写进同一张表）。
pub fn build_reminder(key: &str, message: &str, due: f64, now: f64) -> Result<Val, String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("提醒内容不能为空".into());
    }
    if message.chars().count() > MAX_GOAL_CHARS {
        return Err(format!("提醒内容太长了（最多 {MAX_GOAL_CHARS} 字）"));
    }
    if !due.is_finite() || due <= now {
        return Err("提醒时间已过".into());
    }
    let head: String = message.chars().take(40).collect();
    let id = format!("plan-{}", uuid::Uuid::new_v4().simple());
    Ok(Val::obj()
        .with("id", id)
        .with("key", key)
        .with("source", "self")
        .with("kind", KIND_REMINDER)
        .with("title", format!("提醒：{head}"))
        .with("goal", message)
        .with("doneWhen", "")
        .with("verify", "")
        .with("dueAt", due)
        .with("repeatKind", REPEAT_NONE)
        .with("repeatHhmm", "")
        .with("status", STATUS_PLANNED)
        .with("attempts", 0.0)
        .with("lastError", "")
        .with("lastResult", "")
        .with("createdAt", now)
        .with("updatedAt", now)
        .with("startedAt", 0.0)
        .with("finishedAt", 0.0))
}

pub fn is_reminder(plan: &Val) -> bool {
    plan.get("kind").as_str() == Some(KIND_REMINDER)
}

/// 宿主投递的通知（工坊任务完成）。`source=system`：不受预算与安静时段限制。
pub fn build_watch(key: &str, job_id: &str, kind: &str, state: &str, now: f64) -> Val {
    let title = format!("工坊任务 {job_id} 已{state}");
    let goal = format!(
        "你交接的 {kind} 任务 {job_id} 已经 {state}。结果用 workshop_job 看；\
         要审阅代码用 workshop_diff。要不要告诉主人、什么时候告诉、说多少，由你决定；\
         不要发空消息，也不要重复启动这个任务。"
    );
    let id = format!("plan-{}", uuid::Uuid::new_v4().simple());
    Val::obj()
        .with("id", id)
        .with("key", key)
        .with("source", "system")
        .with("kind", KIND_WATCH)
        .with("title", title)
        .with("goal", goal)
        .with("doneWhen", "")
        .with("verify", "")
        .with("dueAt", now)
        .with("repeatKind", REPEAT_NONE)
        .with("repeatHhmm", "")
        .with("status", STATUS_PLANNED)
        .with("attempts", 0.0)
        .with("lastError", "")
        .with("lastResult", "")
        .with("createdAt", now)
        .with("updatedAt", now)
        .with("startedAt", 0.0)
        .with("finishedAt", 0.0)
}

pub fn is_watch(plan: &Val) -> bool {
    plan.get("kind").as_str() == Some(KIND_WATCH)
}

pub fn is_routine(plan: &Val) -> bool {
    plan.get("kind").as_str() == Some(KIND_ROUTINE)
}

pub fn is_checkin(plan: &Val) -> bool {
    plan.get("kind").as_str() == Some(KIND_CHECKIN)
}

/// 不能拿 source=self 判断权限：主人交代的普通任务也用这个来源。
pub fn is_autonomous(plan: &Val) -> bool {
    is_checkin(plan) || plan.get("payload").get("autonomous").is_true()
}

/// 即使旧快照的数据不完整或状态不一致，自主活动也不能进入命令执行通道。
pub fn verification_command(plan: &Val) -> Option<&str> {
    if is_autonomous(plan) || status_of(plan) != STATUS_VERIFYING {
        return None;
    }
    plan.get("verify")
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) const ACTIVITY_TOOLS: &[&str] = &[
    crate::search::WEB_SEARCH_TOOL,
    crate::search::WEB_FETCH_TOOL,
    crate::mc::MC_FISH_TOOL,
    crate::mc::MC_PLANT_TOOL,
    crate::mc::MC_MINE_TOOL,
    crate::mc::MC_CRAFT_TOOL,
    crate::mc::MC_PLACE_TOOL,
];

/// 只从宿主识别的自主回合进入。即使传入了其它字段，持久化时也不写入命令。
pub(crate) fn build_activity(args: &Val, key: &str, now: f64) -> Result<Val, String> {
    let mut row = build_row(args, key, now)?;
    let tool = row.get("verify").to_string_or_empty();
    if row.get("kind").as_str() != Some(KIND_TASK)
        || row.get("repeatKind").as_str() != Some(REPEAT_NONE)
        || !ACTIVITY_TOOLS.contains(&tool.as_str())
    {
        return Err(format!(
            "自主活动只允许一次性探索或游戏，verify 选一个工具名：{}",
            ACTIVITY_TOOLS.join("、")
        ));
    }
    row.set("verify", Val::str(""));
    row.set(
        "payload",
        Val::obj()
            .with("autonomous", true)
            .with("activityTool", tool),
    );
    Ok(row)
}

/// 只收当前会话本次运行的指定工具回执。旧一轮的成功不能替新一轮作证。
pub(crate) fn note_activity(
    plans: &mut [Val],
    key: &str,
    run: uuid::Uuid,
    name: &str,
    outcome: &crate::tools::ToolOutcome,
    now: f64,
) -> bool {
    let tool = crate::allowlist::canonical_name(name);
    if !ACTIVITY_TOOLS.contains(&tool) || !crate::experiences::confirmed(tool, outcome) {
        return false;
    }
    let Some(plan) = plans.iter_mut().find(|p| {
        p.get("key").as_str() == Some(key)
            && is_autonomous(p)
            && !is_checkin(p)
            && can_submit_receipt(p, run)
            && p.get("payload").get("activityTool").as_str() == Some(tool)
    }) else {
        return false;
    };
    let payload = payload_object(plan).with("activityAt", now);
    plan.set("payload", payload);
    true
}

/// 三条每日自查行（`checkin-1030` / `checkin-1530` / `checkin-2030`）。
/// 行本身是宿主投的固定骨架，`payload` 不用；醒来的提示词由 [`wake_prompt`] 给。
pub fn checkin_rows(owner_key: &str, now: f64) -> Vec<Val> {
    CHECKIN_SLOTS
        .iter()
        .filter_map(|&slot| {
            let due = next_daily_at(now, slot)?;
            Some(
                Val::obj()
                    .with("id", format!("checkin-{}", slot.replace(':', "")))
                    .with("key", owner_key)
                    .with("source", "system")
                    .with("kind", KIND_CHECKIN)
                    .with("title", "自查：想想要不要给自己找点事")
                    .with(
                        "goal",
                        "先看手上已经排了什么；想给自己排新事就 plans add（必须带真能跑的 verify）；没有就安静结束，不要为了凑数硬排。",
                    )
                    .with("doneWhen", "")
                    .with("verify", "")
                    .with("dueAt", due)
                    .with("repeatKind", REPEAT_DAILY)
                    .with("repeatHhmm", slot)
                    .with("status", STATUS_PLANNED)
                    .with("attempts", 0.0)
                    .with("lastError", "")
                    .with("lastResult", "")
                    .with("createdAt", now)
                    .with("updatedAt", now)
                    .with("startedAt", 0.0)
                    .with("finishedAt", 0.0),
            )
        })
        .collect()
}

/// 补齐缺的自查行（已有行保留原状态：重启不该把「今天已经自查过」重置）。
/// 返回是否有行被新增或改了归属。
pub fn seed_checkins(plans: &mut Vec<Val>, owner_key: &str, now: f64) -> bool {
    if owner_key.is_empty() {
        return false;
    }
    let mut changed = false;
    for row in checkin_rows(owner_key, now) {
        let id = row.get("id").to_string_or_empty();
        match plans
            .iter_mut()
            .find(|plan| plan.get("id").to_string_or_empty() == id)
        {
            Some(existing) => {
                if existing.get("key").as_str() != Some(owner_key) {
                    existing.set("key", Val::str(owner_key));
                    changed = true;
                }
            }
            None => {
                plans.push(row);
                changed = true;
            }
        }
    }
    changed
}

/// 自查回合结束：这一轮没有「做没做完」——看过就算完，每日的滚到下一次。
pub fn settle_checkin(plan: &mut Val, now: f64) {
    plan.set("lastResult", Val::str("自查结束"));
    plan.set("lastError", Val::str(""));
    plan.set("finishedAt", Val::Num(now));
    plan.set("updatedAt", Val::Num(now));
    plan.set("attempts", Val::Num(0.0));
    plan.set("startedAt", Val::Num(0.0));
    if plan.get("repeatKind").as_str() == Some(REPEAT_DAILY)
        && let Some(next) = next_daily_at(now, &plan.get("repeatHhmm").to_string_or_empty())
    {
        plan.set("status", Val::str(STATUS_PLANNED));
        plan.set("dueAt", Val::Num(next));
        return;
    }
    plan.set("status", Val::str(STATUS_DONE));
}

/// 今天已经挂出去的、她自己新排的任务数（每日新排上限用）。
pub fn self_plans_created_today(plans: &[Val], now: f64) -> u32 {
    let day_start = local_day_start(now);
    plans
        .iter()
        .filter(|plan| plan.get("kind").as_str() == Some(KIND_TASK))
        .filter(|plan| plan.get("source").as_str() == Some("self"))
        .filter(|plan| is_active(plan))
        .filter(|plan| plan.get("createdAt").to_number() >= day_start)
        .count() as u32
}

/// 一条 routine 行：`payload.task` 标出是哪件每日动作，`payload.override`
/// 放原 `surf_task_overrides` 的字段（每日时刻/一次性/名单/跳过/暂停）。
pub fn routine_row(
    task: &str,
    title: &str,
    key: &str,
    due_at: f64,
    payload: serde_json::Value,
    now: f64,
) -> Val {
    Val::obj()
        .with("id", format!("routine-{task}"))
        .with("key", key)
        .with("source", "system")
        .with("kind", KIND_ROUTINE)
        .with("title", title)
        .with("goal", "")
        .with("doneWhen", "")
        .with("verify", "")
        .with("dueAt", due_at)
        .with("repeatKind", REPEAT_DAILY)
        .with("repeatHhmm", "")
        .with("status", STATUS_PLANNED)
        .with("attempts", 0.0)
        .with("lastError", "")
        .with("lastResult", "")
        .with("payload", Val::from_json(&payload))
        .with("createdAt", now)
        .with("updatedAt", now)
        .with("startedAt", 0.0)
        .with("finishedAt", 0.0)
}

/// 工坊通知是「告诉过她就够了」：她没回执也按已处理结束，不像 task 那样重试。
pub fn watch_handled(plan: &mut Val, now: f64) {
    plan.set("status", Val::str(STATUS_DONE));
    if plan
        .get("lastResult")
        .to_string_or_empty()
        .trim()
        .is_empty()
    {
        plan.set("lastResult", Val::str("已通知"));
    }
    plan.set("finishedAt", Val::Num(now));
    plan.set("updatedAt", Val::Num(now));
}

/// 下一条到点的提醒。提醒不受每日预算与安静时段限制——那是她自己（或主人）
/// 明确指定的时刻。
pub fn next_reminder(plans: &[Val], now: f64) -> Option<usize> {
    plans
        .iter()
        .enumerate()
        .filter(|(_, plan)| is_reminder(plan) && status_of(plan) == STATUS_PLANNED)
        .filter(|(_, plan)| {
            let due = plan.get("dueAt").to_number();
            due > 0.0 && due <= now
        })
        .min_by(|(_, left), (_, right)| {
            left.get("dueAt")
                .to_number()
                .partial_cmp(&right.get("dueAt").to_number())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(index, _)| index)
}

/// 提醒发出去了：每日重复的滚到下一次，否则结束。
pub fn reminder_delivered(plan: &mut Val, now: f64) {
    plan.set("lastResult", Val::str("已发出"));
    plan.set("lastError", Val::str(""));
    plan.set("finishedAt", Val::Num(now));
    plan.set("updatedAt", Val::Num(now));
    if plan.get("repeatKind").as_str() == Some(REPEAT_DAILY) {
        let hhmm = plan.get("repeatHhmm").to_string_or_empty();
        if let Some(next) = next_daily_at(now, &hhmm) {
            plan.set("status", Val::str(STATUS_PLANNED));
            plan.set("dueAt", Val::Num(next));
            plan.set("attempts", Val::Num(0.0));
            plan.set("startedAt", Val::Num(0.0));
            return;
        }
    }
    plan.set("status", Val::str(STATUS_DONE));
}

/// 提醒发不出去（目标不允许、内容为空、端口永久拒绝）：取消并记原因。
pub fn reminder_cancelled(plan: &mut Val, now: f64, reason: &str) {
    plan.set("status", Val::str(STATUS_CANCELLED));
    plan.set("lastError", Val::str(reason));
    plan.set("finishedAt", Val::Num(now));
    plan.set("updatedAt", Val::Num(now));
}

pub fn status_of(plan: &Val) -> &str {
    plan.get("status").as_str().unwrap_or("")
}

pub fn is_active(plan: &Val) -> bool {
    matches!(
        status_of(plan),
        STATUS_PLANNED | STATUS_RUNNING | STATUS_VERIFYING | STATUS_PAUSED | STATUS_BLOCKED
    )
}

/// 当前挂着的安排条数（给 `qq_plan` 的上限用）。提醒按会话另算（见
/// [`reminder_cap_error`]）：`qq_set_reminder` 在任何会话都能用，算进来的话
/// 一个群设满提醒，主人就没法给自己排事了。
pub fn active_count(plans: &[Val]) -> usize {
    plans
        .iter()
        .filter(|plan| is_active(plan) && !is_reminder(plan))
        .count()
}

/// 每个会话最多同时挂几条提醒。
pub const MAX_ACTIVE_REMINDERS_PER_KEY: usize = 20;

/// 某个会话里还挂着的提醒条数（给 [`MAX_ACTIVE_REMINDERS_PER_KEY`] 用）。
fn active_reminders_for(plans: &[Val], key: &str) -> usize {
    plans
        .iter()
        .filter(|plan| is_active(plan) && is_reminder(plan))
        .filter(|plan| plan.get("key").as_str() == Some(key))
        .count()
}

/// 提醒挂满时的拒绝文案；没满返回 `None`。
pub fn reminder_cap_error(plans: &[Val], key: &str) -> Option<String> {
    (active_reminders_for(plans, key) >= MAX_ACTIVE_REMINDERS_PER_KEY).then(|| {
        format!(
            "这个会话里挂着的提醒已经有 {MAX_ACTIVE_REMINDERS_PER_KEY} 条了，等到点或取消一些再设"
        )
    })
}

/// 今天的预算里已经用掉几次。`startedAt` 只在真正被叫醒时写，所以重试
/// 同一件事不会重复计数（重试仍受次数上限约束，见 [`MAX_ATTEMPTS`]）。
fn self_runs_today(plans: &[Val], now: f64) -> u32 {
    let day_start = local_day_start(now);
    plans
        .iter()
        .filter(|plan| plan.get("source").as_str() == Some("self"))
        .filter(|plan| plan.get("startedAt").to_number() >= day_start)
        .count() as u32
}

/// 下一条该叫醒她的安排。
///
/// 只看 `planned` 且到点的；自己的安排受安静时段与每日预算限制。主人安排的
/// 事（`source != self`）不受这两道闸门限制——那是他当场要的。
pub fn next_task(plans: &[Val], now: f64, limits: &Limits) -> Option<usize> {
    let quiet = in_quiet_hours(now, limits);
    let used = self_runs_today(plans, now);
    plans
        .iter()
        .enumerate()
        .filter(|(_, plan)| status_of(plan) == STATUS_PLANNED)
        // 提醒只发消息、routine 由各自的计划器跑；它们都不能被当成任务唤醒。
        .filter(|(_, plan)| !is_reminder(plan) && !is_routine(plan))
        .filter(|(_, plan)| {
            let due = plan.get("dueAt").to_number();
            due > 0.0 && due <= now
        })
        .filter(|(_, plan)| {
            if plan.get("source").as_str() != Some("self") {
                return true;
            }
            !quiet && used < limits.max_self_runs_per_day
        })
        .min_by(|(_, left), (_, right)| {
            left.get("dueAt")
                .to_number()
                .partial_cmp(&right.get("dueAt").to_number())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(index, _)| index)
}

fn payload_object(plan: &Val) -> Val {
    let payload = plan.get("payload");
    if payload.is_object() {
        payload.clone()
    } else {
        Val::obj()
    }
}

fn block_for_review(plan: &mut Val, now: f64, reason: &str) {
    plan.set("status", Val::str(STATUS_BLOCKED));
    plan.set("updatedAt", Val::Num(now));
    plan.set("lastError", Val::str(reason));
    let payload = payload_object(plan).with("interruptedNotice", true);
    plan.set("payload", payload);
}

/// 启动时没有仍存活的旧驱动。自查滚到下一次，普通任务等待主人核对。
/// 保留可续跑验证的回执。缺执行标识或命令的坏行不能挡住后续验证。
pub(crate) fn recover_interrupted(plans: &mut [Val], now: f64) -> bool {
    let mut changed = false;
    for plan in plans {
        match status_of(plan) {
            STATUS_RUNNING if is_checkin(plan) => settle_checkin(plan, now),
            STATUS_RUNNING => block_for_review(
                plan,
                now,
                "执行期间进程中断，结果待主人核对，已停止自动重试",
            ),
            STATUS_VERIFYING if run_id(plan).is_none() || verification_command(plan).is_none() => {
                block_for_review(plan, now, "验证回执缺少执行标识或验证命令，结果待主人核对")
            }
            _ => continue,
        }
        changed = true;
    }
    changed
}

/// 执行标识由宿主生成，验证期间保留，不从模型参数中读取。
pub fn run_id(plan: &Val) -> Option<uuid::Uuid> {
    plan.get("payload").get("runId").as_str()?.parse().ok()
}

/// 标记这一轮开始跑，重试次数按真正跑过几次算。
pub fn mark_running(plan: &mut Val, now: f64) -> uuid::Uuid {
    let run = uuid::Uuid::new_v4();
    let mut payload = payload_object(plan);
    payload.remove("interruptedNotice");
    payload.remove("activityAt");
    plan.set("payload", payload.with("runId", run.to_string()));
    let attempts = plan.get("attempts").to_number() + 1.0;
    plan.set("status", Val::str(STATUS_RUNNING));
    plan.set("attempts", Val::Num(attempts));
    plan.set("startedAt", Val::Num(now));
    plan.set("updatedAt", Val::Num(now));
    run
}

/// 到点叫醒她时用的提示词。
pub fn wake_prompt(plan: &Val, token: &str) -> String {
    let key = plan.get("key").to_string_or_empty();
    let id = plan.get("id").to_string_or_empty();
    let title = plan.get("title").to_string_or_empty();
    if is_checkin(plan) {
        return format!(
            "【会话】{key}\n【会话令牌】{token}\n\n【自查时间】这个点没人叫你，是你自己留给自己的。\n\
             先 plans list 看已有安排，结合本会话近期经历和兴趣，挑一件不重复、能接着上次做的小事。\n\
             只安排一次只读探索或游戏。用 plans add，verify 填预期工具名（{}），每天最多新排 {MAX_SELF_PLANS_PER_DAY} 条。\n\
             不要设置命令、提醒或公开发布，不把聊天内容交给外部服务。\n\
             排完就结束，不要为了汇报去调 qq_send_message——你给自己排的事不用向他报备；\n\
             没有想做的就直接结束，也不要为了凑数硬排。",
            ACTIVITY_TOOLS.join("、")
        );
    }
    if is_autonomous(plan) {
        let tool = plan.get("payload").get("activityTool").to_string_or_empty();
        let goal = plan.get("goal").to_string_or_empty();
        return format!(
            "【会话】{key}\n【会话令牌】{token}\n【planId】{id}\n\n【自主活动】{title}\n{goal}\n\
             只在原有权限内用 {tool} 完成这一步，工具有实际成果后调 plans done，否则调 plans fail。\
             不发送、发布、执行命令，也不把聊天内容交给外部服务。"
        );
    }
    if is_watch(plan) {
        let goal = plan.get("goal").to_string_or_empty();
        return format!(
            "【会话】{key}\n【会话令牌】{token}\n【planId】{id}\n\n【工坊通知】{title}\n{goal}\n\
             处理完调 plans done（result 写一句你怎么处理的）；不打算处理也调 plans done，别让它挂着。"
        );
    }
    let goal = plan.get("goal").to_string_or_empty();
    let done_when = plan.get("doneWhen").to_string_or_empty();
    let verify = plan.get("verify").to_string_or_empty();
    let attempts = plan.get("attempts").to_number() as i64;
    let last = {
        let error = plan.get("lastError").to_string_or_empty();
        let result = plan.get("lastResult").to_string_or_empty();
        if !error.trim().is_empty() {
            format!("上次卡在：{error}")
        } else if !result.trim().is_empty() {
            format!("上次结果：{result}")
        } else {
            "第一次做".to_string()
        }
    };
    let done_line = if done_when.trim().is_empty() {
        String::new()
    } else {
        format!("怎么算做完：{done_when}\n")
    };
    format!(
        "【会话】{key}\n【会话令牌】{token}\n\n\
         【你自己的安排】{title}\n【planId】{id}\n\
         到点了。这是你自己排的事，不是主人的命令：能做就做，做不了就说清卡在哪，别硬撑。\n\
         要做什么：{goal}\n\
         {done_line}\
         验证命令：{verify}\n\
         （验证跑不过就是没做完，会被打回重试；连续 {MAX_ATTEMPTS} 次进 blocked。）\n\
         这是第 {attempts} 次做；{last}\n\
         现在去做：该调工具就调，别只想着做。做完调 plans done（result 写一句结果）；\
         真做不成调 plans fail（error 写清卡在哪）。不要假装做完。"
    )
}

/// 回合结束后的落账结果，调用方据此决定要不要落库 / 提醒。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Retry,
    Blocked,
    Failed,
}

/// 回合结束了但状态还是 `running`：她没有回执。按「没做完」重试，连续
/// `MAX_ATTEMPTS` 次进 `blocked`。
pub fn settle_unfinished(plan: &mut Val, now: f64) -> Outcome {
    // 游戏操作已经发生时，即使模型忘了收尾也不能重复执行。
    if is_autonomous(plan) && finish_activity(plan, now) {
        return Outcome::Done;
    }
    let attempts = plan.get("attempts").to_number();
    plan.set(
        "lastError",
        Val::str("回合结束了但没有回执（没调 plans done / plans fail）"),
    );
    plan.set("updatedAt", Val::Num(now));
    if attempts >= f64::from(MAX_ATTEMPTS) {
        plan.set("status", Val::str(STATUS_BLOCKED));
        plan.set("finishedAt", Val::Num(now));
        Outcome::Blocked
    } else {
        plan.set("status", Val::str(STATUS_PLANNED));
        plan.set("dueAt", Val::Num(now + RETRY_GAP_MS));
        Outcome::Retry
    }
}

/// 这一拍没真正叫醒（会话正忙 / tick 关了）：退回 `planned`，并把这轮的
/// `attempts` 还回去——没跑过的回合不该算她一次失败。
pub fn settle_not_started(plan: &mut Val, now: f64) {
    let attempts = plan.get("attempts").to_number();
    plan.set("attempts", Val::Num((attempts - 1.0).max(0.0)));
    plan.set("status", Val::str(STATUS_PLANNED));
    plan.set("dueAt", Val::Num(now + RETRY_GAP_MS));
    plan.set(
        "lastError",
        Val::str("这一拍没有叫醒（会话正忙或 tick 关着），不算一次尝试"),
    );
    plan.set("updatedAt", Val::Num(now));
}

/// 验证命令的结果落账。成功才叫做完；失败就重试，连续失败进 `blocked`。
pub fn settle_verify(plan: &mut Val, now: f64, ok: bool, output: &str) -> Outcome {
    let tail = tail_chars(output.trim(), 400);
    if ok {
        // 只由成功的验证留下可回忆的时间。每日重排、下次回执和重试不篡改
        // 上一次已核实的经历，也不需要复制标题、命令或输出。
        if verification_command(plan).is_some() && run_id(plan).is_some() {
            let payload = payload_object(plan).with("lastVerifiedAt", now);
            plan.set("payload", payload);
        }
        plan.set("lastError", Val::str(""));
        plan.set(
            "lastResult",
            Val::str(if tail.is_empty() {
                "验证通过"
            } else {
                tail.as_str()
            }),
        );
        plan.set("finishedAt", Val::Num(now));
        plan.set("updatedAt", Val::Num(now));
        // 每日重复的安排：验证通过才滚到下一次。「她说做完了」还不是终点——
        // 验证没过就还得重做这一天，所以不能在她回执时就提前滚走。
        if plan.get("repeatKind").as_str() == Some(REPEAT_DAILY) {
            let hhmm = plan.get("repeatHhmm").to_string_or_empty();
            if let Some(next) = next_daily_at(now, &hhmm) {
                plan.set("status", Val::str(STATUS_PLANNED));
                plan.set("dueAt", Val::Num(next));
                plan.set("attempts", Val::Num(0.0));
                plan.set("startedAt", Val::Num(0.0));
                return Outcome::Done;
            }
        }
        plan.set("status", Val::str(STATUS_DONE));
        return Outcome::Done;
    }
    let attempts = plan.get("attempts").to_number();
    plan.set(
        "lastError",
        Val::str(format!("验证没通过：{tail}").as_str()),
    );
    plan.set("updatedAt", Val::Num(now));
    if attempts >= f64::from(MAX_ATTEMPTS) {
        plan.set("status", Val::str(STATUS_BLOCKED));
        plan.set("finishedAt", Val::Num(now));
        Outcome::Blocked
    } else {
        plan.set("status", Val::str(STATUS_PLANNED));
        plan.set("dueAt", Val::Num(now + RETRY_GAP_MS));
        Outcome::Retry
    }
}

fn can_submit_receipt(plan: &Val, run: uuid::Uuid) -> bool {
    status_of(plan) == STATUS_RUNNING && run_id(plan) == Some(run)
}

fn finish_activity(plan: &mut Val, now: f64) -> bool {
    let at = plan.get("payload").get("activityAt").to_number();
    if !at.is_finite() || at <= 0.0 || at < plan.get("startedAt").to_number() || at > now {
        return false;
    }
    plan.set("lastResult", Val::str("活动工具已返回成功回执"));
    plan.set("lastError", Val::str(""));
    plan.set("status", Val::str(STATUS_DONE));
    plan.set("finishedAt", Val::Num(at));
    plan.set("updatedAt", Val::Num(now));
    true
}

/// 只有本次执行才能提交回执。普通任务由后台验证后再写终态。
pub fn done(plan: &mut Val, run: uuid::Uuid, now: f64, result: &str) -> bool {
    if !can_submit_receipt(plan, run) {
        return false;
    }
    if is_autonomous(plan) {
        return finish_activity(plan, now);
    }
    let result = tail_chars(result.trim(), 400);
    plan.set("lastResult", Val::str(result.as_str()));
    plan.set("lastError", Val::str(""));
    plan.set("updatedAt", Val::Num(now));
    if is_watch(plan) {
        plan.set("finishedAt", Val::Num(now));
        plan.set("status", Val::str(STATUS_DONE));
    } else {
        plan.set("finishedAt", Val::Num(0.0));
        plan.set("status", Val::str(STATUS_VERIFYING));
    }
    true
}

/// 她自己回执「做不成」。这是终态：她判断过做不了，不自动重试。
pub fn fail(plan: &mut Val, run: uuid::Uuid, now: f64, error: &str) -> bool {
    if !can_submit_receipt(plan, run) {
        return false;
    }
    let error = tail_chars(error.trim(), 400);
    plan.set("status", Val::str(STATUS_FAILED));
    plan.set(
        "lastError",
        Val::str(if error.is_empty() {
            "她回执做不成（没写原因）"
        } else {
            error.as_str()
        }),
    );
    plan.set("finishedAt", Val::Num(now));
    plan.set("updatedAt", Val::Num(now));
    true
}

/// 改期：清掉上一轮的错误，重新排队。
pub fn reschedule(plan: &mut Val, now: f64, due: f64) {
    plan.set("status", Val::str(STATUS_PLANNED));
    plan.set("dueAt", Val::Num(due));
    plan.set("attempts", Val::Num(0.0));
    plan.set("lastError", Val::str(""));
    plan.set("updatedAt", Val::Num(now));
}

pub fn pause(plan: &mut Val, now: f64) -> bool {
    if status_of(plan) != STATUS_PLANNED {
        return false;
    }
    plan.set("status", Val::str(STATUS_PAUSED));
    plan.set("updatedAt", Val::Num(now));
    true
}

pub fn resume(plan: &mut Val, now: f64) -> bool {
    if status_of(plan) != STATUS_PAUSED {
        return false;
    }
    plan.set("status", Val::str(STATUS_PLANNED));
    plan.set("updatedAt", Val::Num(now));
    true
}

pub fn cancel(plan: &mut Val, now: f64) {
    plan.set("status", Val::str(STATUS_CANCELLED));
    plan.set("finishedAt", Val::Num(now));
    plan.set("updatedAt", Val::Num(now));
}

fn tail_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    text.chars().skip(count - max).collect()
}

pub fn find(plans: &[Val], id: &str) -> Option<usize> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    plans
        .iter()
        .position(|plan| plan.get("id").as_str() == Some(id))
}

/// 给工具返回值用的单条视图。
pub fn view_row(plan: &Val) -> serde_json::Value {
    serde_json::json!({
        "id": plan.get("id").to_string_or_empty(),
        "title": plan.get("title").to_string_or_empty(),
        "kind": plan.get("kind").to_string_or_empty(),
        "due": schedule::stamp(plan.get("dueAt").to_number()),
        "dueAtMs": plan.get("dueAt").to_number(),
        "status": plan.get("status").to_string_or_empty(),
        "attempts": plan.get("attempts").to_number() as i64,
        "verify": if is_autonomous(plan) {
            plan.get("payload").get("activityTool").to_string_or_empty()
        } else {
            plan.get("verify").to_string_or_empty()
        },
        "doneWhen": plan.get("doneWhen").to_string_or_empty(),
        "repeat": plan.get("repeatKind").to_string_or_empty(),
        "lastResult": plan.get("lastResult").to_string_or_empty(),
        "lastError": plan.get("lastError").to_string_or_empty(),
    })
}

/// 主人私聊里常驻的那段说明。
///
/// 为什么必须写进提示词：工具 schema 只说「有这个动作」，不告诉她「这是她自己的
/// 日历、任务必须带验证」。少了这段，她会只排提醒，或者把「想做的事」当成已经
/// 安排好了。
pub fn prompt_line(plans: &[Val], now: f64) -> String {
    // 自查是固定的每日窗口，不当成「她排的事」播报。
    let plans: Vec<Val> = plans
        .iter()
        .filter(|plan| !is_checkin(plan))
        .cloned()
        .collect();
    let plans = plans.as_slice();
    let blocked = plans
        .iter()
        .filter(|plan| status_of(plan) == STATUS_BLOCKED)
        .count();
    let next = plans
        .iter()
        .filter(|plan| status_of(plan) == STATUS_PLANNED)
        .map(|plan| {
            (
                plan.get("dueAt").to_number(),
                plan.get("title").to_string_or_empty(),
            )
        })
        .filter(|(due, _)| *due > now)
        .min_by(|(left, _), (right, _)| {
            left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal)
        });
    let mut line = String::from(
        "【你自己的安排】你能给自己排事：`plans add` 写清要做什么、什么时候、怎么算做完——\
         task 必须带 verify（一条真能跑起来的验证命令，比如 `cargo test -p surf plan`），\
         跑不过就是没做完；没法用命令验证的事，用 qq_set_reminder 提醒自己（提醒也记在这张表上）。到点你会被叫醒，\
         做完 `plans done`，做不成 `plans fail` 说清卡在哪。有人问你「明天要做什么」先 \
         `plans list` 查，别凭印象。",
    );
    if let Some((due, title)) = next {
        line.push_str(&format!(
            "\n你最近一条安排：{}「{}」。",
            schedule::stamp(due),
            title
        ));
    }
    if blocked > 0 {
        line.push_str(&format!(
            "\n有 {blocked} 条安排卡住了（`plans list` 里 status=blocked），记得跟主人说一声。"
        ));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hour: u32, minute: u32) -> f64 {
        DEFAULT_TZ
            .with_ymd_and_hms(2026, 11, 25, hour, minute, 0)
            .unwrap()
            .timestamp_millis() as f64
    }

    fn args(verify: &str) -> Val {
        Val::obj()
            .with("title", "跑一遍 surf 的 plan 测试")
            .with("goal", "确认新加的调度逻辑没把已有用例弄坏")
            .with("doneWhen", "cargo test 全绿")
            .with("verify", verify)
            .with("dueAt", "18:00")
    }

    fn row(status: &str, due: f64, source: &str, started: f64) -> Val {
        Val::obj()
            .with("id", format!("plan-{status}-{due}"))
            .with("key", "private:123")
            .with("source", source)
            .with("kind", KIND_TASK)
            .with("title", "t")
            .with("goal", "g")
            .with("doneWhen", "")
            .with("verify", "true")
            .with("dueAt", due)
            .with("repeatKind", REPEAT_NONE)
            .with("repeatHhmm", "")
            .with("status", status)
            .with("attempts", 0.0)
            .with("lastError", "")
            .with("lastResult", "")
            .with("createdAt", due)
            .with("updatedAt", due)
            .with("startedAt", started)
            .with("finishedAt", 0.0)
    }

    #[test]
    fn autonomous_plans_cannot_schedule_publication_reminders_or_commands() {
        let key = "private:7";
        let now = at(9, 0);
        for bad in [
            args("true"),
            args("blog_post_moment"),
            args("mc_bot_chat"),
            args("").with("kind", KIND_REMINDER),
            args("web_fetch").with("repeatKind", REPEAT_DAILY),
        ] {
            assert!(build_activity(&bad, key, now).is_err());
        }
        let mut p = build_activity(&args("web_search"), key, now).unwrap();
        assert!(is_autonomous(&p));
        assert!(p.get("verify").as_str().unwrap().is_empty());
        assert!(wake_prompt(&p, "tok").contains("只在原有权限内用 web_search"));
        let checkin = &checkin_rows(key, now)[0];
        assert!(is_autonomous(checkin));
        assert!(wake_prompt(checkin, "tok").contains("本会话近期经历"));
        mark_running(&mut p, now);
        p.set("status", Val::str(STATUS_VERIFYING));
        p.set("verify", Val::str("true"));
        assert!(verification_command(&p).is_none());
        assert!(recover_interrupted(std::slice::from_mut(&mut p), now));
        assert_eq!(status_of(&p), STATUS_BLOCKED);
        let mut normal = build_row(&args("true"), key, now).unwrap();
        let run = mark_running(&mut normal, now);
        assert!(done(&mut normal, run, now, "ok"));
        assert_eq!(verification_command(&normal), Some("true"));
    }

    #[test]
    fn activity_requires_current_scoped_tool_evidence_and_never_replays_success() {
        let key = "private:7";
        let now = at(9, 0);
        let mut plans = [build_activity(&args("mc_bot_fish"), key, now).unwrap()];
        let run = mark_running(&mut plans[0], now);
        let tool = crate::mc::MC_FISH_TOOL;
        let ok = crate::tools::ToolOutcome::from_parts(
            Val::obj().with("fished", true).with("planted", "wheat"),
            false,
            false,
            false,
        );
        let err = crate::tools::ToolOutcome::from_parts(Val::obj(), true, false, false);
        assert!(!note_activity(&mut plans, "private:8", run, tool, &ok, now));
        assert!(!note_activity(
            &mut plans,
            key,
            uuid::Uuid::new_v4(),
            tool,
            &ok,
            now
        ));
        assert!(!note_activity(
            &mut plans,
            key,
            run,
            crate::mc::MC_PLANT_TOOL,
            &ok,
            now
        ));
        assert!(!note_activity(&mut plans, key, run, tool, &err, now));
        assert!(!done(&mut plans[0], run, now, "我做好了"));
        assert!(note_activity(&mut plans, key, run, tool, &ok, now));
        assert!(done(&mut plans[0], run, now, "模型自述"));
        assert_eq!(status_of(&plans[0]), STATUS_DONE);
        assert!(
            !plans[0]
                .get("lastResult")
                .to_string_or_empty()
                .contains("自述")
        );
        let next = mark_running(&mut plans[0], now);
        assert!(!done(&mut plans[0], next, now, "复用回执"));
        assert!(note_activity(&mut plans, key, next, tool, &ok, now));
        assert_eq!(settle_unfinished(&mut plans[0], now), Outcome::Done);
        assert_eq!(status_of(&plans[0]), STATUS_DONE);
    }

    #[test]
    fn a_task_without_an_executable_check_is_rejected() {
        let now = at(10, 0);
        assert!(build_row(&args("true"), "private:123", now).is_ok());
        let error = build_row(&args("   "), "private:123", now).unwrap_err();
        assert!(error.contains("verify"), "{error}");
    }

    #[test]
    fn due_accepts_a_local_stamp_or_a_bare_time() {
        let now = at(10, 0);
        assert_eq!(parse_due_text("2026-11-25 18:30", now), Ok(at(18, 30)));
        assert_eq!(parse_due_text("18:30", now), Ok(at(18, 30)));
        // 已经过去的钟点滚到明天。
        assert_eq!(parse_due_text("09:00", now), Ok(at(9, 0) + DAY_MS));
        assert!(parse_due_text("25:00", now).is_err());
    }

    #[test]
    fn quiet_hours_and_budget_hold_back_her_own_plans() {
        let limits = Limits::default();
        // 02:00 在安静时段里：自己的安排不启动，主人的照跑。
        let night = at(2, 0);
        let plans = vec![row(STATUS_PLANNED, night - 60_000.0, "self", 0.0)];
        assert_eq!(next_task(&plans, night, &limits), None);
        let plans = vec![row(STATUS_PLANNED, night - 60_000.0, "owner", 0.0)];
        assert_eq!(next_task(&plans, night, &limits), Some(0));

        // 白天预算用光之后，自己的安排不再启动。
        let noon = at(12, 0);
        let used = limits.max_self_runs_per_day as f64;
        let plans: Vec<Val> = (0..used as i64)
            .map(|i| {
                row(
                    STATUS_DONE,
                    noon - 60_000.0,
                    "self",
                    noon - 3_600_000.0 + i as f64,
                )
            })
            .chain(std::iter::once(row(
                STATUS_PLANNED,
                noon - 60_000.0,
                "self",
                0.0,
            )))
            .collect();
        assert_eq!(next_task(&plans, noon, &limits), None);
    }

    #[test]
    fn a_run_without_a_receipt_retries_then_blocks() {
        let now = at(12, 0);
        let mut plan = row(STATUS_PLANNED, now, "self", 0.0);
        // 字面量 3：这是产品口径（三次不成就算卡住）。用 MAX_ATTEMPTS 自己
        // 写循环，改坏那个常量测试也不会红，等于自己证明自己。
        for attempt in 1..=3u32 {
            mark_running(&mut plan, now);
            let outcome = settle_unfinished(&mut plan, now);
            if attempt < 3 {
                assert_eq!(outcome, Outcome::Retry);
                assert_eq!(status_of(&plan), STATUS_PLANNED);
                assert_eq!(plan.get("dueAt").to_number(), now + RETRY_GAP_MS);
            } else {
                assert_eq!(outcome, Outcome::Blocked);
                assert_eq!(status_of(&plan), STATUS_BLOCKED);
            }
        }
    }

    #[test]
    fn a_busy_conversation_does_not_burn_an_attempt() {
        let now = at(12, 0);
        let mut plan = row(STATUS_PLANNED, now, "self", 0.0);
        mark_running(&mut plan, now);
        assert_eq!(plan.get("attempts").to_number(), 1.0);
        settle_not_started(&mut plan, now);
        assert_eq!(plan.get("attempts").to_number(), 0.0);
        assert_eq!(status_of(&plan), STATUS_PLANNED);
        assert_eq!(plan.get("dueAt").to_number(), now + RETRY_GAP_MS);
    }

    #[test]
    fn a_failed_verification_reopens_the_plan_and_keeps_the_output() {
        let now = at(12, 0);
        let mut plan = row(STATUS_RUNNING, now, "self", now);
        plan.set("attempts", Val::Num(1.0));
        let outcome = settle_verify(&mut plan, now, false, "test failed: boom");
        assert_eq!(outcome, Outcome::Retry);
        assert_eq!(status_of(&plan), STATUS_PLANNED);
        assert!(
            plan.get("lastError").to_string_or_empty().contains("boom"),
            "{}",
            plan.get("lastError").to_string_or_empty()
        );
    }

    #[test]
    fn a_daily_plan_rolls_only_after_verification_passes() {
        let now = at(18, 0);
        let mut plan = row(STATUS_RUNNING, now, "self", now);
        plan.set("repeatKind", Val::str(REPEAT_DAILY));
        plan.set("repeatHhmm", Val::str("18:00"));
        // 回执「做完了」但验证还没跑：不能提前滚走，否则验证失败就没法重做这一天。
        let run = mark_running(&mut plan, now);
        assert!(done(&mut plan, run, now + 60_000.0, "ok"));
        assert_eq!(status_of(&plan), STATUS_VERIFYING);
        assert_eq!(plan.get("dueAt").to_number(), now);
        // 验证通过后才滚到第二天同一时刻。
        let outcome = settle_verify(&mut plan, now + 120_000.0, true, "ok");
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(status_of(&plan), STATUS_PLANNED);
        assert_eq!(plan.get("dueAt").to_number(), at(18, 0) + DAY_MS);
        assert_eq!(plan.get("attempts").to_number(), 0.0);
    }

    #[test]
    fn the_prompt_line_lists_the_next_plan_and_blocked_ones() {
        let now = at(10, 0);
        let plans = vec![
            row(STATUS_PLANNED, at(18, 0), "self", 0.0),
            row(STATUS_BLOCKED, at(9, 0), "self", 0.0),
        ];
        let line = prompt_line(&plans, now);
        assert!(line.contains("plans add"), "{line}");
        assert!(line.contains("18:00"), "{line}");
        assert!(line.contains("1 条安排卡住"), "{line}");
    }

    #[test]
    fn the_wake_prompt_carries_the_verification_and_the_attempt() {
        let mut plan = row(STATUS_RUNNING, at(18, 0), "self", at(18, 0));
        plan.set("attempts", Val::Num(2.0));
        plan.set("lastError", Val::str("上次超时"));
        let prompt = wake_prompt(&plan, "token-1");
        assert!(prompt.contains("【会话令牌】token-1"), "{prompt}");
        assert!(prompt.contains("验证命令：true"), "{prompt}");
        assert!(prompt.contains("第 2 次"), "{prompt}");
        assert!(prompt.contains("上次超时"), "{prompt}");
        assert!(prompt.contains("plans done"), "{prompt}");
    }

    #[test]
    fn a_reminder_needs_no_verify_and_ignores_one() {
        let now = at(10, 0);
        let mut reminder = args("true");
        reminder.set("kind", Val::str(KIND_REMINDER));
        reminder.set("verify", Val::str(""));
        let row = build_row(&reminder, "private:123", now).expect("reminder row");
        assert_eq!(row.get("kind").as_str(), Some(KIND_REMINDER));
        assert!(row.get("verify").to_string_or_empty().is_empty());

        reminder.set("verify", Val::str("cargo test"));
        let error = build_row(&reminder, "private:123", now).unwrap_err();
        assert!(error.contains("verify"), "{error}");
    }

    #[test]
    fn a_reminder_built_by_the_old_tool_lands_in_the_same_table() {
        let now = at(10, 0);
        let row = build_reminder("private:123", "记得喝水", now + 60_000.0, now).expect("reminder");
        assert_eq!(row.get("kind").as_str(), Some(KIND_REMINDER));
        assert_eq!(row.get("goal").as_str(), Some("记得喝水"));
        assert_eq!(row.get("status").as_str(), Some(STATUS_PLANNED));
        assert_eq!(row.get("repeatKind").as_str(), Some(REPEAT_NONE));
    }

    #[test]
    fn reminder_selection_ignores_tasks_and_quiet_hours() {
        let limits = Limits::default();
        let night = at(2, 0);
        let mut task = row(STATUS_PLANNED, night - 1_000.0, "self", 0.0);
        task.set("kind", Val::str(KIND_TASK));
        let mut reminder = row(STATUS_PLANNED, night - 1_000.0, "self", 0.0);
        reminder.set("kind", Val::str(KIND_REMINDER));
        let plans = vec![task, reminder];
        // 任务在安静时段不启动；提醒照发。
        assert_eq!(next_task(&plans, night, &limits), None);
        assert_eq!(next_reminder(&plans, night), Some(1));

        // 白天：到点的提醒不能被当成任务唤醒（它会一直挂着等发送）。
        let noon = at(12, 0);
        let mut reminder = row(STATUS_PLANNED, noon - 1_000.0, "self", 0.0);
        reminder.set("kind", Val::str(KIND_REMINDER));
        assert_eq!(next_task(&[reminder], noon, &limits), None);
    }

    #[test]
    fn a_daily_reminder_rolls_after_it_was_sent() {
        let now = at(18, 0);
        let mut plan =
            build_reminder("private:123", "吃药", now, now - 60_000.0).expect("reminder");
        plan.set("repeatKind", Val::str(REPEAT_DAILY));
        plan.set("repeatHhmm", Val::str("18:00"));
        reminder_delivered(&mut plan, now);
        assert_eq!(status_of(&plan), STATUS_PLANNED);
        assert_eq!(plan.get("dueAt").to_number(), at(18, 0) + DAY_MS);
    }

    #[test]
    fn a_reminder_that_cannot_be_sent_is_cancelled_not_retried() {
        let now = at(18, 0);
        let mut plan = build_reminder("private:123", "x", now, now - 60_000.0).expect("reminder");
        reminder_cancelled(&mut plan, now, "not-allowed");
        assert_eq!(status_of(&plan), STATUS_CANCELLED);
        assert_eq!(plan.get("lastError").as_str(), Some("not-allowed"));
    }

    #[test]
    fn a_workshop_notice_is_a_system_watch_plan() {
        let now = at(12, 0);
        let plan = build_watch("private:123", "job-9", "deploy", "failed", now);
        assert_eq!(plan.get("kind").as_str(), Some(KIND_WATCH));
        assert_eq!(plan.get("source").as_str(), Some("system"));
        assert_eq!(plan.get("status").as_str(), Some(STATUS_PLANNED));
        assert_eq!(plan.get("dueAt").to_number(), now);
        assert!(is_watch(&plan));
        // 通知不需要验证，也不该被提醒路径抢走。
        assert_eq!(next_reminder(std::slice::from_ref(&plan), now), None);
        // 白天预算/安静时段对它无效：它必须能叫醒她。
        let plans = vec![plan];
        assert_eq!(next_task(&plans, now, &Limits::default()), Some(0));
    }

    #[test]
    fn a_watch_without_a_receipt_is_closed_instead_of_retried() {
        let now = at(12, 0);
        let mut plan = build_watch("private:123", "job-9", "agent", "done", now);
        mark_running(&mut plan, now);
        watch_handled(&mut plan, now + 60_000.0);
        assert_eq!(status_of(&plan), STATUS_DONE);
        assert_eq!(plan.get("lastResult").as_str(), Some("已通知"));
    }

    #[test]
    fn a_routine_row_is_never_picked_as_a_task() {
        let limits = Limits::default();
        let noon = at(12, 0);
        let mut routine = row(STATUS_PLANNED, noon - 1_000.0, "system", 0.0);
        routine.set("kind", Val::str(KIND_ROUTINE));
        assert_eq!(next_task(&[routine], noon, &limits), None);
    }

    #[test]
    fn checkin_rows_are_seeded_once_and_daily() {
        let now = at(9, 0);
        let mut plans = Vec::new();
        assert!(seed_checkins(&mut plans, "private:123", now));
        assert_eq!(plans.len(), 3);
        assert_eq!(plans[0].get("id").as_str(), Some("checkin-1030"));
        assert_eq!(plans[2].get("id").as_str(), Some("checkin-2030"));
        assert_eq!(plans[0].get("dueAt").to_number(), at(10, 30));
        assert_eq!(plans[0].get("repeatKind").as_str(), Some(REPEAT_DAILY));
        assert!(is_checkin(&plans[0]));
        assert!(
            !seed_checkins(&mut plans, "private:123", now),
            "补齐是幂等的"
        );
        assert_eq!(plans.len(), 3);
    }

    #[test]
    fn a_due_checkin_wakes_her_and_rolls_to_tomorrow() {
        let limits = Limits::default();
        let mut plans = Vec::new();
        seed_checkins(&mut plans, "private:123", at(9, 0));
        let now = at(10, 31);
        let index = next_task(&plans, now, &limits).expect("到了自查时刻应叫醒");
        assert_eq!(plans[index].get("id").as_str(), Some("checkin-1030"));
        mark_running(&mut plans[index], now);
        settle_checkin(&mut plans[index], now + 60_000.0);
        assert_eq!(status_of(&plans[index]), STATUS_PLANNED);
        assert_eq!(plans[index].get("dueAt").to_number(), at(10, 30) + DAY_MS);
        assert_eq!(plans[index].get("attempts").to_number(), 0.0);
    }

    /// 自查只该给自己排事，不该按点向主人汇报。
    /// 变异：把「排完用 qq_send_message 给主人一句话」加回去 ⇒ 第二条断言红。
    #[test]
    fn the_checkin_prompt_plans_without_reporting_to_the_owner() {
        let mut plans = Vec::new();
        seed_checkins(&mut plans, "private:123", at(9, 0));
        let prompt = wake_prompt(&plans[0], "tok");
        assert!(prompt.contains("自查"), "{prompt}");
        assert!(prompt.contains("plans add"), "{prompt}");
        assert!(prompt.contains("不用向他报备"), "{prompt}");
        assert!(!prompt.contains("给主人一句话"), "{prompt}");
    }

    #[test]
    fn the_daily_new_plan_cap_only_counts_today_and_active() {
        let now = at(12, 0);
        let mut today = row(STATUS_PLANNED, now + 1_000.0, "self", 0.0);
        today.set("createdAt", Val::Num(now - 1_000.0));
        let mut yesterday = row(STATUS_PLANNED, now + 2_000.0, "self", 0.0);
        yesterday.set("createdAt", Val::Num(now - DAY_MS));
        let mut finished = row(STATUS_DONE, now - 5_000.0, "self", 0.0);
        finished.set("createdAt", Val::Num(now));
        assert_eq!(
            self_plans_created_today(&[today, yesterday, finished], now),
            1
        );
    }
}
