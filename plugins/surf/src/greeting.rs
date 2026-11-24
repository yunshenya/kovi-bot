// SPDX-License-Identifier: GPL-3.0-only
//! Morning-greeting schedule. Port of surfcore `src/greeting-schedule.js`
//! (59ec306). The clock is Asia/Shanghai, the same zone as the purpose engine.
//! The background loop leaves this off unless `greetings_enabled` is set.

use crate::purpose_engine::local_date_key;
use crate::rng::Rng;

/// Missed greetings can still go out for three hours.
pub const GREETING_GRACE_MS: f64 = 3.0 * 60.0 * 60.0 * 1000.0;
/// Retry after a failed delivery.
pub const GREETING_RETRY_MS: f64 = 10.0 * 60.0 * 1000.0;

const THEMES: [&str; 10] = [
    "赖床",
    "早餐吃了什么",
    "今天的阳光",
    "楼下的小猫",
    "昨天做的梦",
    "天气冷不冷",
    "上课/作业",
    "刚睡醒的声音",
    "窗外有什么动静",
    "今天想去哪玩",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GreetingMode {
    Scheduled,
    Catchup,
    Retry,
    Tomorrow,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GreetingPlan {
    pub fire_at: f64,
    pub mode: GreetingMode,
}

/// `"8:00"` / `"08:00"` → `(hh, mm, "HH:MM")`. Illegal values fall back to 08:00.
pub fn parse_greeting_time(value: &str) -> (u32, u32, String) {
    let text = value.trim();
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() == 2
        && let (Ok(hh), Ok(mm)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>())
        && hh <= 23
        && mm <= 59
        && parts[1].len() == 2
    {
        return (hh, mm, format!("{hh:02}:{mm:02}"));
    }
    (8, 0, "08:00".into())
}

/// `planMorningGreeting` — surfcore `src/greeting-schedule.js:41`.
///
/// The 60s loop treats `Catchup` and `Retry` as due immediately. A `Scheduled`
/// plan is due only once `now` has reached `fire_at`.
pub fn plan_morning_greeting(
    now: f64,
    hh: u32,
    mm: u32,
    sent_today: bool,
    retry_delay_ms: f64,
) -> GreetingPlan {
    plan_morning_greeting_at(now, hh, mm, sent_today, retry_delay_ms, 0.0)
}

/// 带一次性时刻的早安计划。
///
/// `one_off`（毫秒，`0.0` = 没有）只覆盖它自己那一天：主人说「明天九点叫我」
/// 不该把以后每天都改成九点，也不该被今天的补发窗口抢先。
pub fn plan_morning_greeting_at(
    now: f64,
    hh: u32,
    mm: u32,
    sent_today: bool,
    retry_delay_ms: f64,
    one_off: f64,
) -> GreetingPlan {
    let target = crate::schedule::target_today(now, hh, mm, 0, one_off);
    let within_grace = now >= target && now - target <= GREETING_GRACE_MS;
    if sent_today {
        return GreetingPlan {
            fire_at: crate::schedule::target_tomorrow(now, hh, mm, 0, one_off),
            mode: GreetingMode::Tomorrow,
        };
    }
    if retry_delay_ms > 0.0 && within_grace {
        return GreetingPlan {
            fire_at: (now + retry_delay_ms).min(target + GREETING_GRACE_MS),
            mode: GreetingMode::Retry,
        };
    }
    if target > now {
        return GreetingPlan {
            fire_at: target,
            mode: GreetingMode::Scheduled,
        };
    }
    if within_grace {
        return GreetingPlan {
            fire_at: now,
            mode: GreetingMode::Catchup,
        };
    }
    GreetingPlan {
        fire_at: crate::schedule::target_tomorrow(now, hh, mm, 0, one_off),
        mode: GreetingMode::Tomorrow,
    }
}

pub fn pick_theme(rng: &mut dyn Rng) -> &'static str {
    let index = (rng.random().abs() * THEMES.len() as f64).floor() as usize % THEMES.len();
    THEMES[index]
}

/// `buildMorningGreetingPrompt` — surfcore `src/greeting-schedule.js:90`.
/// reserved2 text is not auto-forwarded, so the prompt tells the model to call
/// the send tool. The caller still drains `heldOutbound` on the P6 path.
pub fn build_morning_greeting_prompt(
    who: &str,
    uin: &str,
    time: &str,
    theme: &str,
    catch_up: bool,
    token: &str,
) -> String {
    let target = {
        let who = who.trim();
        if who.is_empty() {
            format!("QQ {uin}")
        } else {
            who.to_string()
        }
    };
    let theme = if theme.is_empty() {
        "今天的小事"
    } else {
        theme
    };
    let mut lines = Vec::new();
    if catch_up {
        lines.push(format!(
            "【定时早安 · 补发】原定 {time} 给 {target}（QQ {uin}）的早安没有发出去，现在补一次。"
        ));
    } else {
        lines.push(format!(
            "【定时早安】现在是早上 {time}，请主动给 {target}（QQ {uin}）发一句早安。"
        ));
    }
    lines.push(format!(
        "要求：用你自己（人格卡）的口吻，1~2 句，短、可爱；换着花样，别每天都用同一句；可以顺带提一句「{theme}」这类小事。"
    ));
    let token_bit = if token.is_empty() {
        String::new()
    } else {
        format!("token 填 {token}、")
    };
    lines.push(format!(
        "发送方式：必须真的用工具发出去 —— 调用 qq_send_private_message，参数 userId 填 {uin}、{token_bit}message 填你要说的那句话，然后再结束回合。reserved2 模式下你的纯文本不会自动发到 QQ，只输出文字等于没发；不带 token 会被拒绝。"
    ));
    lines.push("不要 @ 任何人、不要解释、不要提「定时任务」或「补发」，发完就收尾。".into());
    lines.join("\n")
}

pub fn sent_today(stored_date: &str, now: f64) -> bool {
    !stored_date.is_empty() && stored_date == local_date_key(now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_guard::DEFAULT_TZ;
    use chrono::TimeZone;

    fn at(hour: u32, minute: u32) -> f64 {
        DEFAULT_TZ
            .with_ymd_and_hms(2026, 10, 24, hour, minute, 0)
            .unwrap()
            .timestamp_millis() as f64
    }

    #[test]
    fn a_one_off_morning_moves_only_that_day() {
        let now = at(7, 0);
        let tomorrow_nine = at(9, 0) + 24.0 * 60.0 * 60.0 * 1000.0;
        let plan = plan_morning_greeting_at(now, 8, 0, false, 0.0, tomorrow_nine);
        assert_eq!(plan.mode, GreetingMode::Scheduled);
        assert!(
            (plan.fire_at - at(8, 0)).abs() < 1_000.0,
            "今天还是 08:00：{plan:?}"
        );
        let done = plan_morning_greeting_at(now, 8, 0, true, 0.0, tomorrow_nine);
        assert_eq!(done.mode, GreetingMode::Tomorrow);
        assert!(
            (done.fire_at - tomorrow_nine).abs() < 1_000.0,
            "今天发过之后，下一次是明天 09:00：{done:?}"
        );
    }

    #[test]
    fn before_eight_waits_and_after_eight_catches_up_once() {
        let early = plan_morning_greeting(at(7, 0), 8, 0, false, 0.0);
        assert_eq!(early.mode, GreetingMode::Scheduled);
        assert!(early.fire_at > at(7, 0));
        let late = plan_morning_greeting(at(9, 0), 8, 0, false, 0.0);
        assert_eq!(late.mode, GreetingMode::Catchup);
        let done = plan_morning_greeting(at(9, 0), 8, 0, true, 0.0);
        assert_eq!(done.mode, GreetingMode::Tomorrow);
        assert!(done.fire_at > at(9, 0));
    }
}
