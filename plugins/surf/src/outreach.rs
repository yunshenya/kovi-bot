// SPDX-License-Identifier: GPL-3.0-only
//! 主动私聊的「没人接就收声」退避。
//!
//! 主动找主人的消息有好几个来源（早安、自查/排程、purpose 引擎），它们
//! 各自只看自己的时刻表，谁都不关心上一条有没有人接。2026-12-04 之后主人
//! 六天没回，她照发 72 条——每一套定时器都觉得自己「到点了」。
//!
//! 这里只做一件事：在主人私聊的会话状态里记一个连续未回应计数。每主动发
//! 一条加一，主人发来任何消息就清零。计数决定两件事：
//!
//! - `1` / `2`：下一次主动私聊的间隔乘 `2` / `4`（`gap_multiplier`）；
//! - `>= MAX_UNANSWERED`：所有软性主动私聊停掉，直到主人开口。
//!
//! 主人亲手设的提醒（`surf_reminders`）和「他正在跟她说话」不在治理范围
//! 内：前者是他的请求，后者是回应，不是主动开口。

use crate::js::Val;

/// 连续这么多条主动私聊没人接，就停到主人下次开口。
pub const MAX_UNANSWERED: f64 = 3.0;

/// 静默期多久重扫一次。不叫醒模型，只让 tick 别空转。
pub const DORMANT_RETRY_MS: f64 = 6.0 * 60.0 * 60.0 * 1000.0;

/// 第一次见到这个会话时，只有主人已经沉默这么久，才把「历史里没人接的
/// 主动消息」补记成计数；否则不追溯，免得把她刚回完你话的那几句算进去。
pub const BOOTSTRAP_SILENCE_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// 间隔最多翻到 4 倍；再长就不如直接停。
const MAX_GAP_MULTIPLIER_LOG2: f64 = 2.0;

/// 一条主动私聊的闸门状态。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gate {
    /// 主人最后一次开口之后，她已经主动发了几条。
    pub streak: f64,
    /// 到上限了：软性主动私聊应当全部停下。
    pub blocked: bool,
    /// 下一次主动私聊的间隔倍率（1 / 2 / 4）。
    pub gap_multiplier: f64,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            streak: 0.0,
            blocked: false,
            gap_multiplier: 1.0,
        }
    }
}

/// 读连续未回应计数；缺失、NaN、负数都按 0 算。
pub fn streak(st: &Val) -> f64 {
    if !st.is_object() {
        return 0.0;
    }
    let n = st.get("outreachUnanswered").to_number();
    if n.is_finite() && n > 0.0 {
        n.floor().min(100.0)
    } else {
        0.0
    }
}

/// 当前会话的主动私聊闸门。
pub fn gate(st: &Val) -> Gate {
    let streak = streak(st);
    Gate {
        streak,
        blocked: streak >= MAX_UNANSWERED,
        gap_multiplier: 2f64.powf(streak.min(MAX_GAP_MULTIPLIER_LOG2)),
    }
}

/// 老会话第一次升级到这个版本时的补记：`outreachUnanswered` 还不存在，
/// 就把 `lastIncomingAt` 之后她自己发过的消息数补成计数（上限即停线）。
/// 这不是猜测：那些消息确实发给了主人、且之后他一句话也没说。
pub fn ensure_bootstrapped(st: &mut Val, now: f64) {
    if !st.is_object() || !st.get("outreachUnanswered").is_nullish() {
        return;
    }
    let last_in = {
        let n = st.get("lastIncomingAt").to_number();
        if n.is_finite() && n > 0.0 { n } else { 0.0 }
    };
    let seeded = if last_in <= 0.0 || now - last_in >= BOOTSTRAP_SILENCE_MS {
        let count = st
            .get("recentMessages")
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|message| {
                        message.get("isSelf").is_true() && message.get("time").to_number() > last_in
                    })
                    .count() as f64
            })
            .unwrap_or(0.0);
        count.min(MAX_UNANSWERED)
    } else {
        0.0
    };
    st.set("outreachUnanswered", Val::Num(seeded));
}

/// 记一条真的发出去的主动私聊。
pub fn note_sent(st: &mut Val, now: f64) {
    if !st.is_object() {
        return;
    }
    let next = (streak(st) + 1.0).min(100.0);
    st.set("outreachUnanswered", Val::Num(next));
    st.set("lastOutreachAt", Val::Num(now));
}

/// 主人开口了：计数清零，退避结束。
pub fn note_owner_reply(st: &mut Val, now: f64) {
    if !st.is_object() {
        return;
    }
    st.set("outreachUnanswered", Val::Num(0.0));
    st.set("lastOwnerReplyAt", Val::Num(now));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_widens_the_gap_then_stops() {
        let mut st = Val::obj();
        assert_eq!(gate(&st), Gate::default());

        note_sent(&mut st, 1_000.0);
        let first = gate(&st);
        assert_eq!(first.streak, 1.0);
        assert!(!first.blocked);
        assert_eq!(first.gap_multiplier, 2.0);

        note_sent(&mut st, 2_000.0);
        let second = gate(&st);
        assert_eq!(second.streak, 2.0);
        assert!(!second.blocked);
        assert_eq!(second.gap_multiplier, 4.0);

        note_sent(&mut st, 3_000.0);
        assert!(gate(&st).blocked, "第三条没人接就该收声");
    }

    #[test]
    fn an_owner_reply_resets_the_streak() {
        let mut st = Val::obj();
        note_sent(&mut st, 1_000.0);
        note_sent(&mut st, 2_000.0);
        note_sent(&mut st, 3_000.0);
        assert!(gate(&st).blocked);

        note_owner_reply(&mut st, 4_000.0);
        let after = gate(&st);
        assert_eq!(after.streak, 0.0);
        assert!(!after.blocked);
        assert_eq!(after.gap_multiplier, 1.0);
        assert_eq!(st.get("lastOwnerReplyAt").to_number(), 4_000.0);
    }

    #[test]
    fn bootstrap_only_counts_a_long_silence() {
        let day = 24.0 * 60.0 * 60.0 * 1000.0;
        let now = 100.0 * day;
        let sent = |n: usize| {
            Val::Arr(
                (0..n)
                    .map(|i| {
                        Val::obj()
                            .with("isSelf", true)
                            .with("time", now - 6.0 * day + i as f64)
                    })
                    .collect(),
            )
        };
        let mut stale = Val::obj()
            .with("lastIncomingAt", now - 6.0 * day)
            .with("recentMessages", sent(4));
        ensure_bootstrapped(&mut stale, now);
        assert!(gate(&stale).blocked, "六天没回的历史应直接补成停线");

        let mut fresh = Val::obj()
            .with("lastIncomingAt", now - 2.0 * 60.0 * 60.0 * 1000.0)
            .with("recentMessages", sent(4));
        ensure_bootstrapped(&mut fresh, now);
        assert_eq!(streak(&fresh), 0.0, "两小时前刚说过话，不该追溯");
    }

    #[test]
    fn garbage_counts_as_zero() {
        let mut st = Val::obj();
        st.set("outreachUnanswered", Val::str("nope"));
        assert_eq!(streak(&st), 0.0);
        st.set("outreachUnanswered", Val::Num(-3.0));
        assert_eq!(streak(&st), 0.0);
        assert!(!gate(&st).blocked);
    }
}
