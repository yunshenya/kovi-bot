// SPDX-License-Identifier: GPL-3.0-only
//! M22 model-facing compaction of message lists. Port of surfcore
//! `src/qq-model-view.js` (59ec306). Only the view given to the model is
//! compacted; stored messages keep every field.

use crate::js::{self, Val};

/// Fields dropped when `false`. surfcore `src/qq-model-view.js:3`.
pub const DEFAULT_FALSE_FIELDS: [&str; 5] = [
    "quoteTargetIsSelf",
    "isOwner",
    "isSelf",
    "hasMedia",
    "hasForward",
];
/// Fields dropped when empty. surfcore `src/qq-model-view.js:6`.
pub const OPTIONAL_FIELDS: [&str; 15] = [
    "seq",
    "messageId",
    "sender",
    "userId",
    "text",
    "plain",
    "tail",
    "kind",
    "ownerLabel",
    "media",
    "forwardIds",
    "nestedForwardIds",
    "replyMessageId",
    "quotedText",
    "quotedSender",
];

fn is_empty(v: &Val) -> bool {
    match v {
        Val::Undefined | Val::Null => true,
        Val::Str(s) => s.is_empty(),
        Val::Arr(a) => a.is_empty(),
        _ => false,
    }
}

/// `compactMedia` — surfcore `src/qq-model-view.js:21`.
fn compact_media(media: &[Val], can_resolve_by_message: bool) -> Vec<Val> {
    media
        .iter()
        .enumerate()
        .map(|(index, item)| {
            if !item.is_object() {
                return item.clone();
            }
            let mut result = item.clone();
            if can_resolve_by_message {
                result.remove("file");
                result.remove("url");
                if result.get("index").is_nullish() {
                    result.set("index", Val::Num(index as f64 + 1.0));
                }
            } else if result.get("file").strict_eq(result.get("url")) {
                result.remove("file");
            }
            for key in ["file", "url", "faceId"] {
                if is_empty(result.get(key)) {
                    result.remove(key);
                }
            }
            result
        })
        .collect()
}

/// `compactModelMessage` — surfcore `src/qq-model-view.js:43`.
pub fn compact_model_message(message: &Val) -> Val {
    if !message.is_object() {
        return message.clone();
    }
    let mut result = message.clone();
    let mut seen: Vec<String> = Vec::new();
    for key in ["text", "plain", "tail"] {
        let Some(s) = result.get(key).as_str().map(str::to_string) else {
            continue;
        };
        if seen.contains(&s) {
            result.remove(key);
        } else {
            seen.push(s);
        }
    }
    for key in OPTIONAL_FIELDS {
        if is_empty(result.get(key)) {
            result.remove(key);
        }
    }
    for key in DEFAULT_FALSE_FIELDS {
        if result.get(key).is_false() {
            result.remove(key);
        }
    }
    if let Some(media) = result.get("media").as_array() {
        let seq = message.get("seq");
        let can_resolve = js::is_safe_integer(seq) && seq.to_number() > 0.0;
        let compacted = compact_media(media, can_resolve);
        result.set("media", Val::Arr(compacted));
    }
    result
}

/// `compactModelData` — surfcore `src/qq-model-view.js:67`.
pub fn compact_model_data(data: &Val) -> Val {
    match data {
        Val::Arr(a) => Val::Arr(a.iter().map(compact_model_data).collect()),
        Val::Obj(entries) => Val::Obj(
            entries
                .iter()
                .map(|(k, v)| {
                    let v = match v {
                        Val::Arr(list) if k == "messages" || k == "newMessages" => {
                            Val::Arr(list.iter().map(compact_model_message).collect())
                        }
                        other => compact_model_data(other),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `serializeModelData` — surfcore `src/qq-model-view.js:78`.
pub fn serialize_model_data(data: &Val) -> String {
    compact_model_data(data).to_json_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_duplicates_and_defaults() {
        let msg: Val = serde_json::from_str(
            r#"{"seq":3,"text":"hi","plain":"hi","isSelf":false,"media":[{"file":"a","url":"b"}],"userId":""}"#,
        )
        .unwrap();
        assert_eq!(
            serialize_model_data(&Val::obj().with("messages", Val::Arr(vec![msg]))),
            r#"{"messages":[{"seq":3,"text":"hi","media":[{"index":1}]}]}"#
        );
    }

    #[test]
    fn keeps_reply_and_quoted_summary() {
        let msg = Val::obj()
            .with("seq", 4.0)
            .with("text", "老实交代")
            .with("replyMessageId", "77")
            .with("quotedText", "这句话你说的")
            .with("quotedSender", "甲");
        let out = serialize_model_data(&Val::obj().with("messages", Val::Arr(vec![msg])));
        assert!(out.contains(r#""replyMessageId":"77""#), "{out}");
        assert!(out.contains(r#""quotedText":"这句话你说的""#), "{out}");
        assert!(out.contains(r#""quotedSender":"甲""#), "{out}");
        let empty = Val::obj()
            .with("seq", 5.0)
            .with("text", "x")
            .with("replyMessageId", "")
            .with("quotedText", "")
            .with("quotedSender", "");
        let out2 = serialize_model_data(&Val::obj().with("messages", Val::Arr(vec![empty])));
        assert!(!out2.contains("replyMessageId"), "{out2}");
        assert!(!out2.contains("quotedText"), "{out2}");
        assert!(!out2.contains("quotedSender"), "{out2}");
    }
}
