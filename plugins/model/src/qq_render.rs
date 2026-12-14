// SPDX-License-Identifier: GPL-3.0-only
//! OneBot 消息段 → 人眼看到的文本。
//!
//! surfcore 的 `segmentsToText`（`src/bridge.js:1631`）把 `at` 渲染成 `@昵称`、
//! `reply` 渲染成 `[引用 谁：原文]`、图片/表情/语音渲染成 `[图片]`/`[表情12]`/`[语音]`，
//! 模型因此能直接看出“这条在叫谁”。我们的入站适配以前只存 `borrow_text()`，at 段在
//! 唤醒判断之后就被丢掉了：2026-11-05 00:30 主人 @ 她问时间，她回的是别人的图——
//! 因为提示里那批消息没有一条带 @。
//!
//! 引用不在这里渲染：`chat_turns::render_incoming` 会用 `quotedSender`/`quotedText`
//! 拼 `[引用 谁：“原文”]`，这里再拼一次会重复。

use std::collections::HashMap;

use surf::js::Val;

/// Kovi 已把数组消息和 CQ 字符串统一为消息段。只保留段类型和原始 data。
pub(crate) fn segments(message: &kovi::Message) -> Val {
    Val::Arr(
        message
            .iter()
            .map(|segment| {
                Val::obj()
                    .with("type", segment.type_.as_str())
                    .with("data", Val::from_json(&segment.data))
            })
            .collect(),
    )
}

/// 这条消息 @ 了谁（不含 `@all`），按出现顺序去重；解析昵称用。
pub fn at_targets(segs: &Val) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for seg in segs.as_array().unwrap_or(&[]) {
        if seg.get("type").as_str() != Some("at") {
            continue;
        }
        let qq = seg.get("data").get("qq").to_js_string();
        let qq = qq.trim();
        if qq.is_empty() || qq == "all" {
            continue;
        }
        if !out.iter().any(|seen| seen == qq) {
            out.push(qq.to_string());
        }
    }
    out
}

/// 群名片 / 昵称是否还能当名字用。
///
/// QQ 偶尔把群名片存成序列化结构（线上见过 `{"msg":"<U+2067> {"`）：它不是名字，
/// 拿去当 sender 或拼进 `@` 会把历史和提示词变成乱码。真名不会以花括号或
/// 方括号开头，也不会带 `":"` 这种键值片段；全空白或全是控制字符的同样丢掉。
pub fn usable_member_name(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if value.starts_with('{') || value.starts_with('[') {
        return None;
    }
    if value.contains("\":\"") {
        return None;
    }
    if !value.chars().any(|c| !c.is_control() && !c.is_whitespace()) {
        return None;
    }
    Some(value.to_string())
}

/// 把消息段渲染成 QQ 里看到的那一行。`at_names` 是 `qq -> 群名片/昵称`；
/// 解析不到时退回 `@QQ号`（提示词的身份段会说明那个号码就是她）。
pub fn render_segments(segs: &Val, at_names: &HashMap<String, String>) -> String {
    let mut out = String::new();
    for seg in segs.as_array().unwrap_or(&[]) {
        let data = seg.get("data");
        match seg.get("type").as_str().unwrap_or("") {
            "text" => out.push_str(&data.get("text").to_js_string()),
            "at" => {
                let qq = data.get("qq").to_js_string();
                let qq = qq.trim();
                if qq == "all" {
                    out.push_str("@全体成员");
                    continue;
                }
                // QQ 偶尔把 @ 的 qq 写成结构体；那不是号码，也渲染不出名字。
                if qq.is_empty() || !qq.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let name = at_names
                    .get(qq)
                    .and_then(|name| usable_member_name(name))
                    // 段内自带的 `name` 是 OneBot 新协议给的显示名；查不到成员时用得上。
                    .or_else(|| usable_member_name(&data.get("name").to_string_or_empty()));
                out.push('@');
                match name {
                    Some(name) => out.push_str(&name),
                    None => out.push_str(qq),
                }
            }
            "face" => {
                let id = data.get("id").to_js_string();
                let id = id.trim();
                if id.is_empty() {
                    out.push_str("[表情]");
                } else {
                    out.push_str(&format!("[表情{id}]"));
                }
            }
            // 市场表情：有摘要就用摘要，没有就退回统一标记（摘要只取一行，防注入）。
            "mface" => {
                let summary = data.get("summary").to_js_string();
                let summary = summary
                    .replace(['\n', '\r', '\u{0}'], " ")
                    .trim()
                    .to_string();
                if summary.is_empty() {
                    out.push_str("[表情]");
                } else {
                    out.push_str(&format!("[表情:{summary}]"));
                }
            }
            "image" => out.push_str("[图片]"),
            "record" | "voice" => {
                // 转写正文保留原位置和开头，点名与主人指令使用同一份 plain。
                // 来源标记由会话层在展示给模型时添加。
                if seg.get("transcribed").is_true()
                    && let Some(text) = seg.get("transcript").as_str()
                {
                    out.push_str(text);
                } else {
                    out.push_str("[语音]");
                }
            }
            "video" => out.push_str("[视频]"),
            "file" => {
                let name = data.get("name").to_js_string();
                let name = name.trim();
                if name.is_empty() {
                    out.push_str("[文件]");
                } else {
                    out.push_str(&format!("[文件{name}]"));
                }
            }
            "forward" => out.push_str("[转发消息]"),
            "json" | "xml" => out.push_str("[卡片消息]"),
            "markdown" => {
                let text = data.get("text").or(data.get("content")).to_js_string();
                out.push_str(&text);
            }
            // 引用交给 `chat_turns::render_incoming`，这里跳过。
            "reply" => {}
            other if !other.is_empty() => out.push_str(&format!("[{other}]")),
            _ => {}
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cq_and_array_messages_expose_the_same_record() {
        use kovi::bot::{BotInformation, Host, Server};
        use kovi::event::{Event, InternalEvent, MsgEvent};
        let info = BotInformation {
            main_admin: 1,
            deputy_admins: Default::default(),
            server: Server::new(Host::Domain("localhost".into()), 0, String::new(), false),
        };
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let record = json!([{"type":"record","data":{"file":"clip.amr"}}]);
        let cq = "[CQ:record,file=clip.amr]";
        for message in [json!(cq), record.clone()] {
            let raw = json!({
                "time":1,"self_id":2,"user_id":1,"post_type":"message",
                "message_type":"private","sub_type":"friend","sender":{"user_id":1},
                "message_id":5,"font":0,"message":message,"raw_message":cq
            });
            let event =
                MsgEvent::de(&InternalEvent::OneBotEvent(raw.to_string()), &info, &tx).unwrap();
            let mut segments = segments(&event.message);
            assert!(crate::qq_record::prepare(&mut segments));
            assert_eq!(
                segments.as_array().unwrap()[0]
                    .get("data")
                    .get("file")
                    .as_str(),
                Some("clip.amr")
            );
        }
    }

    fn segs(value: serde_json::Value) -> Val {
        Val::from_json(&value)
    }

    fn names(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(qq, name)| (qq.to_string(), name.to_string()))
            .collect()
    }

    /// 主人的原话：@ 她的时候，渲染结果必须带 `@芸汐`，模型才看得出在叫谁。
    /// 变异：把 at 分支去掉（或退回 QQ 号），第一条即红。
    #[test]
    fn at_is_rendered_as_the_member_name() {
        let s = segs(json!([
            {"type": "at", "data": {"qq": "3115024431"}},
            {"type": "text", "data": {"text": " 德国或者瑞士现在几点了？"}}
        ]));
        assert_eq!(
            render_segments(&s, &names(&[("3115024431", "芸汐")])),
            "@芸汐 德国或者瑞士现在几点了？"
        );
    }

    #[test]
    fn at_falls_back_to_the_qq_number() {
        let s = segs(json!([
            {"type": "at", "data": {"qq": "3115024431"}},
            {"type": "text", "data": {"text": " 在吗"}}
        ]));
        assert_eq!(render_segments(&s, &HashMap::new()), "@3115024431 在吗");
    }

    #[test]
    fn at_all_is_not_a_name() {
        let s = segs(json!([{"type": "at", "data": {"qq": "all"}}]));
        assert_eq!(render_segments(&s, &HashMap::new()), "@全体成员");
    }

    /// 表情/图片/语音都要留标记，否则一条纯媒体消息会被当成空消息丢掉。
    #[test]
    fn media_markers_stay_visible() {
        let s = segs(json!([
            {"type": "text", "data": {"text": "看图"}},
            {"type": "image", "data": {}},
            {"type": "face", "data": {"id": "14"}},
            {"type": "record", "data": {}},
            {"type": "video", "data": {}}
        ]));
        assert_eq!(
            render_segments(&s, &HashMap::new()),
            "看图[图片][表情14][语音][视频]"
        );
    }

    #[test]
    fn reply_is_left_to_the_quote_renderer() {
        let s = segs(json!([
            {"type": "reply", "data": {"id": "123"}},
            {"type": "text", "data": {"text": "好"}}
        ]));
        assert_eq!(render_segments(&s, &HashMap::new()), "好");
    }

    #[test]
    fn at_targets_dedupes_and_skips_all() {
        let s = segs(json!([
            {"type": "at", "data": {"qq": "3115024431"}},
            {"type": "at", "data": {"qq": "all"}},
            {"type": "at", "data": {"qq": "3115024431"}},
            {"type": "at", "data": {"qq": "2503880869"}}
        ]));
        assert_eq!(
            at_targets(&s),
            vec!["3115024431".to_string(), "2503880869".to_string()]
        );
    }

    /// 线上见过：某个成员的群名片是 `{"msg":"<U+2067> {"`，于是 sender 和 @ 全渲染成
    /// 这串乱码。坏值必须被丢掉，退回昵称或 QQ 号。
    /// 变异：usable_member_name 去掉花括号判断 ⇒ 第一条红。
    #[test]
    fn broken_group_card_is_not_used_as_a_name() {
        assert_eq!(usable_member_name("{\"msg\":\"\u{2067} {\"}"), None);
        assert_eq!(usable_member_name("  "), None);
        assert_eq!(usable_member_name("[\"\"]"), None);
        assert_eq!(usable_member_name("云深不知处"), Some("云深不知处".into()));
    }

    /// 成员信息查不到时，用 at 段自带的 `name` 渲染，而不是把结构体拼进文本。
    #[test]
    fn at_uses_the_segment_name_when_member_lookup_misses() {
        let s = segs(json!([
            {"type": "at", "data": {"qq": "3052405886", "name": "云深不知处"}},
            {"type": "text", "data": {"text": " 在吗"}}
        ]));
        assert_eq!(render_segments(&s, &HashMap::new()), "@云深不知处 在吗");
    }

    /// at 段的 qq 本身是结构体时渲染不出名字，也不该把乱码塞进历史。
    #[test]
    fn broken_at_qq_is_skipped() {
        let s = segs(json!([
            {"type": "at", "data": {"qq": "{\"msg\":\"\u{2067} {\"}"}},
            {"type": "text", "data": {"text": " 好"}}
        ]));
        assert_eq!(render_segments(&s, &HashMap::new()), "好");
    }
}
