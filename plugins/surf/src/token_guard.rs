// SPDX-License-Identifier: GPL-3.0-only
//! M19 token guard: per-session wake budget and per-turn outbound cap.
//! Port of surfcore `src/token-guard.js` (59ec306).
//!
//! The fish guard decides whether the group is too crowded with bots; this
//! module only decides whether one more model call / one more message is
//! worth it. Either side refusing means no send.

use chrono::{Datelike, LocalResult, NaiveDate, TimeZone};
use chrono_tz::Tz;
use serde::Serialize;

use crate::js::{self, Val};

/// Local timezone used for day boundaries (kovi runs in Asia/Shanghai).
pub const DEFAULT_TZ: Tz = chrono_tz::Asia::Shanghai;

/// `DEFAULT_TOKEN_GUARD.maxWakesPerDay` — surfcore `src/token-guard.js:11`.
pub const DEFAULT_MAX_WAKES_PER_DAY: f64 = 20.0;
/// `DEFAULT_TOKEN_GUARD.privateMaxWakesPerDay` — surfcore `src/token-guard.js:12`.
pub const DEFAULT_PRIVATE_MAX_WAKES_PER_DAY: f64 = 10.0;
/// `DEFAULT_TOKEN_GUARD.minWakeGapMs` — surfcore `src/token-guard.js:13`.
pub const DEFAULT_MIN_WAKE_GAP_MS: f64 = 120_000.0;
/// `DEFAULT_TOKEN_GUARD.directBypassGap` — surfcore `src/token-guard.js:14`.
pub const DEFAULT_DIRECT_BYPASS_GAP: bool = true;
/// `DEFAULT_TOKEN_GUARD.directBypassDay` — surfcore `src/token-guard.js:16`.
pub const DEFAULT_DIRECT_BYPASS_DAY: bool = true;
/// `DEFAULT_TOKEN_GUARD.maxOutboundPerTurn` — surfcore `src/token-guard.js:17`.
pub const DEFAULT_MAX_OUTBOUND_PER_TURN: f64 = 8.0;
/// 群聊单轮发送上限。surfcore 的 8 条是给「一次回答拆成几条」留的空间，但在
/// 群里被 @ 之后，模型会把这 8 条当成一场连续对话的预算，实际表现是刷屏。
/// 群聊压到 1 条；私聊仍用 [`DEFAULT_MAX_OUTBOUND_PER_TURN`]。
///
/// 2026-11-23：3 → 2 → 1。日志里 16:06:26–16:07:18 那 52 秒，同一个人在群
/// 784469488 连发 5 条；压到 2 条之后，17:57–21:20 的 6 条里仍有 4 条是
/// 「同一秒/隔 3 秒」的两连发。群里把一句话拆成两个气泡，本身就会被群友
/// 当成刷屏（11-18 阿乖把一段话拆开发，被点名「其实是刷屏」）。所以群里
/// 一次醒来只发一条，两句并成一段。
pub const DEFAULT_GROUP_MAX_OUTBOUND_PER_TURN: f64 = 1.0;
/// `DEFAULT_TOKEN_GUARD.maxDailyCostCNY` — surfcore `src/token-guard.js:18`.
pub const DEFAULT_MAX_DAILY_COST_CNY: f64 = 8.0;

/// 花费闸的用户可见文案。
///
/// 口径是**自然日**（`daily_qq_cost` 只累计今天零点以后的账本行，额度到零点
/// 重置），不是滚动 24 小时。surfcore 的原文（[`WakeBudget::error`]）仍保留
/// 「近 24 小时」以维持 parity fixture；日志与 skip reason 一律用这里的版本。
#[must_use]
pub fn cost_gate_detail(cost: f64, max_cost: f64) -> String {
    format!(
        "Token 防爆破：今天已花费 ¥{} ≥ ¥{}（额度每天零点重置），暂停唤醒",
        js::to_fixed(cost, 2),
        js::to_fixed(max_cost, 2)
    )
}

/// 群聊单轮上限。独立于 [`TokenGuard::enabled`]：这是会话体验的硬上限，
/// 不是成本预算，关掉 token guard 也不该让群里重新刷屏。
#[must_use]
pub fn group_outbound_cap() -> f64 {
    DEFAULT_GROUP_MAX_OUTBOUND_PER_TURN
}

/// 群聊发满上限时的错误文本。模型看到「已发 n/3」才会收尾，而不是反复
/// 重试同一句。
///
/// 只在**真的发满**时调用（`remaining <= 0`）。额度还有剩、只是这一批塞不下
/// 的情况由 `hold` 截断发出，不走这里——旧文案把这句写在「已发 2 条」旁边，
/// 模型读成「已经发满」就直接收尾，把还能发的那一条也丢了。
#[must_use]
pub fn group_outbound_error(used: f64, cap: f64) -> String {
    format!(
        "群聊一次醒来最多发 {m} 条，本轮已经发满（已发 {b} 条）。现在就收尾：用 qq_close_conversation 结束本轮，不要再等新消息，也不要再调发送工具。",
        m = js::num_to_string(cap),
        b = js::num_to_string(used)
    )
}

/// `{ ...DEFAULT_TOKEN_GUARD, ...guard }` with each field already passed
/// through `Number()` (booleans keep JS `=== false` / `!== false` semantics).
#[derive(Clone, Debug, PartialEq)]
pub struct TokenGuard {
    pub enabled: bool,
    pub max_wakes_per_day: f64,
    pub private_max_wakes_per_day: f64,
    pub min_wake_gap_ms: f64,
    pub direct_bypass_gap: bool,
    pub direct_bypass_day: bool,
    pub max_outbound_per_turn: f64,
    pub max_daily_cost_cny: f64,
}

impl Default for TokenGuard {
    fn default() -> Self {
        TokenGuard {
            enabled: true,
            max_wakes_per_day: DEFAULT_MAX_WAKES_PER_DAY,
            private_max_wakes_per_day: DEFAULT_PRIVATE_MAX_WAKES_PER_DAY,
            min_wake_gap_ms: DEFAULT_MIN_WAKE_GAP_MS,
            direct_bypass_gap: DEFAULT_DIRECT_BYPASS_GAP,
            direct_bypass_day: DEFAULT_DIRECT_BYPASS_DAY,
            max_outbound_per_turn: DEFAULT_MAX_OUTBOUND_PER_TURN,
            max_daily_cost_cny: DEFAULT_MAX_DAILY_COST_CNY,
        }
    }
}

impl TokenGuard {
    /// surfcore `src/token-guard.js:46` — merge a raw config object over defaults.
    pub fn from_val(guard: &Val) -> TokenGuard {
        let d = TokenGuard::default();
        let num = |key: &str, default: f64| {
            if guard.has(key) {
                guard.get(key).to_number()
            } else {
                default
            }
        };
        TokenGuard {
            enabled: !guard.get("enabled").is_false(),
            max_wakes_per_day: num("maxWakesPerDay", d.max_wakes_per_day),
            private_max_wakes_per_day: num("privateMaxWakesPerDay", d.private_max_wakes_per_day),
            min_wake_gap_ms: num("minWakeGapMs", d.min_wake_gap_ms),
            direct_bypass_gap: !guard.get("directBypassGap").is_false(),
            direct_bypass_day: !guard.get("directBypassDay").is_false(),
            max_outbound_per_turn: num("maxOutboundPerTurn", d.max_outbound_per_turn),
            max_daily_cost_cny: num("maxDailyCostCNY", d.max_daily_cost_cny),
        }
    }
}

/// `num(v, fallback)` — surfcore `src/token-guard.js:21`.
fn num(v: f64, fallback: f64) -> f64 {
    if v.is_finite() { v } else { fallback }
}

fn local_midnight(date: NaiveDate, tz: Tz) -> f64 {
    let naive = date.and_hms_opt(0, 0, 0).unwrap_or_default();
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => t.timestamp_millis() as f64,
        // midnight skipped by a DST jump: JS moves forward to the first valid instant
        LocalResult::None => tz
            .from_local_datetime(&(naive + chrono::Duration::hours(1)))
            .earliest()
            .map_or(0.0, |t| t.timestamp_millis() as f64),
    }
}

fn local_date(now: f64, tz: Tz) -> NaiveDate {
    tz.timestamp_millis_opt(now as i64)
        .earliest()
        .map(|t| t.date_naive())
        .unwrap_or_default()
}

/// `localDayStart` — surfcore `src/token-guard.js:27`.
pub fn local_day_start(now: f64, tz: Tz) -> f64 {
    local_midnight(local_date(now, tz), tz)
}

/// `msUntilNextLocalDay` — surfcore `src/token-guard.js:39`.
pub fn ms_until_next_local_day(now: f64, tz: Tz) -> f64 {
    let d = local_date(now, tz);
    let next = d.succ_opt().unwrap_or(d);
    let _ = d.year();
    (local_midnight(next, tz) - now).max(1_000.0)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WakeBudget {
    pub blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_count: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_day: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 三道闸各自的豁免，分开传。
///
/// 最小间隔 / 每日次数 / 今日花费是三件不同的事：一处放开不等于三处都放开
/// （2026-11-09 线上就是软唤醒借 `direct` 穿过了每日上限）。`cost` 单独存在，
/// 是因为它只该给主人私聊开——钱是主人的，不能因为当天花到顶就对自己的主人
/// 装死；群聊与他人私聊仍按预算停。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bypass {
    /// 跳过 `minWakeGapMs`（硬直呼：@ / 叫名字 / 拍一拍）。
    pub gap: bool,
    /// 跳过每日唤醒次数。
    pub day: bool,
    /// 跳过今日花费上限。
    pub cost: bool,
}

/// `evaluateWakeBudget` — surfcore `src/token-guard.js:45`.
///
/// `wake_times` is the raw stored list (coerced with `Number`), `cost` the
/// cost already spent today (`null` → `Number(null) = 0`), `direct` must be a
/// hard direct wake (see [`crate::wake_policy`]).
///
/// surfcore 只有一个 `direct`。宿主层把「主人只是在场」也算进 direct 之后，
/// 同一条布尔就会让一条软唤醒借道绕过每日上限；这里保留 surfcore 形状给
/// parity，调用方要区分几种豁免时用 [`evaluate_wake_budget_split`]。
pub fn evaluate_wake_budget(
    key: &str,
    wake_times: &Val,
    now: f64,
    guard: &TokenGuard,
    cost: &Val,
    direct: bool,
    tz: Tz,
) -> WakeBudget {
    let bypass = Bypass {
        gap: direct,
        day: direct,
        ..Bypass::default()
    };
    evaluate_wake_budget_split(key, wake_times, now, guard, cost, bypass, tz)
}

/// 与 [`evaluate_wake_budget`] 相同，但每道闸的豁免分开：
/// `gap` 只放开最小间隔，`day` 才放开每日上限，`cost` 才放开今日花费。
#[allow(clippy::too_many_arguments)]
pub fn evaluate_wake_budget_split(
    key: &str,
    wake_times: &Val,
    now: f64,
    guard: &TokenGuard,
    cost: &Val,
    bypass: Bypass,
    tz: Tz,
) -> WakeBudget {
    if !guard.enabled {
        return WakeBudget::default();
    }
    let times: Vec<f64> = wake_times
        .as_array()
        .unwrap_or(&[])
        .iter()
        .map(Val::to_number)
        .filter(|t| t.is_finite() && *t > 0.0)
        .collect();
    let is_private = key.starts_with("private:");
    let max_day = js::round(num(
        if is_private {
            guard.private_max_wakes_per_day
        } else {
            guard.max_wakes_per_day
        },
        0.0,
    ))
    .max(0.0);
    let day_start = local_day_start(now, tz);
    let day_count = times.iter().filter(|t| **t >= day_start).count() as f64;
    let bypass_day = bypass.day && guard.direct_bypass_day;
    if max_day > 0.0 && day_count >= max_day && !bypass_day {
        return WakeBudget {
            blocked: true,
            reason: Some("day"),
            day_count: Some(day_count),
            max_day: Some(max_day),
            retry_after_ms: Some(ms_until_next_local_day(now, tz).max(60_000.0)),
            error: Some(format!(
                "Token 防爆破：这个会话今天已经醒了 {}/{} 次，今天不再自动唤醒（@ / 叫名字 / 提问不受限）",
                js::num_to_string(day_count),
                js::num_to_string(max_day)
            )),
            ..WakeBudget::default()
        };
    }
    let gap = js::round(num(guard.min_wake_gap_ms, 0.0)).max(0.0);
    let last = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let last = if times.is_empty() { 0.0 } else { last };
    let bypass_gap = bypass.gap && guard.direct_bypass_gap;
    if !bypass_gap && gap > 0.0 && last != 0.0 && now - last < gap {
        return WakeBudget {
            blocked: true,
            reason: Some("gap"),
            retry_after_ms: Some(gap - (now - last)),
            error: Some(format!(
                "Token 防爆破：同一会话两次苏醒至少隔 {} 秒",
                js::num_to_string(js::round(gap / 1000.0))
            )),
            ..WakeBudget::default()
        };
    }
    let max_cost = num(guard.max_daily_cost_cny, 0.0).max(0.0);
    let cost_n = cost.to_number();
    if !bypass.cost && max_cost > 0.0 && cost_n.is_finite() && cost_n >= max_cost {
        return WakeBudget {
            blocked: true,
            reason: Some("cost"),
            cost: Some(cost_n),
            max_cost: Some(max_cost),
            error: Some(format!(
                "Token 防爆破：近 24 小时花费 ¥{} ≥ ¥{}，暂停唤醒",
                js::to_fixed(cost_n, 2),
                js::to_fixed(max_cost, 2)
            )),
            ..WakeBudget::default()
        };
    }
    WakeBudget {
        blocked: false,
        day_count: Some(day_count),
        max_day: Some(max_day),
        ..WakeBudget::default()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OutboundCheck {
    pub blocked: bool,
    pub next: f64,
    pub max: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `evaluateOutbound` — surfcore `src/token-guard.js:95`. `used`/`count` are
/// raw values (`Number()`-coerced; `undefined` → defaults 0 / 1 by caller).
pub fn evaluate_outbound(used: f64, count: f64, guard: &TokenGuard) -> OutboundCheck {
    let max = js::round(num(guard.max_outbound_per_turn, 8.0)).max(1.0);
    let n = js::round(num(count, 1.0)).max(1.0);
    let before = js::round(num(used, 0.0)).max(0.0);
    let next = before + n;
    if !guard.enabled || next <= max {
        return OutboundCheck {
            blocked: false,
            next,
            max,
            error: None,
        };
    }
    OutboundCheck {
        blocked: true,
        next,
        max,
        error: Some(format!(
            "Token 防爆破：本次醒来最多发 {m} 条（已发 {b} 条）。内容太长请先总结/挑重点，不要拆成 10 条刷屏；超过 {m} 条会被硬拦，合并成几句或下次再说。",
            m = js::num_to_string(max),
            b = js::num_to_string(before)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_793_000_000_000.0;

    /// 用户可见的花费闸文案是自然日语义；surfcore 的「近 24 小时」只留在
    /// `WakeBudget.error` 里做 parity fixture。
    #[test]
    fn cost_gate_detail_speaks_of_today_not_a_rolling_window() {
        let text = cost_gate_detail(8.0097, 8.0);
        assert_eq!(
            text,
            "Token 防爆破：今天已花费 ¥8.01 ≥ ¥8.00（额度每天零点重置），暂停唤醒"
        );
        assert!(!text.contains("24 小时"), "{text}");
    }

    #[test]
    fn day_start_is_shanghai_midnight() {
        let start = local_day_start(NOW, DEFAULT_TZ);
        assert_eq!((start as i64 + 8 * 3_600_000) % 86_400_000, 0);
        assert_eq!(
            ms_until_next_local_day(NOW, DEFAULT_TZ),
            start + 86_400_000.0 - NOW
        );
    }

    #[test]
    fn gap_blocks_unless_direct() {
        let times = Val::Arr(vec![Val::Num(NOW - 30_000.0)]);
        let g = TokenGuard::default();
        let b = evaluate_wake_budget("group:1", &times, NOW, &g, &Val::Null, false, DEFAULT_TZ);
        assert_eq!(b.reason, Some("gap"));
        assert_eq!(b.retry_after_ms, Some(90_000.0));
        let b = evaluate_wake_budget("group:1", &times, NOW, &g, &Val::Null, true, DEFAULT_TZ);
        assert!(!b.blocked);
    }

    /// 每日上限与最小间隔必须是两种豁免：只放开 gap 不能让一条软唤醒
    /// 借道穿过 20 次/天。变异：把 `bypass_day` 改回 `direct_gap`，第二条
    /// 断言立刻从 day 变 not blocked。
    #[test]
    fn day_bypass_is_separate_from_gap_bypass() {
        let times: Val = Val::Arr(
            (0..20)
                .map(|i| Val::Num(NOW - i as f64 * 1_000.0))
                .collect(),
        );
        let g = TokenGuard::default();
        let gap_only = Bypass {
            gap: true,
            ..Bypass::default()
        };
        let blocked = evaluate_wake_budget_split(
            "group:1",
            &times,
            NOW,
            &g,
            &Val::Null,
            gap_only,
            DEFAULT_TZ,
        );
        assert_eq!(blocked.reason, Some("day"));
        let allowed = evaluate_wake_budget_split(
            "group:1",
            &times,
            NOW,
            &g,
            &Val::Null,
            Bypass {
                gap: true,
                day: true,
                ..Bypass::default()
            },
            DEFAULT_TZ,
        );
        assert!(!allowed.blocked);

        // 单条最近的唤醒：gap 只看 `bypass.gap`，与 `bypass.day` 无关。
        let recent = Val::Arr(vec![Val::Num(NOW - 30_000.0)]);
        let gap_ok = evaluate_wake_budget_split(
            "group:1",
            &recent,
            NOW,
            &g,
            &Val::Null,
            gap_only,
            DEFAULT_TZ,
        );
        assert!(!gap_ok.blocked);
        let day_only = Bypass {
            day: true,
            ..Bypass::default()
        };
        let gap_blocked = evaluate_wake_budget_split(
            "group:1",
            &recent,
            NOW,
            &g,
            &Val::Null,
            day_only,
            DEFAULT_TZ,
        );
        assert_eq!(gap_blocked.reason, Some("gap"));
    }

    /// 花费上限是第三道闸，自己一个开关：主人私聊要能穿过去，而且穿它
    /// **不会**顺带放开每日次数。变异：去掉 cost 段的 `!bypass.cost` ⇒ 第一条红。
    #[test]
    fn cost_bypass_is_its_own_switch() {
        let g = TokenGuard::default();
        let over = Val::Num(DEFAULT_MAX_DAILY_COST_CNY);
        let none = evaluate_wake_budget_split(
            "private:10001",
            &Val::Arr(vec![]),
            NOW,
            &g,
            &over,
            Bypass::default(),
            DEFAULT_TZ,
        );
        assert_eq!(none.reason, Some("cost"));
        assert_eq!(none.cost, Some(DEFAULT_MAX_DAILY_COST_CNY));

        let owner = evaluate_wake_budget_split(
            "private:10001",
            &Val::Arr(vec![]),
            NOW,
            &g,
            &over,
            Bypass {
                cost: true,
                ..Bypass::default()
            },
            DEFAULT_TZ,
        );
        assert!(!owner.blocked, "{owner:?}");

        // 花费豁免不放开每日次数：清醒次数到顶之后，主人私聊照样停。
        let times: Val = Val::Arr(
            (0..20)
                .map(|i| Val::Num(NOW - i as f64 * 1_000.0))
                .collect(),
        );
        let day_blocked = evaluate_wake_budget_split(
            "private:10001",
            &times,
            NOW,
            &g,
            &over,
            Bypass {
                cost: true,
                ..Bypass::default()
            },
            DEFAULT_TZ,
        );
        assert_eq!(day_blocked.reason, Some("day"));
    }

    #[test]
    fn outbound_cap() {
        let g = TokenGuard::default();
        assert!(!evaluate_outbound(7.0, 1.0, &g).blocked);
        assert!(evaluate_outbound(8.0, 1.0, &g).blocked);
    }

    /// 群聊上限 1 是硬上限；把它改回 8 会让 `1 + 1` 变成「没超」，这条测试
    /// 立刻红。私聊仍然保留 8 条，避免把长回答也压掉。
    #[test]
    fn group_turn_cap_is_one_and_private_keeps_eight() {
        assert_eq!(DEFAULT_GROUP_MAX_OUTBOUND_PER_TURN, 1.0);
        assert_eq!(DEFAULT_MAX_OUTBOUND_PER_TURN, 8.0);
        let g = TokenGuard::default();
        assert!(!evaluate_outbound(1.0, 1.0, &g).blocked);
        assert!(!evaluate_outbound(7.0, 1.0, &g).blocked);
        assert!(!evaluate_outbound(3.0, 1.0, &g).blocked);
        assert_eq!(group_outbound_cap(), 1.0);
        let text = group_outbound_error(1.0, group_outbound_cap());
        assert!(text.contains("1"), "{text}");
        assert!(text.contains("qq_close_conversation"), "{text}");
    }
}
