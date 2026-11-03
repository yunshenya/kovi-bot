// SPDX-License-Identifier: GPL-3.0-only
//! M22 one-shot context snapshot (unread / recent / social / active members in
//! one read, truncated, with refs back to message detail). Port of surfcore
//! `src/context-snapshot.js` (59ec306).

use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::js::{self, Val};
use crate::rng::Rng;

/// surfcore `src/context-snapshot.js:9`.
pub const SNAPSHOT_VERSION: f64 = 1.0;
/// `DEFAULT_SNAPSHOT_CAPS` — surfcore `src/context-snapshot.js:11-16`.
pub const DEFAULT_CAP_UNREAD: f64 = 12.0;
pub const DEFAULT_CAP_RECENT: f64 = 10.0;
pub const DEFAULT_CAP_ACTIVE_MEMBERS: f64 = 8.0;
pub const DEFAULT_CAP_TEXT_CHARS: f64 = 200.0;
/// Sections a snapshot can include. surfcore `src/context-snapshot.js:64`.
pub const SNAPSHOT_SECTIONS: [&str; 4] = ["unread", "recent", "social", "activeMembers"];

static WS_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\s+", "g"));

fn clamp_int(v: &Val, fallback: f64, min: f64, max: f64) -> f64 {
    let n = js::round(v.to_number());
    if !n.is_finite() {
        return fallback;
    }
    n.max(min).min(max)
}

fn text_of(m: &Val) -> String {
    let raw = m
        .get("plain")
        .or(m.get("text"))
        .or(m.get("tail"))
        .to_string_or_empty();
    js::trim(&js::replace_all(&WS_RE, &raw, " ")).to_string()
}

fn message_item(m: &Val, text_chars: f64) -> Val {
    let text = text_of(m);
    let limit = text_chars as usize;
    let mut flags = Vec::new();
    if m.get("quoteTargetIsSelf").truthy() {
        flags.push(Val::str("quoteSelf"));
    }
    if m.get("media").as_array().is_some_and(|a| !a.is_empty()) {
        flags.push(Val::str("media"));
    }
    if m.get("hasMedia").truthy() {
        flags.push(Val::str("media"));
    }
    let seq = m.get("seq");
    let mut item = Val::obj()
        .with(
            "seq",
            if js::is_safe_integer(seq) {
                seq.clone()
            } else {
                Val::Null
            },
        )
        .with(
            "messageId",
            if m.get("messageId").truthy() {
                m.get("messageId").to_js_string()
            } else {
                String::new()
            },
        )
        .with(
            "at",
            js::or_num(
                js::or_num(m.get("time").to_number(), m.get("at").to_number()),
                0.0,
            ),
        )
        .with(
            "sender",
            m.get("sender").or(m.get("user_id")).to_string_or_empty(),
        )
        .with("text", js::slice16(&text, 0, limit))
        .with("textTruncated", js::len16(&text) as f64 > text_chars)
        .with("isSelf", m.get("isSelf").is_true())
        .with("isOwner", m.get("isOwner").is_true())
        .with("flags", Val::Arr(flags));
    let reply = m.get("replyMessageId").to_string_or_empty();
    if !reply.is_empty() {
        item.set("replyMessageId", Val::str(reply));
    }
    let quoted_text = m.get("quotedText").to_string_or_empty();
    if !quoted_text.is_empty() {
        item.set("quotedText", Val::str(js::slice16(&quoted_text, 0, limit)));
    }
    let quoted_sender = m.get("quotedSender").to_string_or_empty();
    if !quoted_sender.is_empty() {
        item.set("quotedSender", Val::str(quoted_sender));
    }
    item
}

fn tail<T>(v: &[T], n: usize) -> &[T] {
    &v[v.len().saturating_sub(n)..]
}

fn truncation_ref(seq: &Val) -> Val {
    Val::obj()
        .with("type", "message")
        .with("seq", seq.clone())
        .with("detailTool", "qq_get_message_detail")
        .with("reason", "textTruncated")
}

/// `buildContextSnapshot` — surfcore `src/context-snapshot.js:56`.
///
/// `st` is the per-session social state (loosely shaped, as persisted);
/// `include` an optional list of sections; `caps` optional caps; the result
/// is the JSON object handed to the model.
pub fn build_context_snapshot(
    key: &Val,
    st: &Val,
    include: &Val,
    caps: &Val,
    after_seq: &Val,
    now: f64,
    rng: &mut dyn Rng,
) -> Val {
    let c_unread = clamp_int(caps.get("unread"), DEFAULT_CAP_UNREAD, 1.0, 100.0);
    let c_recent = clamp_int(caps.get("recent"), DEFAULT_CAP_RECENT, 1.0, 100.0);
    let c_members = clamp_int(
        caps.get("activeMembers"),
        DEFAULT_CAP_ACTIVE_MEMBERS,
        1.0,
        50.0,
    );
    let c_text = clamp_int(caps.get("textChars"), DEFAULT_CAP_TEXT_CHARS, 40.0, 2000.0);
    let wanted: Vec<&str> = match include.as_array() {
        Some(list) if !list.is_empty() => SNAPSHOT_SECTIONS
            .iter()
            .copied()
            .filter(|s| list.iter().any(|x| x.as_str() == Some(s)))
            .collect(),
        _ => SNAPSHOT_SECTIONS.to_vec(),
    };
    let after = after_seq.to_number();
    let unread_all: Vec<&Val> = st
        .get("unread")
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter(|m| m.truthy() && !m.get("isSelf").truthy())
        .collect();
    let unread_filtered: Vec<&Val> = if after > 0.0 {
        unread_all
            .iter()
            .copied()
            .filter(|m| m.get("seq").to_number() > after)
            .collect()
    } else {
        unread_all.clone()
    };
    let unread_slice = tail(&unread_filtered, c_unread as usize);
    let unread_items: Vec<Val> = unread_slice
        .iter()
        .map(|m| message_item(m, c_text))
        .collect();
    let next_after_seq = match unread_slice.last() {
        Some(last) if js::is_safe_integer(last.get("seq")) => last.get("seq").clone(),
        _ => Val::Num(js::or_num(after, 0.0)),
    };
    let unread = Val::obj()
        .with("items", Val::Arr(unread_items.clone()))
        .with("total", unread_filtered.len())
        .with("truncated", unread_filtered.len() > unread_slice.len())
        .with("nextAfterSeq", next_after_seq);

    let recent_all: Vec<&Val> = st
        .get("recentMessages")
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter(|m| m.truthy())
        .collect();
    let recent_slice = tail(&recent_all, c_recent as usize);
    let recent_items: Vec<Val> = recent_slice
        .iter()
        .map(|m| message_item(m, c_text))
        .collect();
    let recent = Val::obj()
        .with("items", Val::Arr(recent_items.clone()))
        .with("total", recent_all.len())
        .with("truncated", recent_all.len() > recent_slice.len());

    let mut counts: Vec<(String, f64)> = Vec::new();
    for m in tail(&recent_all, 100) {
        if !m.truthy() || m.get("isSelf").truthy() {
            continue;
        }
        let name = js::trim(&m.get("sender").or(m.get("user_id")).to_string_or_empty()).to_string();
        if name.is_empty() {
            continue;
        }
        match counts.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 += 1.0,
            None => counts.push((name, 1.0)),
        }
    }
    counts.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let active_members: Vec<Val> = counts
        .into_iter()
        .take(c_members as usize)
        .map(|(name, count)| Val::obj().with("name", name).with("count", count))
        .collect();

    let radix = js::to_radix36(rng.random());
    let snapshot_id = format!(
        "snap_{}_{}",
        js::num_to_string(now),
        js::slice16(&radix, 2, 8)
    );

    let closure = st.get("closure");
    let closure_val = if closure.truthy() {
        let s = |k: &str| {
            let v = closure.get(k);
            if v.truthy() {
                v.to_js_string()
            } else {
                String::new()
            }
        };
        Val::obj()
            .with("at", js::or_num(closure.get("at").to_number(), 0.0))
            .with("reason", s("reason"))
            .with("summary", js::slice16(&s("summary"), 0, 200))
            .with("nextOpening", js::slice16(&s("nextOpening"), 0, 120))
    } else {
        Val::Null
    };
    let wake = st.get("wakeConfig");
    let wake_val = if wake.truthy() {
        let mode = wake.get("mode");
        let sleep = wake.get("sleepUntil");
        Val::obj()
            .with(
                "mode",
                if mode.truthy() {
                    mode.to_js_string()
                } else {
                    String::new()
                },
            )
            .with("infinite", !wake.get("infinite").is_false())
            .with(
                "sleepUntil",
                if sleep.truthy() {
                    sleep.clone()
                } else {
                    Val::Null
                },
            )
            .with("triggers", wake.get("triggers").or(&Val::obj()).clone())
    } else {
        Val::Null
    };
    let reason = st.get("lastWakeReason");
    let social = Val::obj()
        .with(
            "lastWakeReason",
            if reason.truthy() {
                reason.to_js_string()
            } else {
                String::new()
            },
        )
        .with(
            "lastAiReplyAt",
            js::or_num(st.get("lastAiReplyAt").to_number(), 0.0),
        )
        .with(
            "lastActionAt",
            js::or_num(st.get("lastActionAt").to_number(), 0.0),
        )
        .with("unreadCount", unread_all.len())
        .with("recents", recent_all.len())
        .with("closure", closure_val)
        .with("wake", wake_val);

    let mut refs: Vec<Val> = Vec::new();
    for item in &unread_items {
        if item.get("textTruncated").is_true() {
            refs.push(truncation_ref(item.get("seq")));
        }
    }
    for item in &recent_items {
        if item.get("textTruncated").is_true()
            && !refs.iter().any(|r| r.get("seq").strict_eq(item.get("seq")))
        {
            refs.push(truncation_ref(item.get("seq")));
        }
    }
    let caps_out = Val::obj()
        .with("unread", c_unread)
        .with("recent", c_recent)
        .with("activeMembers", c_members)
        .with("textChars", c_text);
    let counts_out = Val::obj()
        .with("unread", unread_all.len())
        .with("unreadAfterSeq", unread_filtered.len())
        .with("recent", recent_all.len())
        .with("activeMembers", active_members.len());
    let mut out = Val::obj()
        .with("ok", true)
        .with("version", SNAPSHOT_VERSION)
        .with("snapshotId", snapshot_id)
        .with("key", key.clone())
        .with("fetchedAt", now)
        .with("caps", caps_out)
        .with("counts", counts_out)
        .with("refs", Val::Arr(refs));
    for section in wanted {
        let v = match section {
            "unread" => unread.clone(),
            "recent" => recent.clone(),
            "social" => social.clone(),
            _ => Val::Arr(active_members.clone()),
        };
        out.set(section, v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeqRng;

    #[test]
    fn truncates_and_refs() {
        let long = "字".repeat(50);
        let st = Val::obj().with(
            "unread",
            Val::Arr(vec![
                Val::obj()
                    .with("seq", 7.0)
                    .with("plain", long.as_str())
                    .with("sender", "甲"),
            ]),
        );
        let caps = Val::obj().with("textChars", 40.0);
        let mut rng = SeqRng::new(vec![0.5]);
        let out = build_context_snapshot(
            &Val::str("group:1"),
            &st,
            &Val::Null,
            &caps,
            &Val::Num(0.0),
            1000.0,
            &mut rng,
        );
        assert_eq!(out.get("refs").as_array().unwrap().len(), 1);
        assert_eq!(out.get("unread").get("nextAfterSeq"), &Val::Num(7.0));
        assert_eq!(out.get("snapshotId").as_str(), Some("snap_1000_i"));
    }
}
