// SPDX-License-Identifier: GPL-3.0-only
//! History catch-up selection. Port of surfcore `src/history-catchup.js`
//! (59ec306). No network: the caller fetches OneBot history, then this module
//! drops anything at or before the watermark, already stored, blocked, or
//! outside the age window.

use crate::constants::{
    CONTEXT_RECENT_LIMIT, CONTEXT_UNREAD_LIMIT, HISTORY_LIMIT, HISTORY_MAX_AGE_MINUTES,
};
use crate::js::{self, Val};
use crate::md_to_plain::{truncate_text, truncate_text_tail};
use crate::memory_card::iso;
use crate::qq_port::reply_message_id;

const TOLERANCE_MS: f64 = 5_000.0;
const FUTURE_TOLERANCE_MS: f64 = 120_000.0;

#[derive(Clone, Debug)]
pub struct HistoryConfig {
    pub enabled: bool,
    pub limit: f64,
    pub max_age_minutes: f64,
    pub wake: bool,
    pub include_private: bool,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            limit: HISTORY_LIMIT,
            max_age_minutes: HISTORY_MAX_AGE_MINUTES,
            wake: true,
            include_private: true,
        }
    }
}

impl HistoryConfig {
    pub fn max_age_ms(&self) -> f64 {
        self.max_age_minutes.max(1.0) * 60_000.0
    }
}

/// `normalizeHistoryConfig` — surfcore `src/history-catchup.js:39`.
pub fn normalize_history_config(raw: &Val) -> HistoryConfig {
    let source = if raw.is_object() {
        raw.clone()
    } else {
        Val::obj()
    };
    let limit = clamp_int(source.get("limit"), HISTORY_LIMIT, 1.0, 100.0);
    let age = clamp_int(
        source.get("maxAgeMinutes"),
        HISTORY_MAX_AGE_MINUTES,
        1.0,
        10_080.0,
    );
    HistoryConfig {
        enabled: bool_or(source.get("enabled"), true),
        limit,
        max_age_minutes: age,
        wake: bool_or(source.get("wake"), true),
        include_private: bool_or(source.get("includePrivate"), true),
    }
}

fn bool_or(value: &Val, fallback: bool) -> bool {
    match value {
        Val::Bool(v) => *v,
        _ => fallback,
    }
}

fn clamp_int(value: &Val, fallback: f64, min: f64, max: f64) -> f64 {
    let n = value.to_number();
    if !n.is_finite() {
        return fallback;
    }
    js::round(n).clamp(min, max)
}

/// `historyWatermark` — surfcore `src/history-catchup.js:63`.
pub fn history_watermark(state: &Val, now: f64, max_age_ms: f64) -> f64 {
    let window = if max_age_ms.is_finite() && max_age_ms > 0.0 {
        max_age_ms
    } else {
        HISTORY_MAX_AGE_MINUTES * 60_000.0
    };
    let floor = now - window;
    let mut watermark = floor;
    let mut consider = |value: &Val| {
        let n = value.to_number();
        if n.is_finite() && n > watermark {
            watermark = n;
        }
    };
    consider(state.get("lastIncomingAt"));
    consider(state.get("lastHistoryMessageTime"));
    if let Some(recent) = state.get("recentMessages").as_array() {
        for message in recent {
            if message.is_object() {
                consider(message.get("time"));
            }
        }
    }
    (watermark - TOLERANCE_MS).max(floor)
}

/// `selectMissedHistory` — surfcore `src/history-catchup.js:88`.
pub fn select_missed_history(
    candidates: &[Val],
    watermark: f64,
    now: f64,
    max_age_ms: f64,
    limit: f64,
    existing_ids: &[String],
    blocked_users: &[String],
) -> Vec<Val> {
    let window = if max_age_ms.is_finite() && max_age_ms > 0.0 {
        max_age_ms
    } else {
        HISTORY_MAX_AGE_MINUTES * 60_000.0
    };
    let floor = watermark.max(now - window);
    let ceiling = now + FUTURE_TOLERANCE_MS;
    let mut seen: std::collections::HashSet<String> = existing_ids.iter().cloned().collect();
    let mut picked = Vec::new();
    for candidate in candidates {
        if !candidate.is_object() {
            continue;
        }
        let id = candidate.get("messageId").to_string_or_empty();
        let id = id.trim().to_string();
        if id.is_empty() || seen.contains(&id) {
            continue;
        }
        let time = candidate.get("time").to_number();
        if !time.is_finite() || time <= 0.0 || time < floor || time > ceiling {
            continue;
        }
        let user = candidate.get("userId").to_string_or_empty();
        if !user.is_empty() && blocked_users.iter().any(|blocked| blocked == &user) {
            continue;
        }
        seen.insert(id);
        picked.push(candidate.clone());
    }
    picked.sort_by(|a, b| {
        a.get("time")
            .to_number()
            .partial_cmp(&b.get("time").to_number())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let cap = clamp_int(&Val::Num(limit), HISTORY_LIMIT, 1.0, 100.0) as usize;
    if picked.len() > cap {
        let drop = picked.len() - cap;
        picked.drain(..drop);
    }
    picked
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HistorySummary {
    pub incoming: f64,
    pub self_count: f64,
    pub total: f64,
}

/// `summarizeHistoryCatchup` — surfcore `src/history-catchup.js:120`.
pub fn summarize_history(messages: &[Val]) -> HistorySummary {
    let mut incoming = 0.0;
    let mut self_count = 0.0;
    for message in messages {
        if !message.is_object() {
            continue;
        }
        if message.get("isSelf").is_true() {
            self_count += 1.0;
        } else {
            incoming += 1.0;
        }
    }
    HistorySummary {
        incoming,
        self_count,
        total: incoming + self_count,
    }
}

/// Message ids of self-authored history lines. The caller joins these against
/// the outbound ledger; a self id that the bot did not send is not her voice.
pub fn self_message_ids(raw: &Val, self_id: &str, owner_qq: &str) -> Vec<String> {
    onebot_messages(raw)
        .iter()
        .filter_map(|item| candidate_from_onebot(item, self_id, owner_qq))
        .filter(|candidate| candidate.get("isSelf").is_true())
        .map(|candidate| candidate.get("messageId").to_string_or_empty())
        .filter(|id| !id.is_empty())
        .collect()
}

/// OneBot history item → the candidate shape `select_missed_history` expects.
/// `time` from OneBot is unix seconds.
pub fn candidate_from_onebot(raw: &Val, self_id: &str, owner_qq: &str) -> Option<Val> {
    if !raw.is_object() {
        return None;
    }
    let message_id = {
        let id = raw.get("message_id").to_string_or_empty();
        let id = if id.is_empty() {
            raw.get("real_id").to_string_or_empty()
        } else {
            id
        };
        id.trim().to_string()
    };
    if message_id.is_empty() {
        return None;
    }
    let seconds = raw.get("time").to_number();
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let time = if seconds < 1.0e12 {
        seconds * 1000.0
    } else {
        seconds
    };
    let sender = raw.get("sender");
    let user_id = {
        let from_sender = sender.get("user_id").to_string_or_empty();
        if from_sender.is_empty() {
            raw.get("user_id").to_string_or_empty()
        } else {
            from_sender
        }
    };
    let user_id = user_id.trim().to_string();
    let is_self = !self_id.is_empty() && user_id == self_id;
    let is_owner = !owner_qq.is_empty() && user_id == owner_qq;
    let name = {
        let card = sender.get("card").to_string_or_empty();
        let nick = sender.get("nickname").to_string_or_empty();
        if is_self {
            "我".to_string()
        } else if !card.trim().is_empty() {
            card.trim().to_string()
        } else if !nick.trim().is_empty() {
            nick.trim().to_string()
        } else if !user_id.is_empty() {
            user_id.clone()
        } else {
            "未知".to_string()
        }
    };
    let text = segment_text(raw.get("message"));
    let text = if text.is_empty() {
        "[消息]".to_string()
    } else {
        text
    };
    let mut candidate = Val::obj()
        .with("messageId", message_id)
        .with("time", time)
        .with("userId", user_id)
        .with("sender", name)
        .with("text", text)
        .with("isSelf", is_self)
        .with("isOwner", is_owner);
    if let Some(reply) = reply_message_id(raw.get("message")) {
        candidate.set("replyMessageId", Val::str(reply.to_string()));
    }
    if crate::pacing::segment_mentions_self(raw.get("message"), self_id) {
        candidate.set("atSelf", Val::Bool(true));
    }
    Some(candidate)
}

fn segment_text(message: &Val) -> String {
    if let Some(text) = message.as_str() {
        return text.trim().to_string();
    }
    let Some(segments) = message.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for segment in segments {
        if segment.get("type").as_str() == Some("text") {
            out.push_str(&segment.get("data").get("text").to_string_or_empty());
        }
    }
    out.trim().to_string()
}

/// Fold picked history rows into a conversation. Own messages stay out of
/// unread. `lastIncomingAt` is left alone so a catch-up does not look like
/// someone just spoke.
pub fn append_picked(
    st: &mut Val,
    picked: &[Val],
    candidates: &[Val],
    now: f64,
    trigger: &str,
    fetched: f64,
    owner_qq: &str,
) -> HistorySummary {
    let summary = summarize_history(picked);
    let recent_limit = CONTEXT_RECENT_LIMIT.max(1.0) as usize;
    let unread_limit = CONTEXT_UNREAD_LIMIT.max(1.0) as usize;
    for candidate in picked {
        let is_self = candidate.get("isSelf").is_true();
        let is_owner = candidate.get("isOwner").is_true();
        let text = truncate_text(candidate.get("text"), &Val::Num(200.0));
        let plain = truncate_text(candidate.get("text"), &Val::Num(200.0));
        let tail = truncate_text_tail(candidate.get("text"), &Val::Num(200.0));
        let mut msg = Val::obj()
            .with("messageId", candidate.get("messageId").to_string_or_empty())
            .with("sender", candidate.get("sender").to_string_or_empty())
            .with("userId", candidate.get("userId").to_string_or_empty())
            .with("text", text)
            .with("plain", plain)
            .with("tail", tail)
            .with("quoteTargetIsSelf", false)
            .with("atSelf", candidate.get("atSelf").is_true())
            .with("isOwner", is_owner)
            .with(
                "ownerLabel",
                if is_owner {
                    crate::admin_identity::owner_tag(
                        owner_qq,
                        &candidate.get("userId").to_string_or_empty(),
                    )
                } else {
                    ""
                },
            )
            .with("isSelf", is_self)
            .with("origin", candidate.get("origin").to_string_or_empty())
            .with(
                "identityUncertain",
                candidate.get("identityUncertain").is_true(),
            )
            .with("history", true)
            .with("fish", candidate.get("fish").is_true())
            .with("media", Val::Arr(vec![]))
            .with("hasMedia", false)
            .with("forwardIds", Val::Arr(vec![]))
            .with("hasForward", false)
            .with("time", candidate.get("time").to_number());
        let reply = candidate.get("replyMessageId").to_string_or_empty();
        if !reply.is_empty() {
            msg.set("replyMessageId", Val::str(reply));
        }
        let mut recent = array(st.get("recentMessages"));
        if is_self {
            msg.set("seq", Val::Null);
            recent.push(msg);
        } else {
            let seq = st.get("lastUnreadSeq").to_number() + 1.0;
            st.set("lastUnreadSeq", Val::Num(seq));
            msg.set("seq", Val::Num(seq));
            recent.push(msg.clone());
            let mut unread = array(st.get("unread"));
            unread.push(msg);
            if unread.len() > unread_limit {
                let drop = unread.len() - unread_limit;
                unread.drain(..drop);
            }
            st.set("unread", Val::Arr(unread));
        }
        if recent.len() > recent_limit {
            let drop = recent.len() - recent_limit;
            recent.drain(..drop);
        }
        st.set("recentMessages", Val::Arr(recent));
    }
    let mut newest = st.get("lastHistoryMessageTime").to_number();
    if !newest.is_finite() {
        newest = 0.0;
    }
    for item in candidates {
        let time = item.get("time").to_number();
        if time > 0.0 && time <= now && time > newest {
            newest = time;
        }
    }
    st.set("lastHistoryMessageTime", Val::Num(newest));
    st.set("lastHistoryCheckedAt", Val::Num(now));
    st.set(
        "lastHistoryCatchup",
        Val::obj()
            .with("at", iso(now))
            .with("trigger", trigger)
            .with("fetched", fetched)
            .with("incoming", summary.incoming)
            .with("self", summary.self_count)
            .with("total", summary.total),
    );
    summary
}

fn array(value: &Val) -> Vec<Val> {
    value
        .as_array()
        .map(|items| items.to_vec())
        .unwrap_or_default()
}

/// Messages array, or `{ messages: [...] }`.
pub fn onebot_messages(raw: &Val) -> Vec<Val> {
    if let Some(items) = raw.as_array() {
        return items.to_vec();
    }
    raw.get("messages")
        .as_array()
        .map(|items| items.to_vec())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermark_keeps_a_few_seconds_of_overlap() {
        let state = Val::obj()
            .with("lastIncomingAt", 10_000.0)
            .with("recentMessages", Val::Arr(vec![]));
        let mark = history_watermark(&state, 20_000.0, 60_000.0);
        assert_eq!(mark, 5_000.0);
    }

    #[test]
    fn candidate_keeps_reply_message_id_from_segments() {
        let raw = Val::from_json(&serde_json::json!({
            "message_id": 55,
            "time": 1_700_000_000,
            "sender": {"user_id": 2, "nickname": "乙"},
            "message": [
                {"type": "reply", "data": {"id": "88"}},
                {"type": "text", "data": {"text": "老实交代"}}
            ]
        }));
        let cand = candidate_from_onebot(&raw, "1", "9").unwrap();
        assert_eq!(cand.get("replyMessageId").as_str(), Some("88"));
        assert_eq!(cand.get("text").as_str(), Some("老实交代"));
    }

    #[test]
    fn select_drops_old_duplicate_and_blocked() {
        let candidates = [
            Val::obj()
                .with("messageId", "old")
                .with("time", 1_000.0)
                .with("userId", "1"),
            Val::obj()
                .with("messageId", "seen")
                .with("time", 9_000.0)
                .with("userId", "1"),
            Val::obj()
                .with("messageId", "blocked")
                .with("time", 9_000.0)
                .with("userId", "9"),
            Val::obj()
                .with("messageId", "new")
                .with("time", 9_000.0)
                .with("userId", "2")
                .with("isSelf", false),
        ];
        let picked = select_missed_history(
            &candidates,
            5_000.0,
            10_000.0,
            60_000.0,
            30.0,
            &["seen".into()],
            &["9".into()],
        );
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].get("messageId").as_str(), Some("new"));
    }
}
