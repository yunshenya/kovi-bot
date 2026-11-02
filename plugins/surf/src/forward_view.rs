// SPDX-License-Identifier: GPL-3.0-only
//! Compact view of an OneBot `get_forward_msg` payload.
//!
//! Behavior follows surfcore `src/forward.js` `formatForwardResponse` (59ec306):
//! QQ-labelled chat record, per-message cap, nested forward ids kept so a later
//! `qq_get_forward_msg` can read them. Nested previews use a tighter cap.

use crate::js::Val;
use crate::md_to_plain::truncate_text;

const DEFAULT_MESSAGES: usize = 50;
const NESTED_PREVIEW: usize = 5;
const MAX_CHARS: usize = 500;

/// `formatForwardResponse` for the top-level tool result.
pub fn format_forward(data: &Val) -> Val {
    format_capped(data, DEFAULT_MESSAGES, MAX_CHARS)
}

/// Nested nodes inside a forward. surfcore passes `maxMessages: 3` on the
/// recursive fetch; the port spec caps a nested preview at 5.
pub fn format_forward_nested(data: &Val) -> Val {
    format_capped(data, NESTED_PREVIEW, 120)
}

fn format_capped(data: &Val, max_messages: usize, max_chars: usize) -> Val {
    let raw = if let Some(items) = data.as_array() {
        items.to_vec()
    } else if let Some(items) = data.get("messages").as_array() {
        items.to_vec()
    } else if let Some(items) = data.get("data").get("messages").as_array() {
        items.to_vec()
    } else {
        Vec::new()
    };
    let total = raw.len();
    let mut text_truncated = false;
    let mut nested_ids = Vec::new();
    let messages: Vec<Val> = raw
        .iter()
        .take(max_messages)
        .enumerate()
        .map(|(index, node)| {
            let full = node_text(node);
            if crate::js::len16(&full) > max_chars {
                text_truncated = true;
            }
            let text = truncate_text(&Val::str(full), &Val::Num(max_chars as f64));
            for id in nested_forward_ids(node) {
                if !nested_ids.contains(&id) && nested_ids.len() < NESTED_PREVIEW {
                    nested_ids.push(id);
                }
            }
            Val::obj()
                .with("index", (index + 1) as f64)
                .with("sender", sender_name(node))
                .with("userId", sender_id(node))
                .with("text", text)
        })
        .collect();
    Val::obj()
        .with("platform", "QQ")
        .with("source", "forwarded-chat-record")
        .with(
            "notice",
            "这是从 QQ 聊天里合并转发过来的聊天记录（不是 B站 动态/评论，也不是刚发来的新消息）。内容可能是群友之间的旧对话，也可能包含你自己以前在别处说过的话；按聊天记录理解，不要把它当成「我在 B站 发过的东西」。",
        )
        .with("total", total as f64)
        .with("truncated", total > max_messages || text_truncated)
        .with("textTruncated", text_truncated)
        .with("messages", Val::Arr(messages))
        .with(
            "nestedForwardIds",
            Val::Arr(nested_ids.into_iter().map(Val::str).collect()),
        )
}

fn node_text(node: &Val) -> String {
    let data = node.get("data");
    let top = content_text(node.get("message"));
    let top = if top.is_empty() {
        content_text(node.get("content"))
    } else {
        top
    };
    let top = if top.is_empty() {
        content_text(node.get("text"))
    } else {
        top
    };
    if !top.is_empty() {
        return top;
    }
    let nested = content_text(data.get("message"));
    if !nested.is_empty() {
        return nested;
    }
    let nested = content_text(data.get("content"));
    if !nested.is_empty() {
        return nested;
    }
    content_text(data.get("text"))
}

fn content_text(content: &Val) -> String {
    if let Some(text) = content.as_str() {
        return sanitize_cq(text);
    }
    if let Some(items) = content.as_array() {
        return sanitize_cq(&items.iter().map(segment_text).collect::<String>());
    }
    if content.get("type").as_str().is_some() {
        return sanitize_cq(&segment_text(content));
    }
    if let Some(text) = content.get("text").as_str() {
        return sanitize_cq(text);
    }
    String::new()
}

fn segment_text(seg: &Val) -> String {
    match seg.get("type").as_str() {
        Some("text") => seg.get("data").get("text").to_string_or_empty(),
        Some("at") => {
            let qq = seg.get("data").get("qq").to_string_or_empty();
            if qq == "all" {
                "@全体成员".into()
            } else {
                format!("@{qq}")
            }
        }
        Some("face") => format!("[表情{}]", seg.get("data").get("id").to_string_or_empty()),
        Some("image") => "[图片]".into(),
        Some("record") => "[语音]".into(),
        Some("video") => "[视频]".into(),
        Some("file") => format!("[文件{}]", seg.get("data").get("name").to_string_or_empty()),
        Some("reply") => "[引用]".into(),
        Some("forward") => "[转发]".into(),
        Some("json") => "[卡片消息]".into(),
        Some(other) => format!("[{other}]"),
        None => String::new(),
    }
}

fn sanitize_cq(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("[CQ:") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start..].find(']') {
            out.push_str("[媒体]");
            rest = &rest[start + end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn sender_name(node: &Val) -> String {
    let sender = node.get("sender");
    let name = if sender.is_object() {
        let nick = sender.get("nickname").to_string_or_empty();
        if !nick.is_empty() {
            nick
        } else {
            sender.get("card").to_string_or_empty()
        }
    } else {
        String::new()
    };
    let name = if name.is_empty() {
        node.get("data").get("name").to_string_or_empty()
    } else {
        name
    };
    truncate_text(&Val::str(name), &Val::Num(100.0))
}

fn sender_id(node: &Val) -> String {
    let sender = node.get("sender").get("user_id").to_js_string();
    if !sender.is_empty() {
        return sender;
    }
    node.get("data").get("uin").to_js_string()
}

fn nested_forward_ids(node: &Val) -> Vec<String> {
    let mut ids = Vec::new();
    for key in ["message", "content"] {
        collect_forward_ids(node.get(key), &mut ids);
        collect_forward_ids(node.get("data").get(key), &mut ids);
    }
    ids
}

fn collect_forward_ids(content: &Val, ids: &mut Vec<String>) {
    let Some(items) = content.as_array() else {
        return;
    };
    for seg in items {
        if seg.get("type").as_str() != Some("forward") {
            continue;
        }
        let id = seg.get("data").get("id").to_string_or_empty();
        let id = if id.is_empty() {
            seg.get("data").get("res_id").to_string_or_empty()
        } else {
            id
        };
        let id = sanitize_forward_id(&id);
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
}

fn sanitize_forward_id(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() || s.len() > 256 {
        return String::new();
    }
    if s.chars().all(|ch| {
        ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':' | '.' | '-' | '/' | '=' | '+' | '@')
    }) {
        s.to_string()
    } else {
        String::new()
    }
}
