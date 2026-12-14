// SPDX-License-Identifier: GPL-3.0-only
//! reserved2 per-session state: the object surfcore keeps in
//! `state/social-v2.json` (`getSocialV2State` / `appendSocialV2Message` /
//! `saveSocialV2State`, `src/bridge.js` 10138 / 12983 / 10348).
//!
//! Timers are not stored. Extra P4 fields (`fishWindow`, `slangWindow`,
//! `pendingWake*`, `lastWakePrompt`, `modelSeenSeqs`) live on the same object
//! and are omitted from the exported surfcore shape.

use std::collections::HashSet;

use chrono::{Datelike, TimeZone, Timelike};

use crate::constants::{CONTEXT_RECENT_LIMIT, CONTEXT_UNREAD_LIMIT, RECOMMENDED_PROBABILITY};
use crate::js::Val;
use crate::md_to_plain::{truncate_text, truncate_text_tail};
use crate::persona::RolePack;

pub const RECENT_SAVE_CAP: usize = 200;
pub const UNREAD_SAVE_CAP: usize = 100;

/// `new Date(ms).toLocaleString('zh-CN', { hour12: false })` in Asia/Shanghai.
pub fn zh_cn_datetime(ms: f64) -> String {
    let tz = chrono_tz::Asia::Shanghai;
    let Some(dt) = tz.timestamp_millis_opt(ms as i64).single() else {
        return String::new();
    };
    format!(
        "{}/{}/{} {:02}:{:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

pub fn array_of(v: &Val) -> Vec<Val> {
    v.as_array().map(|a| a.to_vec()).unwrap_or_default()
}

fn arr(v: &Val) -> Vec<Val> {
    array_of(v)
}

fn num(v: &Val) -> f64 {
    let n = v.to_number();
    if n.is_finite() { n } else { 0.0 }
}

/// `defaultWakeConfigV2` with the persona keyword list and the reserved2
/// defaults (`infinite`, so the random finite-sleep draw is not taken).
pub fn default_wake_config(pack: &RolePack) -> Val {
    let keywords: Vec<Val> = pack
        .wake
        .recommended_keywords
        .iter()
        .map(|k| Val::str(k.as_str()))
        .collect();
    Val::obj()
        .with("mode", "diving")
        .with("infinite", true)
        .with("sleepUntil", Val::Null)
        .with(
            "triggers",
            Val::obj()
                .with("atMention", true)
                .with("nameMention", true)
                .with("speakerIds", Val::Arr(vec![]))
                .with("keywords", Val::Arr(keywords))
                .with("question", true)
                .with("poke", true)
                .with("anyMessage", false)
                .with("probability", RECOMMENDED_PROBABILITY),
        )
        .with("batchWindowMs", 8000.0)
        .with("lastWakeAt", 0.0)
        .with("wakeCount", 0.0)
        .with("noActionCount", 0.0)
        .with("confirmedAt", 0.0)
        .with("confirmedBy", "default")
}

/// `getSocialV2State` initial object (timers omitted).
pub fn new_conversation(pack: &RolePack) -> Val {
    Val::obj()
        .with("wakeConfig", default_wake_config(pack))
        .with("recentMessages", Val::Arr(vec![]))
        .with("unread", Val::Arr(vec![]))
        .with("lastWakeReason", "")
        .with("lastSoftWakeAt", 0.0)
        .with("lastAiReplyAt", 0.0)
        .with("lastActionAt", 0.0)
        .with("replyCheckDueAt", 0.0)
        .with("replyCheckAnchorAt", 0.0)
        .with("replyCheckStray", 0.0)
        .with("agentToken", uuid::Uuid::new_v4().simple().to_string())
        .with("bootstrapSent", false)
        .with("wakeTimes", Val::Arr(vec![]))
        .with("sendTimes", Val::Arr(vec![]))
        .with("stickerCollectTimes", Val::Arr(vec![]))
        .with("lastIncomingAt", 0.0)
        .with("lastHistoryMessageTime", 0.0)
        .with("lastHistoryCheckedAt", 0.0)
        .with("lastHistoryCatchup", Val::Null)
        .with("preSleepWaitSatisfiedAt", 0.0)
        .with("preSleepWaitObservedAt", 0.0)
        .with("sendFailureStreak", 0.0)
        .with("wakeSuspendedUntil", 0.0)
        .with("lastSendFailureAt", 0.0)
        .with("channelGateLoggedAt", 0.0)
        .with("preSleepWaitAccumMs", 0.0)
        .with("lastUnreadSeq", 0.0)
        .with("lastReadThroughSeq", 0.0)
        .with("activeTopics", Val::Arr(vec![]))
        .with("pendingThoughts", Val::Arr(vec![]))
        .with("memberImpressions", Val::obj())
        .with("fishGuardLog", Val::Arr(vec![]))
        .with("seenForwardIds", Val::Arr(vec![]))
        .with("modelSeenSeqs", Val::Arr(vec![]))
        .with("fishWindow", Val::Arr(vec![]))
        .with("slangWindow", Val::Arr(vec![]))
        .with("materialized", false)
}

pub fn materialized(st: &Val) -> bool {
    st.get("materialized").is_true()
        || st.get("bootstrapSent").is_true()
        || !arr(st.get("recentMessages")).is_empty()
}

fn push_cap(list: &mut Vec<Val>, item: Val, cap: usize) {
    list.push(item);
    if list.len() > cap {
        let drop = list.len() - cap;
        list.drain(..drop);
    }
}

/// True when the OneBot segment array contains a normal image (not a face
/// or mall sticker). Those are the pictures the chat model can be shown.
pub fn segments_have_image(segments: &Val) -> bool {
    segments.as_array().is_some_and(|segs| {
        segs.iter()
            .any(|seg| seg.get("type").as_str() == Some("image"))
    })
}

/// Media records stored on a conversation message. `image` keeps `file`/`url`.
/// Mall stickers and QQ faces stay out of the vision attachment path.
pub fn media_from_segments(segments: &Val) -> Val {
    let Some(segs) = segments.as_array() else {
        return Val::Arr(vec![]);
    };
    let items = segs
        .iter()
        .filter_map(|seg| {
            let kind = match seg.get("type").as_str()? {
                "image" => "image",
                "mface" => "sticker",
                "face" => "face",
                _ => return None,
            };
            let data = seg.get("data");
            let mut item = Val::obj().with("kind", kind);
            if kind == "face" {
                let id = first_nonempty(&[
                    data.get("id").to_string_or_empty(),
                    data.get("faceId").to_string_or_empty(),
                ])?;
                item.set("faceId", Val::str(id));
                return Some(item);
            }
            let file = data.get("file").to_string_or_empty();
            let url = data.get("url").to_string_or_empty();
            if file.is_empty() && url.is_empty() {
                let emoji = first_nonempty(&[
                    data.get("emoji_id").to_string_or_empty(),
                    data.get("emojiId").to_string_or_empty(),
                ])?;
                item.set("emojiId", Val::str(emoji));
                return Some(item);
            }
            if !file.is_empty() {
                item.set("file", Val::str(file));
            }
            if !url.is_empty() {
                item.set("url", Val::str(url));
            }
            Some(item)
        })
        .collect();
    Val::Arr(items)
}

fn first_nonempty(values: &[String]) -> Option<String> {
    values
        .iter()
        .find(|value| !value.trim().is_empty())
        .cloned()
}

fn media_of(media: &Val) -> Vec<Val> {
    let Some(items) = media.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|m| {
            let kind = match m.get("kind").as_str() {
                Some("face") => "face",
                Some("sticker") => "sticker",
                _ => "image",
            };
            let mut item = Val::obj().with("kind", kind);
            for key in ["file", "url", "faceId", "emojiId", "subType"] {
                let v = m.get(key).to_string_or_empty();
                if !v.is_empty() {
                    item.set(key, Val::str(v));
                }
            }
            let summary = m.get("summary").to_string_or_empty();
            if !summary.is_empty() {
                item.set("summary", Val::str(summary.replace(['\r', '\n'], " ")));
            }
            let keep = if kind == "face" {
                !item.get("faceId").to_string_or_empty().is_empty()
            } else {
                !item.get("file").to_string_or_empty().is_empty()
                    || !item.get("url").to_string_or_empty().is_empty()
                    || !item.get("emojiId").to_string_or_empty().is_empty()
            };
            keep.then_some(item)
        })
        .collect()
}

/// `appendSocialV2Message` — surfcore `src/bridge.js:12983`.
#[allow(clippy::too_many_arguments)]
pub fn append_message(
    st: &mut Val,
    sender: &str,
    text: &str,
    plain: &str,
    quote_self: bool,
    is_owner: bool,
    message_id: &str,
    reply_message_id: &str,
    media: &Val,
    user_id: &str,
    forward_ids: &[String],
    fish: bool,
    owner_label: &str,
    now: f64,
    recent_limit: usize,
    unread_limit: usize,
) {
    let safe_media = media_of(media);
    let mut forwards = arr(st.get("seenForwardIds"));
    let mut seen: HashSet<String> = forwards.iter().map(Val::to_js_string).collect();
    let mut safe_forward = Vec::new();
    for fid in forward_ids {
        let fid = fid.trim();
        if fid.is_empty() {
            continue;
        }
        safe_forward.push(Val::str(fid));
        if seen.insert(fid.to_string()) {
            forwards.push(Val::str(fid));
        }
    }
    if forwards.len() > 1000 {
        let drop = forwards.len() - 1000;
        forwards.drain(..drop);
    }
    st.set("seenForwardIds", Val::Arr(forwards));
    let seq = num(st.get("lastUnreadSeq")) + 1.0;
    let plain_src = if plain.is_empty() { text } else { plain };
    let mut msg = Val::obj()
        .with("seq", seq)
        .with(
            "messageId",
            if message_id.is_empty() {
                Val::Null
            } else {
                Val::str(message_id)
            },
        )
        .with("sender", sender)
        .with(
            "userId",
            if user_id.is_empty() {
                Val::Null
            } else {
                Val::str(user_id)
            },
        )
        .with("text", truncate_text(&Val::str(text), &Val::Num(200.0)))
        .with(
            "plain",
            truncate_text(&Val::str(plain_src), &Val::Num(200.0)),
        )
        .with(
            "tail",
            truncate_text_tail(&Val::str(plain_src), &Val::Num(200.0)),
        )
        .with("quoteTargetIsSelf", quote_self)
        .with("isOwner", is_owner)
        .with("ownerLabel", if is_owner { owner_label } else { "" })
        .with("isSelf", false)
        .with("fish", fish)
        .with("media", Val::Arr(safe_media.clone()))
        .with("hasMedia", !safe_media.is_empty())
        .with("forwardIds", Val::Arr(safe_forward.clone()))
        .with("hasForward", !safe_forward.is_empty())
        .with("time", now);
    if !reply_message_id.is_empty() {
        msg.set("replyMessageId", Val::str(reply_message_id));
    }
    st.set("lastUnreadSeq", Val::Num(seq));
    st.set("lastIncomingAt", Val::Num(now));
    // 主人开口就把「主动私聊没人接」的退避清零。历史补读不走这里
    // （`append_picked` 不碰 lastIncomingAt），旧消息不会冒充新回应。
    crate::outreach::note_owner_reply(st, now);
    st.set("preSleepWaitSatisfiedAt", Val::Num(0.0));
    st.set("preSleepWaitObservedAt", Val::Num(0.0));
    st.set("preSleepWaitAccumMs", Val::Num(0.0));
    st.set("materialized", Val::Bool(true));
    let mut recent = arr(st.get("recentMessages"));
    push_cap(&mut recent, msg.clone(), recent_limit.max(1));
    st.set("recentMessages", Val::Arr(recent));
    let mut unread = arr(st.get("unread"));
    push_cap(&mut unread, msg, unread_limit.max(1));
    st.set("unread", Val::Arr(unread));
    let mut topics = arr(st.get("activeTopics"));
    let mut touched = false;
    for topic in &mut topics {
        if !topic.is_object() {
            continue;
        }
        let topic_text = topic.get("text").to_string_or_empty();
        let head: String = topic_text.chars().take(10).collect();
        let topic_hit = !head.is_empty() && plain_src.contains(&head);
        let participant_hit = topic.get("participants").as_array().is_some_and(|ps| {
            ps.iter().any(|p| {
                let s = p.to_string_or_empty();
                !s.is_empty() && plain_src.contains(&s)
            })
        });
        if topic_hit || participant_hit {
            topic.set("lastMentionAt", Val::Num(now));
            touched = true;
        }
    }
    if touched {
        st.set("activeTopics", Val::Arr(topics));
    }
}

pub fn limits() -> (usize, usize) {
    (CONTEXT_RECENT_LIMIT as usize, CONTEXT_UNREAD_LIMIT as usize)
}

fn tail(v: &Val, cap: usize) -> Val {
    let mut a = arr(v);
    if a.len() > cap {
        a = a.split_off(a.len() - cap);
    }
    Val::Arr(a)
}

fn obj_or_undef(v: &Val) -> Val {
    if v.is_object() {
        v.clone()
    } else {
        Val::Undefined
    }
}

/// The per-conversation object `saveSocialV2State` writes.
pub fn export_conversation(st: &Val) -> Val {
    let mut out = Val::obj()
        .with("wakeConfig", st.get("wakeConfig").clone())
        .with(
            "recentMessages",
            tail(st.get("recentMessages"), RECENT_SAVE_CAP),
        )
        .with("unread", tail(st.get("unread"), UNREAD_SAVE_CAP))
        .with(
            "lastWakeReason",
            st.get("lastWakeReason").to_string_or_empty(),
        )
        .with("lastSoftWakeAt", num(st.get("lastSoftWakeAt")))
        .with("lastAiReplyAt", num(st.get("lastAiReplyAt")))
        .with("lastActionAt", num(st.get("lastActionAt")))
        .with("agentToken", st.get("agentToken").to_string_or_empty())
        .with("bootstrapSent", st.get("bootstrapSent").is_true())
        .with("wakeTimes", tail(st.get("wakeTimes"), 200))
        .with("sendTimes", tail(st.get("sendTimes"), 500))
        .with("lastTypoAt", num(st.get("lastTypoAt")))
        .with("lastTypoId", st.get("lastTypoId").to_string_or_empty())
        .with(
            "stickerCollectTimes",
            tail(st.get("stickerCollectTimes"), 500),
        )
        .with("lastIncomingAt", num(st.get("lastIncomingAt")))
        .with(
            "lastHistoryMessageTime",
            num(st.get("lastHistoryMessageTime")),
        )
        .with("lastHistoryCheckedAt", num(st.get("lastHistoryCheckedAt")))
        .with(
            "lastHistoryCatchup",
            if st.get("lastHistoryCatchup").is_object() {
                st.get("lastHistoryCatchup").clone()
            } else {
                Val::Null
            },
        )
        .with(
            "preSleepWaitSatisfiedAt",
            num(st.get("preSleepWaitSatisfiedAt")),
        )
        .with(
            "preSleepWaitObservedAt",
            num(st.get("preSleepWaitObservedAt")),
        )
        .with("sendFailureStreak", num(st.get("sendFailureStreak")))
        .with("wakeSuspendedUntil", num(st.get("wakeSuspendedUntil")))
        .with("lastSendFailureAt", num(st.get("lastSendFailureAt")))
        .with("channelGateLoggedAt", num(st.get("channelGateLoggedAt")))
        .with("preSleepWaitAccumMs", num(st.get("preSleepWaitAccumMs")))
        .with("lastUnreadSeq", num(st.get("lastUnreadSeq")))
        .with("lastReadThroughSeq", num(st.get("lastReadThroughSeq")))
        .with("activeTopics", tail(st.get("activeTopics"), 50))
        .with("pendingThoughts", tail(st.get("pendingThoughts"), 50))
        .with(
            "memberImpressions",
            if st.get("memberImpressions").is_object() {
                st.get("memberImpressions").clone()
            } else {
                Val::obj()
            },
        );
    let closure = obj_or_undef(st.get("closure"));
    if !closure.is_undefined() {
        out.set("closure", closure);
    }
    for key in ["fishGuard", "fishGuardBypass", "lastFishGuard"] {
        let v = obj_or_undef(st.get(key));
        if !v.is_undefined() {
            out.set(key, v);
        }
    }
    out.set("fishGuardLog", tail(st.get("fishGuardLog"), 30));
    out.set("seenForwardIds", tail(st.get("seenForwardIds"), 1000));
    out
}

/// `{ paused, conversations }` — surfcore `state/social-v2.json`.
pub fn export_social_v2(paused: bool, conversations: &[(String, Val)]) -> Val {
    let mut convs = Val::obj();
    for (key, st) in conversations {
        if !materialized(st) {
            continue;
        }
        convs.set(key, export_conversation(st));
    }
    Val::obj()
        .with("paused", paused)
        .with("conversations", convs)
}

/// Pretty JSON + trailing newline, the way `atomicWriteJson` writes the file.
pub fn pretty_json(v: &Val) -> String {
    format!("{}\n", crate::memory_card::json_pretty_string(v))
}
