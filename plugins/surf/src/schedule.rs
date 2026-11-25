// SPDX-License-Identifier: GPL-3.0-only
//! 定时任务的运行时覆盖：早安与抖音续火花。
//!
//! 为什么需要这一层：配置里的时刻是**发布时**定的（早安甚至写死在
//! `HostCfg::greeting_hhmm` 的默认值里），而「明天九点发」「以后都十点」是主人
//! 当场说的话。让聊天里的工具去改发布配置，要么重写全量覆盖文件（会丢注释）、
//! 要么等重启。这一层只存「她改了什么」：每日时刻、一次性时刻、续火花的自动
//! 发送名单；读取时与配置合并。
//!
//! 优先级：一次性时刻 > 每日覆盖 > 配置/默认；名单：工具覆盖（含显式空）> 配置。
//!
//! 时间一律按 Asia/Shanghai（与计划器、提示词同一条时钟）。

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, NaiveDate, TimeZone};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::spark::MAX_TARGETS;
use crate::token_guard::DEFAULT_TZ;

/// 工具名：查/改定时任务。
pub const SCHEDULE_TOOL: &str = "scheduled_tasks";

/// 抖音续火花的任务 id（和 `surf_task_overrides.task` 一致）。
pub const SPARK_TASK: &str = "douyin_spark";
/// 早安的任务 id。
pub const GREETING_TASK: &str = "morning_greeting";

/// 工具覆盖里单条目标名的上限（按字符）。抖音显示名远到不了这么长，这里只是
/// 挡住粘贴进来的整段文字。
pub const MAX_TARGET_CHARS: usize = 64;

pub fn task_title(task: &str) -> &'static str {
    match task {
        SPARK_TASK => "抖音续火花",
        GREETING_TASK => "早安",
        _ => "定时任务",
    }
}

pub fn is_task(task: &str) -> bool {
    matches!(task, SPARK_TASK | GREETING_TASK)
}

/// 一个任务的运行时覆盖。空字段表示「没覆盖」。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskOverride {
    /// `HH:MM`；空串表示沿用配置/默认值。
    pub daily_hhmm: String,
    /// 一次性时刻（毫秒时间戳）；`0.0` 表示没有。它只覆盖自己那一天。
    pub next_at: f64,
    /// 续火花的自动发送名单。`None` 表示不覆盖；`Some([])` 表示明确不发。
    pub targets: Option<Vec<String>>,
    /// 跳过哪一天的本地日期（`YYYY-MM-DD`）；空串表示没有。
    pub skip_date: String,
    /// 暂停到哪个时刻（毫秒）；`0.0` 表示没有。到点自动恢复，不会卡死。
    pub paused_until: f64,
}

/// 两个任务的全部覆盖。缺省即「全部沿用配置」。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleBook {
    pub tasks: BTreeMap<String, TaskOverride>,
}

impl ScheduleBook {
    pub fn entry(&self, task: &str) -> Option<&TaskOverride> {
        self.tasks.get(task)
    }

    /// 生效的每日时刻：覆盖优先，非法覆盖回落到配置值。
    pub fn daily_hhmm(&self, task: &str, base: &str) -> String {
        let Some(value) = self
            .tasks
            .get(task)
            .map(|item| item.daily_hhmm.trim())
            .filter(|value| !value.is_empty())
        else {
            return base.trim().to_string();
        };
        parse_hhmm_strict(value).unwrap_or_else(|| base.trim().to_string())
    }

    /// 这个任务的每日时刻是不是工具改过的（用于给主人说明来源）。
    pub fn daily_overridden(&self, task: &str) -> bool {
        self.tasks
            .get(task)
            .map(|item| !item.daily_hhmm.trim().is_empty())
            .unwrap_or(false)
    }

    /// 一次性时刻；`0.0` 表示没有。
    pub fn one_off(&self, task: &str) -> f64 {
        self.tasks
            .get(task)
            .map(|item| item.next_at)
            .filter(|value| *value > 0.0)
            .unwrap_or(0.0)
    }

    /// 要跳过的那一天（`YYYY-MM-DD`）；空串表示没有。
    pub fn skip_date(&self, task: &str) -> &str {
        self.tasks
            .get(task)
            .map(|item| item.skip_date.as_str())
            .unwrap_or("")
    }

    /// 暂停到的时刻；`0.0` 表示没有。
    pub fn paused_until(&self, task: &str) -> f64 {
        self.tasks
            .get(task)
            .map(|item| item.paused_until)
            .filter(|value| *value > 0.0)
            .unwrap_or(0.0)
    }

    /// 生效的自动发送名单。
    pub fn targets(&self, base: &[String]) -> Vec<String> {
        match self
            .tasks
            .get(SPARK_TASK)
            .and_then(|item| item.targets.as_ref())
        {
            Some(list) => normalize_targets(list.iter().cloned()),
            None => normalize_targets(base.iter().cloned()),
        }
    }

    pub fn targets_overridden(&self) -> bool {
        self.tasks
            .get(SPARK_TASK)
            .and_then(|item| item.targets.as_ref())
            .is_some()
    }

    pub fn set_daily(&mut self, task: &str, hhmm: &str) -> Result<(), String> {
        let normalized = parse_hhmm_strict(hhmm)
            .ok_or_else(|| "时刻格式应为 HH:MM（例如 21:30）".to_string())?;
        self.tasks.entry(task.to_string()).or_default().daily_hhmm = normalized;
        Ok(())
    }

    pub fn clear_daily(&mut self, task: &str) -> bool {
        let Some(item) = self.tasks.get_mut(task) else {
            return false;
        };
        let changed = !item.daily_hhmm.is_empty();
        item.daily_hhmm.clear();
        changed
    }

    pub fn set_once(&mut self, task: &str, at: f64) {
        self.tasks.entry(task.to_string()).or_default().next_at = at;
    }

    pub fn clear_once(&mut self, task: &str) -> bool {
        let Some(item) = self.tasks.get_mut(task) else {
            return false;
        };
        let changed = item.next_at > 0.0;
        item.next_at = 0.0;
        changed
    }

    /// 记下「跳过哪一天」。日期由调用方校验/归一化。
    pub fn set_skip(&mut self, task: &str, date: &str) {
        self.tasks.entry(task.to_string()).or_default().skip_date = date.to_string();
    }

    pub fn clear_skip(&mut self, task: &str) -> bool {
        let Some(item) = self.tasks.get_mut(task) else {
            return false;
        };
        let changed = !item.skip_date.is_empty();
        item.skip_date.clear();
        changed
    }

    pub fn set_pause_until(&mut self, task: &str, at: f64) {
        self.tasks.entry(task.to_string()).or_default().paused_until = at;
    }

    pub fn clear_pause(&mut self, task: &str) -> bool {
        let Some(item) = self.tasks.get_mut(task) else {
            return false;
        };
        let changed = item.paused_until > 0.0;
        item.paused_until = 0.0;
        changed
    }

    /// 恢复：取消暂停和跳过。返回是否有改动。
    pub fn resume(&mut self, task: &str) -> bool {
        let mut changed = self.clear_pause(task);
        changed |= self.clear_skip(task);
        changed
    }

    /// 一次性时刻落在今天或更早时清掉。**只在跑完那一轮之后调用**：
    /// 任务已经执行过（或被跳过），留着它没有意义。
    pub fn clear_consumed_one_off(&mut self, task: &str, now: f64) -> bool {
        let at = self.one_off(task);
        if at <= 0.0 || local_date_key(at) > local_date_key(now) {
            return false;
        }
        self.clear_once(task)
    }

    /// 清掉**昨天以前**遗留的一次性时刻。不能清今天还没到点的：那正是要跑的那一次。
    /// 今天已经过了点、但还没跑的那一次也不清——它还落在补跑窗口里。
    pub fn clear_stale_one_off(&mut self, task: &str, now: f64) -> bool {
        let at = self.one_off(task);
        if at <= 0.0 || local_date_key(at) >= local_date_key(now) {
            return false;
        }
        self.clear_once(task)
    }

    pub fn clear_targets(&mut self) -> bool {
        let Some(item) = self.tasks.get_mut(SPARK_TASK) else {
            return false;
        };
        item.targets.take().is_some()
    }

    /// 往生效名单里加一个名字。返回加完之后的名单。
    pub fn add_target(&mut self, base: &[String], name: &str) -> Result<Vec<String>, String> {
        let name = normalize_target(name)?;
        let mut targets = self.targets(base);
        if targets.contains(&name) {
            return Err(format!("「{name}」已经在自动发送名单里了"));
        }
        if targets.len() >= MAX_TARGETS {
            return Err(format!("自动发送名单最多 {MAX_TARGETS} 个；先移出一个再加"));
        }
        targets.push(name);
        self.tasks
            .entry(SPARK_TASK.to_string())
            .or_default()
            .targets = Some(targets.clone());
        Ok(targets)
    }

    /// 从生效名单里移出一个名字。返回移完之后的名单。
    pub fn remove_target(&mut self, base: &[String], name: &str) -> Result<Vec<String>, String> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err("要移出的名字不能为空".into());
        }
        let mut targets = self.targets(base);
        let Some(index) = targets.iter().position(|known| *known == name) else {
            return Err(if targets.is_empty() {
                "自动发送名单现在是空的，没有可移出的名字".to_string()
            } else {
                format!(
                    "「{name}」不在自动发送名单里；现在名单：{}",
                    targets.join("、")
                )
            });
        };
        targets.remove(index);
        self.tasks
            .entry(SPARK_TASK.to_string())
            .or_default()
            .targets = Some(targets.clone());
        Ok(targets)
    }

    /// 落库前的清理：昨天的跳过、已经到点的暂停、更早的一次性时刻。
    /// 返回是否有改动。
    pub fn prune(&mut self, now: f64) -> bool {
        let tasks: Vec<String> = self.tasks.keys().cloned().collect();
        let today = local_date_key(now);
        let mut changed = false;
        for task in tasks {
            changed |= self.clear_stale_one_off(&task, now);
            let stale_skip = {
                let date = self.skip_date(&task);
                !date.is_empty() && date < today.as_str()
            };
            if stale_skip {
                changed |= self.clear_skip(&task);
            }
            let paused = self.paused_until(&task);
            if paused > 0.0 && paused <= now {
                changed |= self.clear_pause(&task);
            }
        }
        changed
    }
}

/// `"21:30"` / `"9:05"` → `"21:30"` / `"09:05"`；非法返回 `None`。
///
/// 这里刻意不复用 [`crate::spark::parse_hhmm`]：那个会在非法时回落到 22:00，
/// 适合读配置，不适合校验主人当场说的话——说错时刻必须报错，不能偷偷换成夜里十点。
pub fn parse_hhmm_strict(value: &str) -> Option<String> {
    let text = value.trim();
    let (hh, mm) = text.split_once(':')?;
    if mm.len() != 2 || hh.is_empty() || hh.len() > 2 {
        return None;
    }
    let hh: u32 = hh.parse().ok()?;
    let mm: u32 = mm.parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(format!("{hh:02}:{mm:02}"))
}

/// `"21:30"` → `(21, 30)`；调用方已经校验过时用。
pub fn hhmm_parts(value: &str) -> (u32, u32) {
    let Some((hh, mm)) = value.trim().split_once(':') else {
        return (0, 0);
    };
    (hh.parse().unwrap_or(0), mm.parse().unwrap_or(0))
}

pub fn normalize_targets(list: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in list {
        let name = raw.trim();
        if name.is_empty() || out.iter().any(|known| known == name) {
            continue;
        }
        out.push(name.to_string());
    }
    out
}

fn normalize_target(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("名字不能为空".into());
    }
    if name.chars().count() > MAX_TARGET_CHARS {
        return Err(format!("名字太长了（最多 {MAX_TARGET_CHARS} 字）"));
    }
    if name.chars().any(char::is_control) {
        return Err("名字里有控制字符".into());
    }
    Ok(name.to_string())
}

/// 本地日期的人话键（`2026-11-24`）。
pub fn local_date_key(now: f64) -> String {
    local_at(now).format("%Y-%m-%d").to_string()
}

pub fn local_day(now: f64) -> NaiveDate {
    local_at(now).date_naive()
}

/// 明天的日期键。`set_once` 省略 date 时用它。
pub fn tomorrow_date_key(now: f64) -> String {
    local_date_key(now + 24.0 * 60.0 * 60.0 * 1000.0)
}

/// `days` 天后那一天的本地 00:00。`pause` 用它：暂停 3 天 = 到第 3 天结束为止，
/// 第 4 天零点恢复。
pub fn day_start_after(now: f64, days: u32) -> f64 {
    let day = local_day(now) + chrono::Duration::days(i64::from(days));
    ms_on(day, 0, 0)
}

/// 校验「跳过哪一天」：今天到一周之内（更长用 pause）。返回归一化的日期键。
pub fn validate_skip_date(now: f64, date: &str) -> Result<String, String> {
    let day = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d")
        .map_err(|_| "日期格式应为 YYYY-MM-DD（例如 2026-11-24）".to_string())?;
    let today = local_day(now);
    if day < today {
        return Err(format!("{} 已经过去了", day));
    }
    if day > today + chrono::Duration::days(7) {
        return Err("跳过只支持一周之内；更长时间用 pause（暂停 N 天）".to_string());
    }
    Ok(day.format("%Y-%m-%d").to_string())
}

/// 今天的目标时刻。
///
/// 一次性时刻只覆盖它自己那一天，也不叠抖动——主人点名了「九点」，就不该
/// 再被随机推到九点十几分。
pub fn target_today(now: f64, hh: u32, mm: u32, jitter_ms: i64, one_off: f64) -> f64 {
    let day = local_day(now);
    if let Some(at) = one_off_on(day, one_off) {
        return at;
    }
    ms_on(day, hh, mm) + jitter_ms.max(0) as f64
}

/// 明天的目标时刻。`jitter_ms` 必须按**明天**的日期键算，否则显示出来的
/// 「明天几点发」会带上今天的抖动，和明天真正跑的时刻对不上。
pub fn target_tomorrow(now: f64, hh: u32, mm: u32, jitter_ms: i64, one_off: f64) -> f64 {
    let day = local_day(now) + chrono::Duration::days(1);
    if let Some(at) = one_off_on(day, one_off) {
        return at;
    }
    ms_on(day, hh, mm) + jitter_ms.max(0) as f64
}

fn one_off_on(day: NaiveDate, one_off: f64) -> Option<f64> {
    (one_off > 0.0 && local_day(one_off) == day).then_some(one_off)
}

fn ms_on(day: NaiveDate, hh: u32, mm: u32) -> f64 {
    DEFAULT_TZ
        .with_ymd_and_hms(day.year(), day.month(), day.day(), hh, mm, 0)
        .single()
        .map(|at| at.timestamp_millis() as f64)
        .unwrap_or_else(|| local_at(0.0).timestamp_millis() as f64)
}

fn local_at(ms: f64) -> DateTime<Tz> {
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

/// `YYYY-MM-DD` + `HH:MM` → 本地时刻（毫秒），只在时刻确实在未来时返回值。
pub fn once_at(now: f64, date: &str, hhmm: &str) -> Result<f64, String> {
    let day = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d")
        .map_err(|_| "日期格式应为 YYYY-MM-DD（例如 2026-11-25）".to_string())?;
    if day < local_day(now) {
        return Err(format!("{} 已经过去了，换今天或更晚的日期", day));
    }
    let hhmm = parse_hhmm_strict(hhmm)
        .ok_or_else(|| format!("时刻「{hhmm}」不对：写成 HH:MM，例如 09:00"))?;
    let (hh, mm) = hhmm_parts(&hhmm);
    let at = ms_on(day, hh, mm);
    if at <= now {
        return Err(format!(
            "{} {hhmm} 已经过了（现在是 {}），换一个更晚的时间",
            day,
            local_at(now).format("%H:%M")
        ));
    }
    Ok(at)
}

/// 给主人看的一句话时刻：`11-25 09:00`。
pub fn stamp(ms: f64) -> String {
    local_at(ms).format("%m-%d %H:%M").to_string()
}

/// 把当前的 schedule book 投影成 `surf_plans` 里的两行 routine。
///
/// 这张表是它们的**唯一持久化位置**（`surf_task_overrides` 只作为历史存在）。
/// `due_at` 只是给她看的「下一次大概什么时候」；真正触发仍由各自计划器判断，
/// 所以这里算错时间不会导致漏发或多发。
pub fn routine_rows(
    book: &ScheduleBook,
    owner_key: &str,
    greeting_hhmm: &str,
    now: f64,
) -> Vec<crate::js::Val> {
    let mut rows = Vec::new();
    let greeting = next_run(book, GREETING_TASK, greeting_hhmm, now);
    rows.push(crate::plan::routine_row(
        GREETING_TASK,
        task_title(GREETING_TASK),
        owner_key,
        greeting,
        routine_payload(book, GREETING_TASK),
        now,
    ));
    // 续火花即使 sidecar 没装也要留一行：否则它之前的覆盖会在下一次落库时丢掉。
    // 这里的 hhmm 只用于展示「下次大概几点」，真正执行仍读配置。
    let spark_hhmm = crate::spark::provider()
        .map(|provider| provider.plan_hint().hhmm)
        .filter(|hhmm| !hhmm.trim().is_empty())
        .unwrap_or_else(|| "22:00".to_string());
    let spark = next_run(book, SPARK_TASK, &spark_hhmm, now);
    rows.push(crate::plan::routine_row(
        SPARK_TASK,
        task_title(SPARK_TASK),
        owner_key,
        spark,
        routine_payload(book, SPARK_TASK),
        now,
    ));
    rows
}

fn routine_payload(book: &ScheduleBook, task: &str) -> serde_json::Value {
    let item = book.entry(task).cloned().unwrap_or_default();
    serde_json::json!({ "task": task, "override": item })
}

fn next_run(book: &ScheduleBook, task: &str, base_hhmm: &str, now: f64) -> f64 {
    let once = book.one_off(task);
    if once > now {
        return once;
    }
    let hhmm = book.daily_hhmm(task, base_hhmm);
    crate::plan::next_daily_at(now, &hhmm).unwrap_or(0.0)
}

/// 从 `surf_plans` 的 routine 行还原出内存里的 schedule book。坏行跳过并告警。
pub fn book_from_rows(rows: &[crate::js::Val]) -> ScheduleBook {
    let mut book = ScheduleBook::default();
    for row in rows {
        if row.get("kind").as_str() != Some(crate::plan::KIND_ROUTINE) {
            continue;
        }
        let payload = row.get("payload");
        let Some(task) = payload.get("task").as_str() else {
            tracing::warn!(
                "surf: routine 行缺少 task，忽略 id={}",
                row.get("id").to_string_or_empty()
            );
            continue;
        };
        if !is_task(task) {
            tracing::warn!("surf: 忽略未知 routine task={task}");
            continue;
        }
        let override_val = payload.get("override");
        if override_val.is_nullish() {
            continue;
        }
        match serde_json::from_value::<TaskOverride>(override_val.to_json()) {
            Ok(item) => {
                book.tasks.insert(task.to_string(), item);
            }
            Err(error) => tracing::warn!("surf: routine {task} 的 override 解析失败: {error}"),
        }
    }
    book
}

/// 定时任务的常驻说明。
///
/// 为什么必须写进提示词：工具 schema 只说「有这个动作」，不告诉她「早安和
/// 续火花是每天自动跑的后台任务」。少了这段，她会像 2026-11-24 那样答
/// 「明天我看看后台任务的默认时间」——把不知道说成要去查配置。
pub fn prompt_line(has_spark: bool, greetings_enabled: bool) -> &'static str {
    if !has_spark && !greetings_enabled {
        return "";
    }
    "【你每天的安排】你每天会做两件事：晚上给名单里的人续火花，早上叫主人起床。时间是按你的习惯\
     定的，不是任务——觉得不合适就自己改（set_daily 改以后每天、set_once 只改某一天）；今天\
     不想发就 skip，这几天不想发就 pause，想恢复就 resume。他说得模糊（「早点」「别太晚」\
     「那会儿我在忙」）就按你的判断定个具体时间（想想他最近几点睡、今天说没说累，别只挑整点），\
     不要反问「几点」。改完不用汇报，聊到相关的\
     话顺口提一句就行；被问「几点发」时调 scheduled_tasks 看 next_run，别凭印象，也别说\
     「配置里那个点」。\
     名单只按主人点名加减（add_target / remove_target）；不要自己加人——那是用他的号给别人发\
     私信。\n\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(day: u32, hour: u32, minute: u32) -> f64 {
        DEFAULT_TZ
            .with_ymd_and_hms(2026, 11, day, hour, minute, 0)
            .unwrap()
            .timestamp_millis() as f64
    }

    #[test]
    fn strict_hhmm_normalizes_and_rejects_junk() {
        assert_eq!(parse_hhmm_strict("9:05").as_deref(), Some("09:05"));
        assert_eq!(parse_hhmm_strict(" 21:30 ").as_deref(), Some("21:30"));
        assert_eq!(parse_hhmm_strict("24:00"), None);
        assert_eq!(parse_hhmm_strict("21:5"), None);
        assert_eq!(parse_hhmm_strict("21:60"), None);
        assert_eq!(parse_hhmm_strict("晚上九点"), None);
        assert_eq!(parse_hhmm_strict(""), None);
    }

    #[test]
    fn daily_override_wins_and_invalid_values_fall_back() {
        let mut book = ScheduleBook::default();
        assert_eq!(book.daily_hhmm(SPARK_TASK, "22:00"), "22:00");
        book.set_daily(SPARK_TASK, "9:05").unwrap();
        assert_eq!(book.daily_hhmm(SPARK_TASK, "22:00"), "09:05");
        assert!(book.daily_overridden(SPARK_TASK));
        // 库里出现脏值时不能把功能整个弄没：回落到配置值。
        book.tasks.get_mut(SPARK_TASK).unwrap().daily_hhmm = "坏值".into();
        assert_eq!(book.daily_hhmm(SPARK_TASK, "22:00"), "22:00");
        assert!(book.clear_daily(SPARK_TASK));
        assert!(!book.clear_daily(SPARK_TASK));
        assert!(!book.daily_overridden(SPARK_TASK));
    }

    #[test]
    fn a_one_off_overrides_only_its_own_day_and_skips_jitter() {
        let now = at(24, 14, 0);
        let tomorrow = once_at(now, "2026-11-25", "09:00").unwrap();
        assert_eq!(
            target_today(now, 22, 0, 600_000, tomorrow),
            at(24, 22, 0) + 600_000.0
        );
        assert_eq!(target_today(tomorrow, 22, 0, 600_000, tomorrow), tomorrow);
        assert_eq!(target_tomorrow(now, 22, 0, 600_000, tomorrow), tomorrow);
    }

    #[test]
    fn prune_only_drops_one_offs_from_earlier_days() {
        let now = at(24, 14, 0);
        let mut book = ScheduleBook::default();
        book.set_once(SPARK_TASK, at(24, 9, 0));
        assert!(
            !book.prune(now),
            "今天还没跑的那一次不能被 tick 的清理顺手删掉"
        );
        assert!(book.one_off(SPARK_TASK) > 0.0);
        assert!(book.clear_consumed_one_off(SPARK_TASK, now), "跑完之后才清");
        assert_eq!(book.one_off(SPARK_TASK), 0.0);

        book.set_once(SPARK_TASK, at(23, 9, 0));
        assert!(book.prune(now), "昨天以前遗留的必须清掉");
        assert_eq!(book.one_off(SPARK_TASK), 0.0);

        book.set_once(SPARK_TASK, at(25, 9, 0));
        assert!(!book.prune(now), "明天的一次性时刻不能被今天清掉");
        assert!(book.one_off(SPARK_TASK) > 0.0);
    }

    #[test]
    fn targets_override_replaces_the_config_list_until_cleared() {
        let base = vec!["甲".to_string()];
        let mut book = ScheduleBook::default();
        assert_eq!(book.targets(&base), vec!["甲".to_string()]);
        book.add_target(&base, " 乙 ").unwrap();
        assert_eq!(
            book.targets(&base),
            vec!["甲".to_string(), "乙".to_string()]
        );
        assert!(book.targets_overridden());
        book.remove_target(&base, "甲").unwrap();
        book.remove_target(&base, "乙").unwrap();
        assert!(
            book.targets(&base).is_empty(),
            "移空是「明确不发」，不能回落到配置名单"
        );
        assert!(book.clear_targets());
        assert_eq!(
            book.targets(&base),
            vec!["甲".to_string()],
            "清掉覆盖之后回到配置"
        );
    }

    #[test]
    fn adding_a_duplicate_or_removing_a_missing_name_is_an_error() {
        let base: Vec<String> = Vec::new();
        let mut book = ScheduleBook::default();
        book.add_target(&base, "甲").unwrap();
        assert!(book.add_target(&base, "甲").unwrap_err().contains("已经"));
        let err = book.remove_target(&base, "乙").unwrap_err();
        assert!(err.contains("不在"), "{err}");
        assert!(book.add_target(&base, "   ").is_err());
        assert!(
            book.add_target(&base, &"字".repeat(MAX_TARGET_CHARS + 1))
                .is_err()
        );
    }

    #[test]
    fn skip_and_pause_clear_themselves_when_they_expire() {
        let now = at(24, 14, 0);
        let mut book = ScheduleBook::default();
        book.set_skip(SPARK_TASK, "2026-11-24");
        assert!(!book.prune(now), "今天还没过完，跳过不能清");
        assert_eq!(book.skip_date(SPARK_TASK), "2026-11-24");

        let three_days = day_start_after(now, 3);
        book.set_pause_until(GREETING_TASK, three_days);
        assert!(book.paused_until(GREETING_TASK) > now);
        assert!(!book.prune(now), "暂停没到点不能清");

        assert!(
            book.prune(now + 24.0 * 60.0 * 60.0 * 1000.0),
            "第二天的跳过要清掉"
        );
        assert_eq!(book.skip_date(SPARK_TASK), "");
        assert!(book.prune(three_days), "暂停到点要自动清掉");
        assert_eq!(book.paused_until(GREETING_TASK), 0.0);

        book.set_skip(SPARK_TASK, "2026-11-25");
        book.set_pause_until(SPARK_TASK, three_days);
        assert!(book.resume(SPARK_TASK), "resume 要把两者都清掉");
        assert_eq!(book.skip_date(SPARK_TASK), "");
        assert_eq!(book.paused_until(SPARK_TASK), 0.0);
        assert!(!book.resume(SPARK_TASK), "没有可恢复的就不算改动");
    }

    #[test]
    fn a_skip_date_is_limited_to_the_coming_week() {
        let now = at(24, 14, 0);
        assert_eq!(
            validate_skip_date(now, " 2026-11-24 ").as_deref(),
            Ok("2026-11-24")
        );
        assert!(validate_skip_date(now, "2026-11-23").is_err(), "过去的日期");
        assert!(validate_skip_date(now, "2026-12-02").is_err(), "超过一周");
        assert!(validate_skip_date(now, "明天").is_err(), "非日期格式");
    }

    #[test]
    fn once_at_rejects_dates_in_the_past_and_times_already_gone() {
        let now = at(24, 14, 0);
        assert!(once_at(now, "2026-11-23", "09:00").is_err());
        assert!(once_at(now, "2026-11-24", "13:59").is_err());
        assert!(once_at(now, "2026-11-24", "14:01").is_ok());
        assert!(once_at(now, "2026-13-01", "09:00").is_err());
    }

    #[test]
    fn the_prompt_line_only_appears_when_a_task_exists() {
        assert!(prompt_line(false, false).is_empty());
        assert!(prompt_line(true, true).contains("scheduled_tasks"));
        assert!(prompt_line(false, true).contains("scheduled_tasks"));
    }

    /// 自主边界写在提示词里：模糊偏好自己定时、不许自己加人；而且不能把这件事
    /// 说成「定时任务」或排成时段表——那股助理味正是要消掉的东西。
    /// 变异：把「顺口」改成「必须汇报」、或把标题写回「定时任务」⇒ 本条红。
    #[test]
    fn the_prompt_allows_a_time_choice_but_not_new_recipients() {
        let line = prompt_line(true, true);
        assert!(line.contains("不要反问"), "{line}");
        assert!(line.contains("skip"), "{line}");
        assert!(line.contains("pause"), "{line}");
        assert!(line.contains("不要自己加人"), "{line}");
        assert!(
            line.contains("顺口"),
            "只要求顺口提一句，不逼她汇报：{line}"
        );
        assert!(!line.contains("定时任务"), "别让她把这件事当成任务：{line}");
        assert!(
            !line.contains("20:00–23:00"),
            "别把时段写成规则表，让她按当天的情况判断：{line}"
        );
    }

    #[test]
    fn routine_rows_round_trip_through_their_payload() {
        let now = at(24, 14, 0);
        let mut book = ScheduleBook::default();
        book.set_daily(SPARK_TASK, "9:05").expect("daily");
        book.set_pause_until(GREETING_TASK, 1_797_000_000_000.0);
        let rows = routine_rows(&book, "private:1", "08:00", now);
        assert_eq!(rows.len(), 2, "早安和续火花各一行");
        assert_eq!(rows[0].get("id").as_str(), Some("routine-morning_greeting"));
        assert_eq!(rows[1].get("id").as_str(), Some("routine-douyin_spark"));
        let loaded = book_from_rows(&rows);
        assert_eq!(loaded.daily_hhmm(SPARK_TASK, "22:00"), "09:05");
        assert_eq!(loaded.paused_until(GREETING_TASK), 1_797_000_000_000.0);
        assert!(loaded.daily_overridden(SPARK_TASK));
    }

    #[test]
    fn a_broken_routine_row_is_skipped_instead_of_killing_the_book() {
        let rows = vec![
            crate::js::Val::obj()
                .with("kind", crate::plan::KIND_ROUTINE)
                .with("payload", crate::js::Val::obj().with("task", "nope")),
        ];
        let book = book_from_rows(&rows);
        assert_eq!(book, ScheduleBook::default());
    }
}
