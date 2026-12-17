// SPDX-License-Identifier: GPL-3.0-only
//! Drain one held outbound item through [`crate::qq_port::QqPort::deliver`].
//!
//! surfcore records `sendTimes`, `recentMessages`, and `lastAiReplyAt` only
//! after OneBot accepts the send (`sendMessagesV2` / `recordSentMessagesV2`,
//! `src/bridge.js` 9723 / 13102). A failed part stays unsent: the reservation
//! in `heldSendTimes` is rolled back, `lastSendFailed` is set, and a channel
//! failure bumps `sendFailureStreak` (3 → `wakeSuspendedUntil` + 30 min,
//! `noteSendFailure` at `src/bridge.js:4002`). Nothing here retries an
//! indeterminate receipt — surfcore does not retry a timed-out `onebotSend`,
//! and a second try could duplicate a message that already landed.

use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::constants::{CONTEXT_RECENT_LIMIT, SEND_CHANNEL_SUSPEND_MS};
use crate::inbound::Host;
use crate::js::Val;
use crate::md_to_plain::truncate_text;
use crate::memory_card::iso;
use crate::qq_port::{DeliverResult, Outbound, QqPort};
use crate::send::{single_line_for_qq, strip_history_markers};
use crate::tools;

mod correction;
mod deferred;
pub use correction::{Correction, CorrectionResult};
pub use deferred::{DeliveryReceipt, PendingDelivery};

#[derive(Clone, Debug)]
pub enum DrainEffect {
    /// The port does not send. The held item is unchanged.
    Unchanged,
    Sent {
        count: f64,
        ids: Vec<Option<i64>>,
    },
    Failed {
        error: String,
        sent: f64,
    },
}

/// Drain the newest `held` send/poke/sticker on `key`. Older held rows and
/// non-send kinds (collect-sticker, questions) stay where they are.
pub async fn drain_latest<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    key: &str,
    now: f64,
) -> DrainEffect {
    let Some(item) = latest_held(host, key) else {
        return DrainEffect::Unchanged;
    };
    match item.get("kind").as_str() {
        Some("send") => drain_texts(host, qq, key, &item, now).await,
        Some("poke") => drain_poke(host, qq, key, &item, now).await,
        Some("sticker") => drain_sticker(host, qq, key, &item, now).await,
        Some("image") => drain_image(host, qq, key, &item, now).await,
        Some("voice") => drain_voice(host, qq, key, &item, now).await,
        _ => DrainEffect::Unchanged,
    }
}

pub fn into_tool(
    effect: DrainEffect,
    key: &str,
    queued: f64,
    held: tools::ToolOutcome,
) -> tools::ToolOutcome {
    match effect {
        DrainEffect::Unchanged => held,
        DrainEffect::Sent { count, ids } => {
            let mut value = Val::obj()
                .with("ok", true)
                .with("held", false)
                .with("key", key)
                .with("sent", count)
                .with("failed", (queued - count).max(0.0))
                .with(
                    "messageIds",
                    Val::Arr(
                        ids.into_iter()
                            .map(|id| match id {
                                Some(id) => Val::str(id.to_string()),
                                None => Val::Null,
                            })
                            .collect(),
                    ),
                );
            if queued >= 3.0 {
                value.set(
                    "hint",
                    Val::str("你已经连发了多条，确认是必要的吗？真人很少一口气补完。"),
                );
            }
            tools::ToolOutcome::from_parts(value, false, false, false)
        }
        DrainEffect::Failed { error, sent } => {
            let value = Val::obj()
                .with("ok", false)
                .with("error", error)
                .with("held", true)
                .with("key", key)
                .with("sent", sent)
                .with("failed", (queued - sent).max(0.0));
            tools::ToolOutcome::from_parts(value, true, true, false)
        }
    }
}

fn latest_held(host: &Host, key: &str) -> Option<Val> {
    let st = host.conversations.get(key)?;
    let queued = st.get("heldOutbound").as_array()?;
    let item = queued.last()?.clone();
    (item.get("status").as_str() == Some("held")).then_some(item)
}

async fn drain_texts<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    key: &str,
    item: &Val,
    now: f64,
) -> DrainEffect {
    let messages: Vec<String> = item
        .get("messages")
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|m| m.to_string_or_empty())
                .filter(|m| !m.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if messages.is_empty() {
        return DrainEffect::Unchanged;
    }
    let reply = nonempty(item.get("replyToMessageId"));
    let at = nonempty(item.get("atUserId"));
    // delays[0] 是第二条前的间隔，首条只需等待自己的打字时间。
    let gaps = item
        .get("delays")
        .as_array()
        .unwrap_or_default()
        .iter()
        .map(Val::to_number);
    let mut gaps = std::iter::once(0.0).chain(gaps);
    let user_id = private_user(key);
    let instant_outbound = host.cfg.instant_outbound;
    let started = Instant::now();
    let mut sent_ids = Vec::new();
    let mut failed = Vec::new();
    let mut first_error = None;
    for (index, text) in messages.iter().enumerate() {
        // 气泡里不能留换行：模型写空行时 QQ 会渲染成一大段空白，看起来像消息断了。
        // surfcore 的 `singleLineForQQ` 就是干这个的，移植时函数搬过来了、发送路径却没接上。
        let clean = tools::redact(host, &single_line_for_qq(&Val::str(text)));
        let gap = gaps.next().filter(|ms| ms.is_finite()).unwrap_or_default();
        pace_text(host, qq, user_id, &clean, gap).await;
        let receipt = qq
            .deliver(&Outbound::Text {
                key: key.to_string(),
                text: clean.clone(),
                reply_to: if index == 0 { reply.clone() } else { None },
                at_user: if index == 0 { at.clone() } else { None },
            })
            .await;
        let sent_at = if instant_outbound {
            now
        } else {
            now + started.elapsed().as_secs_f64() * 1000.0
        };
        let msg_time = if instant_outbound {
            now + index as f64 * 1000.0
        } else {
            sent_at
        };
        match receipt {
            DeliverResult::Unsupported if sent_ids.is_empty() && first_error.is_none() => {
                return DrainEffect::Unchanged;
            }
            DeliverResult::Unsupported => {
                let error = "出站端口不再接收".to_string();
                fail_one(host, key, "send", &error, sent_at);
                if first_error.is_none() {
                    first_error = Some(error);
                }
                failed.push(text.clone());
            }
            DeliverResult::Sent { message_id } => {
                commit_text(host, key, &clean, message_id, sent_at, msg_time, None);
                note_success(host, key);
                audit(host, key, "send", "sent", "", message_id, sent_at);
                sent_ids.push(message_id);
            }
            DeliverResult::Failed { error } => {
                fail_one(host, key, "send", &error, sent_at);
                if first_error.is_none() {
                    first_error = Some(error);
                }
                failed.push(text.clone());
            }
        }
    }
    rewrite_send_item(host, key, item, &failed, first_error.as_deref(), &sent_ids);
    match first_error {
        Some(error) => DrainEffect::Failed {
            error,
            sent: sent_ids.len() as f64,
        },
        None => DrainEffect::Sent {
            count: sent_ids.len() as f64,
            ids: sent_ids,
        },
    }
}

async fn drain_poke<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    key: &str,
    item: &Val,
    now: f64,
) -> DrainEffect {
    let target = item.get("targetUserId").to_string_or_empty();
    let text = item
        .get("messages")
        .as_array()
        .and_then(|items| items.first())
        .map(Val::to_string_or_empty)
        .unwrap_or_else(|| {
            if key.starts_with("group:") {
                format!("[拍一拍] 我拍了拍 {target}")
            } else {
                "[拍一拍] 我拍了拍你".into()
            }
        });
    let receipt = qq
        .deliver(&Outbound::Poke {
            key: key.to_string(),
            target_user_id: target.clone(),
        })
        .await;
    match receipt {
        DeliverResult::Unsupported => DrainEffect::Unchanged,
        DeliverResult::Sent { message_id } => {
            let (kind, id) = split_key(key);
            let extra = Val::obj().with("kind", "poke").with(
                "poke",
                Val::obj()
                    .with(
                        "targetId",
                        if target.is_empty() {
                            id.clone()
                        } else {
                            target
                        },
                    )
                    .with("targetIsSelf", false)
                    .with(
                        "groupId",
                        if kind == "group" {
                            Val::str(id)
                        } else {
                            Val::Null
                        },
                    ),
            );
            commit_text(host, key, &text, message_id, now, now, Some(extra));
            note_success(host, key);
            audit(host, key, "poke", "sent", "", message_id, now);
            rewrite_status(host, key, "sent", None, &[message_id]);
            DrainEffect::Sent {
                count: 1.0,
                ids: vec![message_id],
            }
        }
        DeliverResult::Failed { error } => {
            fail_one(host, key, "poke", &error, now);
            rewrite_status(host, key, "held", Some(&error), &[]);
            DrainEffect::Failed { error, sent: 0.0 }
        }
    }
}

/// 发送成功后记一次使用，供排序去重（`useCount` 加分、`lastUsedAt` 降权）。
fn note_sticker_used(host: &mut Host, sticker_id: &str, now: f64) {
    let needle = sticker_id.trim().trim_start_matches('#').to_string();
    let Some(index) = host.stickers.iter().position(|sticker| {
        sticker.get("id").to_string_or_empty() == sticker_id.trim()
            || sticker.get("no").to_js_string() == needle
            || format!("#{:02}", sticker.get("no").to_number() as i64) == sticker_id.trim()
    }) else {
        return;
    };
    let entry = &mut host.stickers[index];
    let used = entry.get("useCount").to_number();
    let used = if used.is_finite() { used } else { 0.0 };
    entry.set("useCount", Val::Num(used + 1.0));
    entry.set("lastUsedAt", Val::Num(now));
    host.stickers_dirty = true;
}

/// 发一张表情的共用实现：解析图片、投递、成功时落历史并记一次使用。
///
/// 只做「发」这一件事，状态改写留给调用方——单独发表情与「文字 + 表情」一次
/// 发完（`drain_texts` 尾部）走的都是它。
async fn send_sticker_once<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    key: &str,
    sticker_id: &str,
    reply_to: Option<String>,
    now: f64,
) -> StickerSend {
    let (image_base64, image_url, label) = sticker_payload(host, sticker_id);
    if image_base64.is_none() && image_url.is_none() {
        return StickerSend::Failed(format!("表情 {sticker_id} 没有可发送的图片"));
    }
    if !host.cfg.instant_outbound {
        let pause = 800.0 + host.rng_mut().random() * 1200.0;
        tokio::time::sleep(Duration::from_millis(pause as u64)).await;
    }
    let receipt = qq
        .deliver(&Outbound::Sticker {
            key: key.to_string(),
            sticker_id: sticker_id.to_string(),
            image_base64,
            image_url,
            reply_to,
        })
        .await;
    match receipt {
        DeliverResult::Unsupported => StickerSend::Unsupported,
        DeliverResult::Sent { message_id } => {
            // 历史里只留中性标记：`[表情包:{label}]` 这种带标签的写法会被模型当成
            // “发表情”的语法照着写进正文（2026-11-05 09:44 的泄漏）。标签留在
            // `sticker.desc` 里，审计和以后要读的人仍然拿得到。
            let extra = Val::obj().with(
                "sticker",
                Val::obj()
                    .with("id", sticker_id)
                    .with("desc", label.as_str()),
            );
            commit_text(host, key, "[表情]", message_id, now, now, Some(extra));
            note_success(host, key);
            // 记一次使用：排序里靠 useCount / lastUsedAt 给「刚发过的」降权。
            note_sticker_used(host, sticker_id, now);
            audit(host, key, "sticker", "sent", sticker_id, message_id, now);
            StickerSend::Sent(message_id)
        }
        DeliverResult::Failed { error } => StickerSend::Failed(error),
    }
}

enum StickerSend {
    Sent(Option<i64>),
    Unsupported,
    Failed(String),
}

async fn drain_sticker<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    key: &str,
    item: &Val,
    now: f64,
) -> DrainEffect {
    let sticker_id = item.get("stickerId").to_string_or_empty();
    let reply_to = nonempty(item.get("replyToMessageId"));
    match send_sticker_once(host, qq, key, &sticker_id, reply_to, now).await {
        StickerSend::Unsupported => DrainEffect::Unchanged,
        StickerSend::Sent(message_id) => {
            let ids: Vec<Option<i64>> = vec![message_id];
            rewrite_status(host, key, "sent", None, &ids);
            DrainEffect::Sent { count: 1.0, ids }
        }
        StickerSend::Failed(error) => {
            fail_one(host, key, "sticker", &error, now);
            rewrite_status(host, key, "held", Some(&error), &[]);
            DrainEffect::Failed { error, sent: 0.0 }
        }
    }
}

fn sticker_payload(host: &Host, sticker_id: &str) -> (Option<String>, Option<String>, String) {
    let needle = sticker_id.trim().trim_start_matches('#').to_string();
    let Some(entry) = host.stickers.iter().find(|sticker| {
        sticker.get("id").to_string_or_empty() == sticker_id.trim()
            || sticker.get("no").to_js_string() == needle
            || format!("#{:02}", sticker.get("no").to_number() as i64) == sticker_id.trim()
    }) else {
        return (None, None, sticker_id.to_string());
    };
    let label = {
        let desc = entry.get("desc").to_string_or_empty();
        if desc.is_empty() {
            entry.get("content").to_string_or_empty()
        } else {
            desc
        }
    };
    let label = if label.is_empty() {
        "表情包".into()
    } else {
        label
    };
    let file = entry.get("file").to_string_or_empty();
    let url = entry.get("url").to_string_or_empty();
    let base64 = entry.get("base64").to_string_or_empty();
    let image_base64 = if !base64.is_empty() {
        Some(strip_base64(&base64))
    } else {
        file.strip_prefix("base64://").map(str::to_string)
    };
    let image_url = if url.starts_with("http://") || url.starts_with("https://") {
        Some(url)
    } else if file.starts_with("http://") || file.starts_with("https://") {
        Some(file)
    } else {
        None
    };
    (image_base64, image_url, label)
}

fn strip_base64(raw: &str) -> String {
    raw.trim()
        .strip_prefix("base64://")
        .unwrap_or(raw.trim())
        .to_string()
}

/// 转发一条图片消息的原图。这里和表情走同一条回执规则：只有端口返回
/// `Sent` 才写历史；失败保留 held，由上层报错而不是假装发过。
async fn drain_image<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    key: &str,
    item: &Val,
    now: f64,
) -> DrainEffect {
    let message_id = item.get("imageMessageId").to_string_or_empty();
    let image_base64 = nonempty(item.get("imageBase64"));
    let image_url = nonempty(item.get("imageUrl"));
    if image_base64.is_none() && image_url.is_none() {
        let error = "图片没有可发送的数据".to_string();
        fail_one(host, key, "image", &error, now);
        rewrite_status(host, key, "held", Some(&error), &[]);
        return DrainEffect::Failed { error, sent: 0.0 };
    }
    let reply_to = nonempty(item.get("replyToMessageId"));
    let receipt = qq
        .deliver(&Outbound::Image {
            key: key.to_string(),
            message_id: message_id.clone(),
            image_base64,
            image_url,
            reply_to,
        })
        .await;
    match receipt {
        DeliverResult::Unsupported => {
            let error = "图片发送端口不可用".to_string();
            fail_one(host, key, "image", &error, now);
            rewrite_status(host, key, "held", Some(&error), &[]);
            DrainEffect::Failed { error, sent: 0.0 }
        }
        DeliverResult::Sent {
            message_id: sent_id,
        } => {
            commit_text(host, key, "[图片]", sent_id, now, now, None);
            note_success(host, key);
            audit(host, key, "image", "sent", &message_id, sent_id, now);
            let ids: Vec<Option<i64>> = vec![sent_id];
            rewrite_status(host, key, "sent", None, &ids);
            DrainEffect::Sent { count: 1.0, ids }
        }
        DeliverResult::Failed { error } => {
            fail_one(host, key, "image", &error, now);
            rewrite_status(host, key, "held", Some(&error), &[]);
            DrainEffect::Failed { error, sent: 0.0 }
        }
    }
}

async fn drain_voice<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    key: &str,
    item: &Val,
    now: f64,
) -> DrainEffect {
    let text = item
        .get("messages")
        .as_array()
        .and_then(|items| items.first())
        .map(|value| value.to_string_or_empty())
        .unwrap_or_default();
    if text.trim().is_empty() {
        return DrainEffect::Unchanged;
    }
    let reply = nonempty(item.get("replyToMessageId"));
    let clean = tools::redact(host, &single_line_for_qq(&Val::str(text.as_str())));
    if clean.is_empty() {
        return DrainEffect::Unchanged;
    }
    match qq.deliver_voice(key, &clean, reply.as_deref()).await {
        DeliverResult::Unsupported => {
            let error = "语音发送端口不可用（qq_voice.enabled 是否打开？）".to_string();
            rewrite_status(host, key, "failed", Some(&error), &[]);
            DrainEffect::Failed { error, sent: 0.0 }
        }
        DeliverResult::Sent { message_id } => {
            commit_text(
                host,
                key,
                &clean,
                message_id,
                now,
                now,
                Some(Val::obj().with("voice", true)),
            );
            note_success(host, key);
            audit(host, key, "voice", "sent", "", message_id, now);
            rewrite_send_item(host, key, item, &[], None, &[message_id]);
            DrainEffect::Sent {
                count: 1.0,
                ids: vec![message_id],
            }
        }
        DeliverResult::Failed { error } => {
            fail_one(host, key, "voice", &error, now);
            rewrite_send_item(host, key, item, &[text], Some(&error), &[]);
            DrainEffect::Failed { error, sent: 0.0 }
        }
    }
}

fn commit_text(
    host: &mut Host,
    key: &str,
    text: &str,
    message_id: Option<i64>,
    reply_at: f64,
    stamp: f64,
    extra: Option<Val>,
) {
    if let Some(st) = host.conversations.get_mut(key) {
        move_reservation(st, reply_at);
    }
    record_visible_text(host, key, text, message_id, reply_at, stamp, extra);
}

fn record_visible_text(
    host: &mut Host,
    key: &str,
    text: &str,
    message_id: Option<i64>,
    reply_at: f64,
    stamp: f64,
    extra: Option<Val>,
) {
    {
        let Some(st) = host.conversations.get_mut(key) else {
            return;
        };
        crate::social_state::on_sent(st, reply_at);
        let shown = truncate_text(&Val::str(text), &Val::Num(200.0));
        let mut msg = Val::obj()
            .with("sender", "我")
            .with("text", shown.as_str())
            .with("plain", shown.as_str())
            .with("tail", shown.as_str())
            .with("quoteTargetIsSelf", false)
            .with("isOwner", true)
            .with("ownerLabel", "我")
            .with("isSelf", true)
            .with("origin", "bot")
            .with("time", stamp)
            .with("media", Val::Arr(vec![]))
            .with("hasMedia", false)
            .with("forwardIds", Val::Arr(vec![]))
            .with("hasForward", false);
        if let Some(id) = message_id {
            msg.set("messageId", Val::str(id.to_string()));
        }
        if let Some(Val::Obj(entries)) = extra {
            for (name, value) in entries {
                msg.set(&name, value);
            }
        }
        let mut recent = array(st.get("recentMessages"));
        recent.push(msg);
        let cap = CONTEXT_RECENT_LIMIT as usize;
        if recent.len() > cap {
            recent = recent.split_off(recent.len() - cap);
        }
        st.set("recentMessages", Val::Arr(recent));
        st.set("lastAiReplyAt", Val::Num(reply_at));
        st.set("lastActionAt", Val::Num(reply_at));
        st.set("preSleepWaitSatisfiedAt", Val::Num(0.0));
        st.set("preSleepWaitObservedAt", Val::Num(0.0));
        st.set("preSleepWaitAccumMs", Val::Num(0.0));
        if let Val::Obj(_) = st.get("wakeConfig") {
            let mut wake = st.get("wakeConfig").clone();
            wake.set("noActionCount", Val::Num(0.0));
            st.set("wakeConfig", wake);
        }
    }
    host.arm_reply_check(key, reply_at);
}

fn fail_one(host: &mut Host, key: &str, kind: &str, error: &str, now: f64) {
    if let Some(st) = host.conversations.get_mut(key) {
        rollback_reservation(st, now);
        st.set("lastSendFailed", Val::Bool(true));
        st.set("lastSendFailureAt", Val::Num(now));
        if counts_as_channel_failure(error) {
            let streak = st.get("sendFailureStreak").to_number() + 1.0;
            st.set("sendFailureStreak", Val::Num(streak));
            let suspended = st.get("wakeSuspendedUntil").to_number();
            if streak >= 3.0 && suspended.partial_cmp(&now) != Some(std::cmp::Ordering::Greater) {
                st.set(
                    "wakeSuspendedUntil",
                    Val::Num(now + SEND_CHANNEL_SUSPEND_MS),
                );
            }
        }
    }
    audit(host, key, kind, "failed", error, None, now);
}

fn note_success(host: &mut Host, key: &str) {
    let Some(st) = host.conversations.get_mut(key) else {
        return;
    };
    st.set("lastSendFailed", Val::Bool(false));
    if st.get("sendFailureStreak").to_number() > 0.0
        || st.get("wakeSuspendedUntil").to_number() > 0.0
    {
        st.set("sendFailureStreak", Val::Num(0.0));
        st.set("wakeSuspendedUntil", Val::Num(0.0));
    }
}

/// Deliver one text the owner asked the bot to post in another conversation.
///
/// This is the only cross-conversation send path. Unlike [`drain_latest`] it
/// does not arm a reply check in the target: the relay is a one-off owner
/// instruction, not a turn the bot opened there. The message is still recorded
/// in the target's recent history so a later wake in that group sees it.
///
/// The caller (the tool) has already checked that `source` is the owner's
/// private conversation and that `target` passes the same allow-list as
/// inbound.
pub(crate) async fn deliver_relay<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    target: &str,
    source: &str,
    text: &str,
    now: f64,
) -> Result<Option<i64>, String> {
    // 代发同样压成单行：群里的空行一样会渲染成缺口。
    // 历史标记（`[表情包:…]` / `[图片]` / `[引用 …]`）不是台词，先剥掉；
    // 剥完为空说明这次代发只有标记、没有可发的内容。
    let text = strip_history_markers(text);
    if text.is_empty() {
        return Err("代发正文里只有 [表情包:…] 这类历史标记，没有可发送的话".into());
    }
    let clean = tools::redact(host, &single_line_for_qq(&Val::str(text.as_str())));
    let receipt = qq
        .deliver(&Outbound::Text {
            key: target.to_string(),
            text: clean.clone(),
            reply_to: None,
            at_user: None,
        })
        .await;
    match receipt {
        DeliverResult::Unsupported => {
            audit(host, target, "relay", "failed", source, None, now);
            Err("出站端口没有接收这条代发".into())
        }
        DeliverResult::Failed { error } => {
            if let Some(st) = host.conversations.get_mut(target) {
                st.set("lastSendFailed", Val::Bool(true));
                st.set("lastSendFailureAt", Val::Num(now));
            }
            audit(host, target, "relay", "failed", source, None, now);
            Err(error)
        }
        DeliverResult::Sent { message_id } => {
            record_relayed(host, target, &clean, message_id, now);
            note_success(host, target);
            audit(host, target, "relay", "sent", source, message_id, now);
            Ok(message_id)
        }
    }
}

/// Record a relayed message as one the bot said in `key`, without the
/// reply-check/pacing side effects of a normal turn there.
fn record_relayed(host: &mut Host, key: &str, text: &str, message_id: Option<i64>, now: f64) {
    let Some(st) = host.conversations.get_mut(key) else {
        return;
    };
    let shown = truncate_text(&Val::str(text), &Val::Num(200.0));
    let mut msg = Val::obj()
        .with("sender", "我")
        .with("text", shown.as_str())
        .with("plain", shown.as_str())
        .with("tail", shown.as_str())
        .with("quoteTargetIsSelf", false)
        .with("isOwner", true)
        .with("ownerLabel", "我")
        .with("isSelf", true)
        .with("origin", "relay")
        .with("time", now)
        .with("media", Val::Arr(vec![]))
        .with("hasMedia", false)
        .with("forwardIds", Val::Arr(vec![]))
        .with("hasForward", false);
    if let Some(id) = message_id {
        msg.set("messageId", Val::str(id.to_string()));
    }
    let mut recent = array(st.get("recentMessages"));
    recent.push(msg);
    if recent.len() > CONTEXT_RECENT_LIMIT as usize {
        recent = recent.split_off(recent.len() - CONTEXT_RECENT_LIMIT as usize);
    }
    st.set("recentMessages", Val::Arr(recent));
    // The target's own rate limit must account for this send even though the
    // reservation/commit path was skipped.
    let mut times = array(st.get("sendTimes"));
    times.push(Val::Num(now));
    if times.len() > 500 {
        times = times.split_off(times.len() - 500);
    }
    st.set("sendTimes", Val::Arr(times));
    st.set("lastAiReplyAt", Val::Num(now));
    st.set("lastActionAt", Val::Num(now));
}

fn counts_as_channel_failure(error: &str) -> bool {
    const SKIP: [&str; 9] = [
        "白名单",
        "黑名单",
        "不在允许",
        "审计",
        "会话令牌",
        "replyToMessageId",
        "atUserId",
        "没有可发送的图片",
        "找不到表情",
    ];
    !SKIP.iter().any(|needle| error.contains(needle))
}

fn move_reservation(st: &mut Val, now: f64) {
    rollback_reservation(st, now);
    record_send_time(st, now);
}

fn record_send_time(st: &mut Val, now: f64) {
    let mut times = array(st.get("sendTimes"));
    times.push(Val::Num(now));
    if times.len() > 500 {
        times = times.split_off(times.len() - 500);
    }
    st.set("sendTimes", Val::Arr(times));
}

fn rollback_reservation(st: &mut Val, now: f64) {
    let mut times = array(st.get("heldSendTimes"));
    if let Some(index) = times.iter().rposition(|stamp| stamp.to_number() == now) {
        times.remove(index);
    } else if !times.is_empty() {
        times.pop();
    }
    st.set("heldSendTimes", Val::Arr(times));
}

fn rewrite_send_item(
    host: &mut Host,
    key: &str,
    original: &Val,
    failed: &[String],
    error: Option<&str>,
    sent_ids: &[Option<i64>],
) {
    let mut item = original.clone();
    if failed.is_empty() {
        item.set("status", Val::str("sent"));
        item.set("error", Val::Null);
    } else {
        item.set("status", Val::str("held"));
        item.set(
            "messages",
            Val::Arr(failed.iter().cloned().map(Val::str).collect()),
        );
        item.set("error", Val::str(error.unwrap_or("发送失败")));
    }
    item.set(
        "messageIds",
        Val::Arr(
            sent_ids
                .iter()
                .map(|id| match id {
                    Some(id) => Val::str(id.to_string()),
                    None => Val::Null,
                })
                .collect(),
        ),
    );
    replace_last(host, key, item);
}

fn rewrite_status(
    host: &mut Host,
    key: &str,
    status: &str,
    error: Option<&str>,
    ids: &[Option<i64>],
) {
    let Some(mut item) = latest_any(host, key) else {
        return;
    };
    item.set("status", Val::str(status));
    if let Some(error) = error {
        item.set("error", Val::str(error));
    } else {
        item.set("error", Val::Null);
    }
    if !ids.is_empty() {
        item.set(
            "messageIds",
            Val::Arr(
                ids.iter()
                    .map(|id| match id {
                        Some(id) => Val::str(id.to_string()),
                        None => Val::Null,
                    })
                    .collect(),
            ),
        );
    }
    replace_last(host, key, item);
}

fn latest_any(host: &Host, key: &str) -> Option<Val> {
    host.conversations
        .get(key)?
        .get("heldOutbound")
        .as_array()?
        .last()
        .cloned()
}

fn replace_last(host: &mut Host, key: &str, item: Val) {
    let Some(st) = host.conversations.get_mut(key) else {
        return;
    };
    let mut queued = array(st.get("heldOutbound"));
    if queued.is_empty() {
        queued.push(item);
    } else {
        let last = queued.len() - 1;
        queued[last] = item;
    }
    st.set("heldOutbound", Val::Arr(queued));
}

fn audit(
    host: &mut Host,
    key: &str,
    kind: &str,
    status: &str,
    detail: &str,
    message_id: Option<i64>,
    now: f64,
) {
    let mut row = Val::obj()
        .with("at", iso(now))
        .with("key", key)
        .with("kind", kind)
        .with("status", status)
        .with("detail", detail);
    if let Some(id) = message_id {
        row.set("messageId", Val::Num(id as f64));
    }
    host.audits.push(("sends", row));
}

async fn pace_text<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    user_id: Option<i64>,
    text: &str,
    gap_ms: f64,
) {
    if host.cfg.instant_outbound {
        if let Some(id) = user_id {
            qq.show_typing(id).await;
        }
        return;
    }
    let typing_ms = crate::typing::delay_ms(text, host.rng_mut());
    let delay = typing_ms.max(gap_ms).min(60_000.0);
    let deadline = Instant::now() + Duration::from_millis(delay as u64);
    let Some(id) = user_id else {
        sleep_until(deadline).await;
        return;
    };
    // 手机 QQ 的提示会自行淡出。按本次请求开始的时间计算下次刷新，
    // 不累计接口耗时、不追补错过的刷新，也不在正文发送后留下后台任务。
    const REFRESH: Duration = Duration::from_secs(3);
    loop {
        let started = Instant::now();
        if started >= deadline {
            break;
        }
        let next = (started + REFRESH).min(deadline);
        if timeout_at(next, qq.show_typing(id)).await.is_err() {
            tracing::info!(
                "[surf] set_input_status outcome=timeout elapsed_ms={}",
                started.elapsed().as_millis()
            );
        }
        sleep_until(next).await;
    }
}

fn nonempty(value: &Val) -> Option<String> {
    let text = value.to_string_or_empty();
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// `private:<QQ>` → QQ；群聊与畸形 key 返回 `None`（那些没有输入状态）。
fn private_user(key: &str) -> Option<i64> {
    key.strip_prefix("private:").and_then(|id| id.parse().ok())
}

fn split_key(key: &str) -> (&str, String) {
    match key.split_once(':') {
        Some((kind, id)) => (kind, id.to_string()),
        None => ("", String::new()),
    }
}

fn array(value: &Val) -> Vec<Val> {
    value
        .as_array()
        .map(|items| items.to_vec())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{DrainEffect, drain_latest};
    use crate::inbound::{Host, HostCfg};
    use crate::js::Val;
    use crate::persona::RolePack;
    use crate::qq_port::{BoxFuture, DeliverResult, Outbound, QqAnswer, QqPort, QqQuery};
    use crate::rng::SeqRng;
    use crate::rollout::RolloutStage;
    use tokio::time::{Duration, Instant};

    /// 只记录"发生了什么"，不连 QQ：用来钉住输入状态与发送的先后。
    #[derive(Default)]
    struct RecordingPort {
        events: Vec<String>,
        times: Vec<Instant>,
        typing_latency: Duration,
    }

    impl QqPort for RecordingPort {
        fn query<'a>(&'a mut self, _query: QqQuery) -> BoxFuture<'a, QqAnswer> {
            Box::pin(async { QqAnswer::Missing })
        }

        fn deliver<'a>(&'a mut self, item: &'a Outbound) -> BoxFuture<'a, DeliverResult> {
            let text = match item {
                Outbound::Text { text, .. } => text.clone(),
                _ => String::new(),
            };
            self.events.push(format!("send:{text}"));
            self.times.push(Instant::now());
            Box::pin(async {
                DeliverResult::Sent {
                    message_id: Some(1),
                }
            })
        }

        fn show_typing<'a>(&'a mut self, user_id: i64) -> BoxFuture<'a, ()> {
            self.events.push(format!("typing:{user_id}"));
            self.times.push(Instant::now());
            let latency = self.typing_latency;
            Box::pin(async move {
                if !latency.is_zero() {
                    tokio::time::sleep(latency).await;
                }
            })
        }
    }

    fn host_with_held(key: &str, text: &str) -> Host {
        host_with_batch(key, &[text], &[])
    }

    fn host_with_batch(key: &str, texts: &[&str], gaps: &[f64]) -> Host {
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.owner_qq = "10001".into();
        cfg.rollout = RolloutStage::Full;
        cfg.instant_outbound = false;
        let mut host = Host::new(pack.clone(), cfg, Box::new(SeqRng::new(vec![0.5; 8])));
        let mut conversation = crate::social::new_conversation(&pack);
        conversation.set(
            "heldOutbound",
            Val::Arr(vec![
                Val::obj()
                    .with("kind", "send")
                    .with("status", "held")
                    .with("key", key)
                    .with("at", 0.0)
                    .with(
                        "messages",
                        Val::Arr(texts.iter().map(|s| Val::str(*s)).collect()),
                    )
                    .with(
                        "delays",
                        Val::Arr(gaps.iter().copied().map(Val::Num).collect()),
                    ),
            ]),
        );
        host.conversations.insert(key.to_string(), conversation);
        host
    }

    /// 私聊的第一条气泡之前要先亮"对方正在输入…"，再发消息。
    /// 变异：删掉 `show_typing` 调用 → 本条红；把它移到 `deliver` 之后 → 顺序断言红。
    #[tokio::test(start_paused = true)]
    async fn private_first_bubble_shows_typing_before_sending() {
        let mut host = host_with_held("private:20002", "在吗");
        let mut port = RecordingPort::default();
        let effect = drain_latest(&mut host, &mut port, "private:20002", 1_000.0).await;
        assert!(
            matches!(effect, DrainEffect::Sent { count, .. } if count == 1.0),
            "{effect:?}"
        );
        assert_eq!(port.events, ["typing:20002", "send:在吗"]);
    }

    #[tokio::test(start_paused = true)]
    async fn private_burst_times_each_bubble_from_its_own_typing_event() {
        let key = "private:20002";
        let mut host = host_with_batch(key, &["嗯", "一二三四五六七八九十", "好"], &[2000., 5000.]);
        let mut port = RecordingPort {
            typing_latency: Duration::from_millis(300),
            ..Default::default()
        };
        let start = Instant::now();
        let effect = drain_latest(&mut host, &mut port, key, 1_000.).await;
        assert!(matches!(effect, DrainEffect::Sent { count: 3.0, .. }));
        assert_eq!(
            port.events,
            [
                "typing:20002",
                "send:嗯",
                "typing:20002",
                "send:一二三四五六七八九十",
                "typing:20002",
                "typing:20002",
                "send:好",
            ]
        );
        // 第二条恰好 3 秒，到点直接发。第三条保留 5 秒间隔，中途刷新一次。
        for (time, secs) in port.times.iter().zip([0, 2, 2, 5, 5, 8, 10]) {
            let elapsed = time.duration_since(start);
            assert!(
                elapsed.abs_diff(Duration::from_secs(secs)) <= Duration::from_millis(5),
                "{elapsed:?} / {secs}s"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_typing_cannot_delay_or_suppress_delivery() {
        let mut host = host_with_held("private:20002", "在吗");
        let mut port = RecordingPort {
            typing_latency: Duration::from_secs(20),
            ..Default::default()
        };
        let start = Instant::now();
        drain_latest(&mut host, &mut port, "private:20002", 1_000.).await;
        assert_eq!(port.events, ["typing:20002", "send:在吗"]);
        assert!(start.elapsed().abs_diff(Duration::from_secs(2)) <= Duration::from_millis(2));
    }

    #[tokio::test(start_paused = true)]
    async fn slow_typing_refresh_keeps_the_original_deadline() {
        let key = "private:20002";
        let text = "很".repeat(32);
        let mut host = host_with_held(key, &text);
        let mut port = RecordingPort {
            typing_latency: Duration::from_secs(20),
            ..Default::default()
        };
        let start = Instant::now();
        drain_latest(&mut host, &mut port, key, 1_000.).await;
        assert_eq!(
            port.events,
            [
                "typing:20002",
                "typing:20002",
                "typing:20002",
                &format!("send:{text}")
            ]
        );
        for (time, secs) in port.times.iter().zip([0, 3, 6, 8]) {
            assert!(
                time.duration_since(start)
                    .abs_diff(Duration::from_secs(secs))
                    <= Duration::from_millis(5)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn late_wakeup_does_not_refresh_after_the_deadline() {
        let key = "private:20002";
        let mut host = host_with_held(key, "一二三四五六七八九十十一十二");
        let mut port = RecordingPort::default();
        {
            let mut drain = std::pin::pin!(drain_latest(&mut host, &mut port, key, 1_000.));
            tokio::select! {
                biased;
                _ = &mut drain => panic!("应先等待打字"),
                _ = tokio::task::yield_now() => {}
            }
            // 任务恢复调度时已过发送时间，不能补发过期的输入状态。
            tokio::time::advance(Duration::from_secs(6)).await;
            drain.await;
        }
        assert_eq!(
            port.events,
            ["typing:20002", "send:一二三四五六七八九十十一十二"]
        );
    }

    /// 群聊没有输入状态这个协议能力，不能发一个假状态出去。
    /// 变异：`private_user` 去掉 `private:` 前缀判断（群号也当私聊）→ 本条红。
    #[tokio::test(start_paused = true)]
    async fn group_bubbles_never_send_a_private_typing_state() {
        let mut host = host_with_held("group:42", "在吗");
        let mut port = RecordingPort::default();
        let effect = drain_latest(&mut host, &mut port, "group:42", 1_000.0).await;
        assert!(
            matches!(effect, DrainEffect::Sent { count, .. } if count == 1.0),
            "{effect:?}"
        );
        assert_eq!(port.events, ["send:在吗"]);
    }
}
