// SPDX-License-Identifier: GPL-3.0-only
//! Group pacing that PR #119 left out: when a cold group line may wake the
//! agent, when a pending reply check is still worth a model turn, and when a
//! proactive check should stay asleep.
//!
//! surfcore wakes `bootstrap` on the first stored message of a session and
//! keeps a 30s `replyCheck` timer unless a newer wake replaces it. A restart
//! here was spending that first wake on ordinary chatter ("有什么用") and then
//! talking. A cold opener stays in the unread pool. Probability wakes wait
//! until the group is warm: she has already been introduced, or other people
//! are already talking. A configured speaker or keyword may still introduce her.
//!
//! Reply checks follow the same idea as surfcore's `scheduleReplyCheckV2` /
//! `cancelReplyCheckV2`: arm one after a real send, drop it when a real wake
//! takes over, and also drop it when several later messages are not for her
//! so a late turn cannot comment on a thread that already moved on.

use chrono::Timelike;

use crate::constants::{
    AUTO_REPLY_CHECK_MS, INTERJECT_COOLDOWN_MS, INTERJECT_PER_HOUR, LARGE_GROUP_SOFT_GAP_MS,
    LARGE_INTERJECT_PER_HOUR, PROACTIVE_CHECK_MAX_MS, PROACTIVE_CHECK_MIN_MS,
    PROACTIVE_IDLE_THRESHOLD_MS, PROACTIVE_PROBABILITY, PROACTIVE_STALE_MS,
};
use crate::js::Val;
use crate::wake_trigger::AddressMatcher;

/// Undirected group lines after her send that mean the thread moved on.
pub const REPLY_STRAY_CANCEL: f64 = 3.0;
/// A reply check older than this is dropped instead of waking late.
pub const REPLY_CHECK_EXPIRE_MS: f64 = AUTO_REPLY_CHECK_MS * 3.0;
/// How many `qq_set_wake_config` attempts one turn may spend before it stops.
pub const WAKE_CONFIG_TOUCHES: f64 = 2.0;

const REPLY_RECENT_SELF_MS: f64 = 15_000.0;
const PROACTIVE_RECENT_REPLY_MS: f64 = 30.0 * 60.0 * 1000.0;
const PROACTIVE_SELF_WINDOW_MS: f64 = 60.0 * 60.0 * 1000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyCheck {
    /// No timer, or it is not due yet.
    Keep,
    /// Due, and nobody has carried the thread away.
    Fire,
    /// Due, but the thread moved on or the timer is stale.
    Drop,
}

/// `@self` in the OneBot segment array. Plain text often drops the CQ code.
pub fn segment_mentions_self(segments: &Val, self_id: &str) -> bool {
    let self_id = self_id.trim();
    if self_id.is_empty() {
        return false;
    }
    segments.as_array().is_some_and(|segs| {
        segs.iter().any(|seg| {
            seg.get("type").as_str() == Some("at")
                && seg.get("data").get("qq").to_js_string() == self_id
        })
    })
}

/// Probability / any-message must not introduce a group that has not been
/// addressed yet. Those wakes are how she chimes into a room she already
/// knows; they are not a license to answer "有什么用".
pub fn cold_bootstrap_skips(reason: &str) -> bool {
    matches!(
        reason.split(':').next().unwrap_or(""),
        "probability" | "anyMessage"
    )
}

/// How long a prior line still counts as a live thread.
const LIVE_THREAD_MS: f64 = 10.0 * 60.0 * 1000.0;
const INTERJECT_HOUR_MS: f64 = 60.0 * 60.0 * 1000.0;

/// Warm means she has been introduced, or someone already spoke in this thread.
/// The line just stored at `now` does not count: a cold opener stays cold.
pub fn group_is_warm(st: &Val, now: f64) -> bool {
    if st.get("bootstrapSent").is_true() {
        return true;
    }
    st.get("recentMessages").as_array().is_some_and(|items| {
        items.iter().any(|message| {
            let time = message.get("time").to_number();
            time.is_finite() && time > 0.0 && time < now && now - time <= LIVE_THREAD_MS
        })
    })
}

/// One gap plus a per-group hourly cap for unaddressed probability chimes.
/// Large rooms keep the longer gap and the lower cap.
pub fn interject_blocked(st: &Val, now: f64, large: bool) -> bool {
    let gap = if large {
        LARGE_GROUP_SOFT_GAP_MS
    } else {
        INTERJECT_COOLDOWN_MS
    };
    let last = st.get("lastSoftWakeAt").to_number();
    if last.is_finite() && last > 0.0 && now - last < gap {
        return true;
    }
    let cap = if large {
        LARGE_INTERJECT_PER_HOUR
    } else {
        INTERJECT_PER_HOUR
    };
    let used = st
        .get("interjectTimes")
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|time| {
                    let time = time.to_number();
                    time.is_finite() && time > 0.0 && now - time < INTERJECT_HOUR_MS
                })
                .count()
        })
        .unwrap_or(0);
    used >= cap
}

/// Record one accepted probability chime so the next line can see the cap.
pub fn note_interject(st: &mut Val, now: f64) {
    st.set("lastSoftWakeAt", Val::Num(now));
    let mut times = st
        .get("interjectTimes")
        .as_array()
        .map(|items| items.to_vec())
        .unwrap_or_default();
    times.push(Val::Num(now));
    times.retain(|time| {
        let time = time.to_number();
        time.is_finite() && now - time < INTERJECT_HOUR_MS
    });
    if times.len() > 24 {
        times = times.split_off(times.len() - 24);
    }
    st.set("interjectTimes", Val::Arr(times));
}

pub fn stored_addresses(
    message: &Val,
    matcher: &AddressMatcher,
    self_id: &str,
    nickname: &str,
) -> bool {
    if !message.truthy() || message.get("isSelf").truthy() {
        return false;
    }
    if message.get("quoteTargetIsSelf").truthy() || message.get("atSelf").truthy() {
        return true;
    }
    let plain = message.get("plain").or(message.get("text"));
    let text = plain.as_str().unwrap_or_default();
    let nickname = nickname.to_lowercase();
    // “@乙 你觉得呢？”里的“你”指乙。引用别人的消息同理；若同时
    // 明确点了她，保留上面的真实 @ / 引用以及正文直呼。
    if message.get("replyMessageId").truthy() || text.contains('@') {
        let at_id = !self_id.is_empty()
            && text.split('@').skip(1).any(|tag| {
                tag.strip_prefix(self_id)
                    .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
            });
        return at_id || (!nickname.is_empty() && text.to_lowercase().contains(&nickname));
    }
    matcher.is_direct_address(plain, &Val::str(self_id), "group", &nickname)
}

pub fn addressed_since(
    st: &Val,
    matcher: &AddressMatcher,
    self_id: &str,
    nickname: &str,
    since: f64,
) -> bool {
    // 早已读过的 @ 不能让后续任意一次主动插话绕过收尾和冷场判断。
    st.get("unread").as_array().is_some_and(|items| {
        items.iter().any(|message| {
            !message.get("history").is_true()
                && (since <= 0.0 || message.get("time").to_number() > since)
                && stored_addresses(message, matcher, self_id, nickname)
        })
    })
}

/// Arm or refresh the post-send reply check. Later sends in the same burst
/// restart the quiet window so the check follows her last line.
pub fn arm_reply_check(st: &mut Val, now: f64) {
    let delay = reply_delay(st, now);
    st.set("replyCheckDueAt", Val::Num(now + delay));
    st.set("replyCheckAnchorAt", Val::Num(now));
    st.set("replyCheckStray", Val::Num(0.0));
}

pub fn clear_reply_check(st: &mut Val) {
    st.set("replyCheckDueAt", Val::Num(0.0));
    st.set("replyCheckAnchorAt", Val::Num(0.0));
    st.set("replyCheckStray", Val::Num(0.0));
}

/// One group line that is not for her. Three of those cancel the check.
pub fn note_undirected(st: &mut Val) {
    if st.get("replyCheckDueAt").to_number() <= 0.0 {
        return;
    }
    let stray = st.get("replyCheckStray").to_number() + 1.0;
    if stray >= REPLY_STRAY_CANCEL {
        clear_reply_check(st);
    } else {
        st.set("replyCheckStray", Val::Num(stray));
    }
}

pub fn reply_check_action(st: &Val, now: f64) -> ReplyCheck {
    // `Val::to_number` follows JS `Number()`: a missing field is NaN, and every
    // comparison with NaN is false. Without the finite guard a conversation
    // that never armed a check would fall through to `Fire` — that is exactly
    // how a freshly created group conversation got a stray replyCheck wake.
    let due = st.get("replyCheckDueAt").to_number();
    if !due.is_finite() || due <= 0.0 {
        return ReplyCheck::Keep;
    }
    if now + 0.5 < due {
        return ReplyCheck::Keep;
    }
    let anchor = st.get("replyCheckAnchorAt").to_number();
    if anchor.is_finite() && now - anchor > REPLY_CHECK_EXPIRE_MS {
        return ReplyCheck::Drop;
    }
    let stray = st.get("replyCheckStray").to_number();
    if stray.is_finite() && stray >= REPLY_STRAY_CANCEL {
        return ReplyCheck::Drop;
    }
    ReplyCheck::Fire
}

fn reply_delay(st: &Val, now: f64) -> f64 {
    let mut delay = AUTO_REPLY_CHECK_MS.max(1000.0);
    let mut recent_self = 0.0;
    let mut asked = false;
    if let Some(items) = st.get("recentMessages").as_array() {
        for message in items {
            if !message.get("isSelf").truthy() {
                continue;
            }
            let time = message.get("time").to_number();
            if time <= 0.0 || now - time >= REPLY_RECENT_SELF_MS {
                continue;
            }
            recent_self += 1.0;
            let text = message.get("text").or(message.get("plain"));
            if asks_question(&text.to_string_or_empty()) {
                asked = true;
            }
        }
    }
    if asked {
        delay *= 1.5;
    }
    if recent_self >= 3.0 {
        delay *= 1.3;
    }
    delay
}

fn asks_question(text: &str) -> bool {
    text.contains('?')
        || text.contains('？')
        || text.contains('吗')
        || text.contains('呢')
        || text.contains("怎么")
        || text.contains("有没有")
        || text.contains("能不能")
}

/// In-memory timers do not survive a restart. surfcore drops them on load;
/// firing a reply check from the previous process is how a late comment lands
/// on a thread that already moved on.
pub fn clear_process_timers(st: &mut Val) {
    clear_reply_check(st);
    st.set("proactiveNextCheckAt", Val::Num(0.0));
    st.set("pacingSpeakHold", Val::Bool(false));
    st.set("wakeConfigTouches", Val::Num(0.0));
}

pub fn timeout_due(st: &Val, now: f64) -> bool {
    if !st.get("rateRetryReason").to_string_or_empty().is_empty() {
        return false;
    }
    let wake = st.get("wakeConfig");
    if wake.get("mode").as_str() == Some("active")
        || wake.get("triggers").get("anyMessage").is_true()
    {
        return false;
    }
    if wake.get("infinite").is_true() {
        return false;
    }
    let until = parse_time(wake.get("sleepUntil"));
    until > 0.0 && now >= until
}

/// Schedule the next group proactive check. Returns whether this call should
/// wake her. `roll` is only consulted when a check is actually due; the first
/// sight of a conversation just plants the deadline so tests' RNGs stay put.
pub fn poll_proactive(
    st: &mut Val,
    now: f64,
    roll: Option<f64>,
    busy: bool,
    suppressed: bool,
) -> bool {
    let next = st.get("proactiveNextCheckAt").to_number();
    if !next.is_finite() || next <= 0.0 {
        st.set(
            "proactiveNextCheckAt",
            Val::Num(now + PROACTIVE_CHECK_MIN_MS),
        );
        return false;
    }
    if now < next {
        return false;
    }
    let span = (PROACTIVE_CHECK_MAX_MS - PROACTIVE_CHECK_MIN_MS).max(0.0);
    let delay = PROACTIVE_CHECK_MIN_MS + roll.unwrap_or(0.0).clamp(0.0, 0.999) * span;
    st.set("proactiveNextCheckAt", Val::Num(now + delay));
    if busy || suppressed || st.get("wakeSuspendedUntil").to_number() > now {
        return false;
    }
    if !group_quiet(st, now) {
        return false;
    }
    // 只接“刚安静下来”的场：安静超过 45 分钟，最近一条已经是旧话，
    // 这时候翻出来点评像翻旧账。旧版没有上界，21:14 那次就是在安静
    // 70 分钟后去点评一张一小时前的图。
    let incoming = st.get("lastIncomingAt").to_number();
    if incoming > 0.0 && now - incoming > PROACTIVE_STALE_MS {
        return false;
    }
    // 冷场本身不是话题。只在本会话还有没过期的具体念头时给主动机会。
    if !live_thoughts(st, now) {
        return false;
    }
    let mut prob = PROACTIVE_PROBABILITY * crate::social_state::soft_factor(st, now);
    let replied = st.get("lastAiReplyAt").to_number();
    if replied > 0.0 && now - replied < PROACTIVE_RECENT_REPLY_MS {
        prob *= 0.5;
    }
    if shanghai_hour(now).is_some_and(|hour| !(8..23).contains(&hour)) {
        prob *= 0.3;
    }
    if self_count(st, now, PROACTIVE_SELF_WINDOW_MS) >= 5.0 {
        prob *= 0.3;
    }
    roll.unwrap_or(1.0) < prob.clamp(0.0, 1.0)
}

pub fn group_quiet(st: &Val, now: f64) -> bool {
    let incoming = st.get("lastIncomingAt").to_number();
    incoming <= 0.0 || now - incoming >= PROACTIVE_IDLE_THRESHOLD_MS
}

fn live_thoughts(st: &Val, now: f64) -> bool {
    st.get("pendingThoughts").as_array().is_some_and(|items| {
        items.iter().any(|thought| {
            thought
                .get("text")
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
                && now < thought.get("expiresAt").to_number()
        })
    })
}

fn self_count(st: &Val, now: f64, window: f64) -> f64 {
    st.get("recentMessages")
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|message| {
                    message.get("isSelf").truthy() && now - message.get("time").to_number() < window
                })
                .count() as f64
        })
        .unwrap_or(0.0)
}

fn shanghai_hour(now: f64) -> Option<u32> {
    let whole = now as i64;
    chrono::DateTime::from_timestamp_millis(whole)
        .map(|dt| dt.with_timezone(&chrono_tz::Asia::Shanghai).hour())
}

fn parse_time(value: &Val) -> f64 {
    let text = value.to_string_or_empty();
    if text.is_empty() {
        return value.to_number();
    }
    chrono::DateTime::parse_from_rfc3339(&text)
        .map(|dt| dt.timestamp_millis() as f64)
        .unwrap_or(0.0)
}

/// Block a group send that would comment on a thread nobody aimed at her.
/// Addressed unread (or a short reply-check window that may be an answer)
/// stays open. Proactive speech stays open only while the room is still quiet.
pub fn unsolicited_send_block(
    st: &Val,
    matcher: &AddressMatcher,
    self_id: &str,
    nickname: &str,
    now: f64,
) -> Option<String> {
    if !st.get("agentBusy").is_true() {
        return None;
    }
    let reason = st.get("lastWakeReason").to_string_or_empty();
    let base = reason.split(':').next().unwrap_or("");
    let since = if base == "replyCheck" {
        st.get("lastAiReplyAt").to_number()
    } else {
        0.0
    };
    if addressed_since(st, matcher, self_id, nickname, since) {
        return None;
    }
    if base == "replyCheck" {
        let stray = st.get("replyCheckStray").to_number();
        if stray > 0.0 && stray < REPLY_STRAY_CANCEL {
            return None;
        }
        return Some(
            "没人接你，也没有新的点名。不要补一句，用 qq_close_conversation 或 qq_mark_read 收尾。"
                .into(),
        );
    }
    if base == "proactiveCheck" && !group_quiet(st, now) {
        return Some(
            "群里已经又有人说话了，这次主动机会取消。先看未读：如果有人直接问你、或在等你回答，就先回他；只是群友自己聊，就别插进去，直接收尾。".into(),
        );
    }
    let held = st.get("pacingSpeakHold").is_true();
    if held || matches!(base, "bootstrap" | "history") {
        return Some(
            "这条唤醒不是在叫你。群里没有 @、点名、引用或明确对你说的话，先别发言，用 qq_mark_read 或 qq_close_conversation 收尾。"
                .into(),
        );
    }
    None
}

/// A long wait dumped a run of messages that are not for her.
pub fn wait_batch_moved_on(
    messages: &[Val],
    matcher: &AddressMatcher,
    self_id: &str,
    nickname: &str,
) -> bool {
    messages.len() >= REPLY_STRAY_CANCEL as usize
        && !messages
            .iter()
            .any(|message| stored_addresses(message, matcher, self_id, nickname))
}

pub fn soft_chime(reason: &str) -> bool {
    matches!(
        reason.split(':').next().unwrap_or(""),
        "probability"
            | "anyMessage"
            | "keyword"
            | "bootstrap"
            | "history"
            | "replyCheck"
            | "proactiveCheck"
            | "timeout"
            | "directAddress"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::RolePack;

    fn matcher() -> AddressMatcher {
        RolePack::yunxi().address_matcher()
    }

    fn line(text: &str, time: f64, at_self: bool) -> Val {
        Val::obj()
            .with("plain", text)
            .with("text", text)
            .with("time", time)
            .with("isSelf", false)
            .with("atSelf", at_self)
            .with("quoteTargetIsSelf", false)
    }

    /// 新鲜会话没有 replyCheck 字段时必须是 Keep。变异：去掉 `!due.is_finite()` 即红。
    #[test]
    fn a_state_without_reply_check_fields_stays_quiet() {
        let st = Val::obj().with("wakeConfig", Val::obj());
        assert_eq!(reply_check_action(&st, 1_000_000.0), ReplyCheck::Keep);
    }

    #[test]
    fn three_undirected_lines_cancel_the_reply_check() {
        let mut st = Val::obj();
        arm_reply_check(&mut st, 1_000.0);
        assert_eq!(reply_check_action(&st, 1_000.0), ReplyCheck::Keep);
        note_undirected(&mut st);
        note_undirected(&mut st);
        assert_eq!(reply_check_action(&st, 40_000.0), ReplyCheck::Fire);
        note_undirected(&mut st);
        assert_eq!(st.get("replyCheckDueAt").to_number(), 0.0);
        assert_eq!(reply_check_action(&st, 40_000.0), ReplyCheck::Keep);
    }

    #[test]
    fn a_quiet_reply_check_fires_and_an_old_one_drops() {
        let mut st = Val::obj();
        arm_reply_check(&mut st, 0.0);
        assert_eq!(
            reply_check_action(&st, AUTO_REPLY_CHECK_MS),
            ReplyCheck::Fire
        );
        assert_eq!(
            reply_check_action(&st, REPLY_CHECK_EXPIRE_MS + 1.0),
            ReplyCheck::Drop
        );
    }

    #[test]
    fn proactive_waits_out_the_first_interval_then_uses_the_roll() {
        let mut st = Val::obj()
            .with("lastIncomingAt", 0.0)
            .with("bootstrapSent", true);
        assert!(!poll_proactive(&mut st, 0.0, None, false, false));
        assert!(st.get("proactiveNextCheckAt").to_number() >= PROACTIVE_CHECK_MIN_MS);
        assert!(!poll_proactive(
            &mut st,
            PROACTIVE_CHECK_MIN_MS,
            Some(0.0),
            false,
            false
        ));
        st.set(
            "pendingThoughts",
            Val::Arr(vec![
                Val::obj()
                    .with("text", "昨天的比赛今天出结果了")
                    .with("expiresAt", PROACTIVE_CHECK_MIN_MS * 2.0),
            ]),
        );
        st.set("proactiveNextCheckAt", Val::Num(PROACTIVE_CHECK_MIN_MS));
        assert!(poll_proactive(
            &mut st,
            PROACTIVE_CHECK_MIN_MS,
            Some(0.0),
            false,
            false
        ));
        st.set("lastIncomingAt", Val::Num(PROACTIVE_CHECK_MIN_MS));
        st.set("proactiveNextCheckAt", Val::Num(PROACTIVE_CHECK_MIN_MS));
        assert!(!poll_proactive(
            &mut st,
            PROACTIVE_CHECK_MIN_MS,
            Some(0.0),
            false,
            false
        ));
    }

    /// 主动冒泡只接“刚安静下来”的场：安静 45 分钟以上，最近一条已经是旧话，
    /// 再醒就是翻旧账（21:14 那次在安静 70 分钟后点评一小时前的图）。
    /// 变异：删掉 `PROACTIVE_STALE_MS` 那段，第一条断言会红。
    #[test]
    fn proactive_does_not_open_on_a_stale_thread() {
        let now = 3.0 * 3_600_000.0;
        let mut st = Val::obj()
            .with(
                "pendingThoughts",
                Val::Arr(vec![
                    Val::obj()
                        .with("text", "有新结果了")
                        .with("expiresAt", now + 60_000.0),
                ]),
            )
            .with("lastIncomingAt", now - PROACTIVE_STALE_MS - 1_000.0)
            .with("bootstrapSent", true)
            .with("proactiveNextCheckAt", now);
        assert!(!poll_proactive(&mut st, now, Some(0.0), false, false));
        // 同一时刻，最近一条在 20 分钟前：还在“刚安静下来”的窗口里。
        st.set("lastIncomingAt", Val::Num(now - 20.0 * 60.0 * 1000.0));
        st.set("proactiveNextCheckAt", Val::Num(now));
        assert!(poll_proactive(&mut st, now, Some(0.0), false, false));
    }

    /// 主动机会被“群里又有人说话”取消时，不能连中途进来的直接提问一起吞掉：
    /// 21:15:30 那次就是按旧文案直接收尾，群友问的“现在红石能用了吗”没答，
    /// 一分钟后变成“为什么不理我”。
    /// 变异：把文案改回“直接收尾”，本条红。
    #[test]
    fn a_cancelled_proactive_still_answers_a_direct_question() {
        let matcher = matcher();
        let now = 1_000_000.0;
        let st = Val::obj()
            .with("agentBusy", true)
            .with("lastWakeReason", "proactiveCheck")
            .with("lastIncomingAt", now - 60_000.0)
            .with(
                "unread",
                Val::Arr(vec![line("现在红石能用了吗", now, false)]),
            );
        let text = unsolicited_send_block(&st, &matcher, "90000", "芸汐", now)
            .expect("主动机会取消时应给出提醒");
        assert!(text.contains("直接问你"), "{text}");
        assert!(text.contains("先回他"), "{text}");
    }

    #[test]
    fn unsolicited_history_send_is_blocked_until_someone_calls_her() {
        let matcher = matcher();
        let st = Val::obj()
            .with("agentBusy", true)
            .with("lastWakeReason", "history")
            .with(
                "recentMessages",
                Val::Arr(vec![line("芸汐在吗", 1.0, false)]),
            )
            .with("unread", Val::Arr(vec![line("有什么用", 10.0, false)]));
        assert!(unsolicited_send_block(&st, &matcher, "90000", "芸汐", 20.0).is_some());
        let st = Val::obj()
            .with("agentBusy", true)
            .with("lastWakeReason", "history")
            .with("unread", Val::Arr(vec![line("芸汐在吗", 10.0, false)]));
        assert!(unsolicited_send_block(&st, &matcher, "90000", "芸汐", 20.0).is_none());
    }
}
