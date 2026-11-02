// SPDX-License-Identifier: GPL-3.0-only
//! M26 slang store shape and the inbound rolling window. Port of the pure
//! parts of surfcore `src/slang-learner.js` (59ec306) plus `feedSlangWindow`
//! (`src/bridge.js:2924`). Extraction still needs a learner model (P7); the
//! inbound path only feeds the window and can upsert entries the caller
//! already has.

use crate::constants::SLANG_MAX_ENTRIES;
use crate::js::{self, Val};
use crate::md_to_plain::truncate_text;

pub const STATUS_CANDIDATE: &str = "candidate";
pub const STATUS_CONFIRMED: &str = "confirmed";
pub const STATUS_REJECTED: &str = "rejected";
const FIELD_MAX: f64 = 300.0;
const CONTENT_MAX: f64 = 50.0;
const EVIDENCE_MAX: f64 = 80.0;

fn clip(value: &Val, max: f64) -> String {
    let s = value.to_string_or_empty();
    let cleaned: String = s
        .chars()
        .filter(|c| !matches!(c, '\u{0000}'..='\u{0008}' | '\u{000B}' | '\u{000C}' | '\u{000E}'..='\u{001F}' | '\u{007F}'))
        .collect();
    truncate_text(&Val::str(js::trim(&cleaned)), &Val::Num(max))
}

/// `normalizeSlangEntry` — surfcore `src/slang-learner.js:51`.
/// An empty `id` is left empty here; callers that insert a row mint one.
/// surfcore mints `Date.now().toString(36) + random`, which is not stable.
pub fn normalize_slang_entry(raw: &Val) -> Val {
    let status = match raw.get("status").as_str() {
        Some(s) if s == STATUS_CANDIDATE || s == STATUS_CONFIRMED || s == STATUS_REJECTED => s,
        _ => STATUS_CANDIDATE,
    };
    let sources: Vec<Val> = raw
        .get("sources")
        .as_array()
        .map(|a| {
            a.iter()
                .map(|s| clip(s, FIELD_MAX))
                .filter(|s| !s.is_empty())
                .rev()
                .take(10)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(Val::str)
                .collect()
        })
        .unwrap_or_default();
    let evidence: Vec<Val> = raw
        .get("evidence")
        .as_array()
        .map(|a| {
            a.iter()
                .rev()
                .take(20)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(|ev| {
                    if ev.is_object() {
                        let mut copy = ev.clone();
                        copy.set("text", Val::str(clip(ev.get("text"), EVIDENCE_MAX)));
                        copy
                    } else {
                        ev.clone()
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let count = raw.get("count").to_number();
    let count = if count.is_finite() && count > 0.0 {
        count
    } else {
        0.0
    };
    let last = raw.get("lastInferenceCount").to_number();
    let last = if last.is_finite() && last > 0.0 {
        last
    } else {
        0.0
    };
    let created = raw.get("createdAt").to_string_or_empty();
    let updated = raw.get("updatedAt").to_string_or_empty();
    Val::obj()
        .with("id", raw.get("id").to_string_or_empty())
        .with("content", clip(raw.get("content"), CONTENT_MAX))
        .with("meaning", clip(raw.get("meaning"), FIELD_MAX))
        .with("usage", clip(raw.get("usage"), FIELD_MAX))
        .with("example", clip(raw.get("example"), FIELD_MAX))
        .with("risk", clip(raw.get("risk"), FIELD_MAX))
        .with("sources", Val::Arr(sources))
        .with("status", status)
        .with(
            "source",
            if raw.get("source").as_str() == Some("manual") {
                "manual"
            } else {
                "ai"
            },
        )
        .with("count", count)
        .with("evidence", Val::Arr(evidence))
        .with("lastInferenceCount", last)
        .with("createdAt", created)
        .with("updatedAt", updated)
}

fn rank(entry: &Val) -> u8 {
    match entry.get("status").as_str() {
        Some(STATUS_CONFIRMED) => 2,
        Some(STATUS_CANDIDATE) => 1,
        _ => 0,
    }
}

/// `capSlangEntries` — surfcore `src/slang-learner.js:89`.
pub fn cap_slang_entries(entries: &[Val], max: f64) -> (Vec<Val>, f64) {
    let mut list: Vec<Val> = entries
        .iter()
        .map(normalize_slang_entry)
        .filter(|e| !e.get("content").to_string_or_empty().is_empty())
        .collect();
    let limit = js::max(
        1.0,
        if max.is_finite() && max != 0.0 {
            max
        } else {
            SLANG_MAX_ENTRIES
        },
    ) as usize;
    if list.len() <= limit {
        return (list, 0.0);
    }
    list.sort_by(|a, b| {
        rank(b)
            .cmp(&rank(a))
            .then_with(|| {
                b.get("count")
                    .to_number()
                    .partial_cmp(&a.get("count").to_number())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                b.get("updatedAt")
                    .to_js_string()
                    .cmp(&a.get("updatedAt").to_js_string())
            })
    });
    let dropped = (list.len() - limit) as f64;
    list.truncate(limit);
    (list, dropped)
}

fn escape_learner(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if ('\u{0000}'..='\u{0008}').contains(&c)
                || c == '\u{000B}'
                || c == '\u{000C}'
                || ('\u{000E}'..='\u{001F}').contains(&c)
                || c == '\u{007F}' => {}
            c => out.push(c),
        }
    }
    out
}

/// `buildSlangContext` — surfcore `src/slang-learner.js:215`.
pub fn build_slang_context(entries: &[Val], max: f64) -> String {
    let cap = {
        let n = if max.is_finite() && max != 0.0 {
            max
        } else {
            8.0
        };
        js::max(1.0, js::min(30.0, n)) as usize
    };
    let mut confirmed: Vec<&Val> = entries
        .iter()
        .filter(|e| {
            e.get("status").as_str() == Some(STATUS_CONFIRMED)
                && !e.get("content").to_string_or_empty().is_empty()
                && !e.get("meaning").to_string_or_empty().is_empty()
        })
        .collect();
    confirmed.sort_by(|a, b| {
        b.get("count")
            .to_number()
            .partial_cmp(&a.get("count").to_number())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    confirmed.truncate(cap);
    if confirmed.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = confirmed
        .iter()
        .map(|e| {
            let clean = |s: &str| escape_learner(&s.replace("[CQ:", "[CQ："));
            let mut line = format!(
                "- {}：{}",
                clean(&e.get("content").to_string_or_empty()),
                clean(&e.get("meaning").to_string_or_empty())
            );
            let usage = e.get("usage").to_string_or_empty();
            if !usage.is_empty() {
                line.push_str(&format!("（用法：{}）", clean(&usage)));
            }
            let example = e.get("example").to_string_or_empty();
            if !example.is_empty() {
                line.push_str(&format!("（例：{}）", clean(&example)));
            }
            line
        })
        .collect();
    format!(
        "【群聊黑话表】群里已确认/常用的网络用语和梗（按出现次数排序，知道即可，不要刻意堆砌）：\n{}",
        lines.join("\n")
    )
}

fn role_control(text: &str) -> bool {
    js::test(
        &js::regex(
            "进入角色扮演|退出角色扮演|切换角色|设置角色|改角色|换角色|关闭角色扮演|开启角色扮演",
            "",
        ),
        text,
    )
}

/// `feedSlangWindow` — surfcore `src/bridge.js:2924`. Returns whether a line
/// was stored. Does not start extraction (that calls the learner model).
pub fn feed_slang_window(win: &mut Vec<Val>, sender: &str, plain: &str, now: f64) -> bool {
    let text = plain.trim();
    if text.is_empty() || text.starts_with('/') || role_control(text) {
        return false;
    }
    let sender = if sender.is_empty() { "未知" } else { sender };
    win.push(
        Val::obj()
            .with("sender", sender)
            .with("text", truncate_text(&Val::str(text), &Val::Num(200.0)))
            .with("time", now),
    );
    if win.len() > 80 {
        let drop = win.len() - 80;
        win.drain(..drop);
    }
    true
}

/// `withSlangContext` — surfcore `src/bridge.js:2981`, without reading config
/// files. `enabled` false skips the table. Time is Asia/Shanghai, `zh-CN`.
pub fn with_slang_context(prompt: &str, entries: &[Val], enabled: bool, now: f64) -> String {
    let time = crate::social::zh_cn_datetime(now);
    let mut parts = vec![format!("【当前时间】{time}（Asia/Shanghai）")];
    if enabled {
        let block = build_slang_context(entries, 8.0);
        if !block.is_empty() {
            parts.push(block);
        }
    }
    format!("{}\n\n{prompt}", parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_prefers_confirmed_and_window_skips_commands() {
        let entries = [
            Val::obj()
                .with("id", "1")
                .with("content", "yyds")
                .with("status", "rejected")
                .with("count", 9.0)
                .with("updatedAt", "b"),
            Val::obj()
                .with("id", "2")
                .with("content", "xswl")
                .with("status", "candidate")
                .with("count", 1.0)
                .with("updatedAt", "a"),
            Val::obj()
                .with("id", "3")
                .with("content", "栓Q")
                .with("status", "confirmed")
                .with("count", 2.0)
                .with("meaning", "谢谢")
                .with("updatedAt", "c"),
        ];
        let (kept, dropped) = cap_slang_entries(&entries, 2.0);
        assert_eq!(dropped, 1.0);
        assert_eq!(kept[0].get("content").to_js_string(), "栓Q");
        let mut win = Vec::new();
        assert!(!feed_slang_window(&mut win, "甲", "/reset", 1.0));
        assert!(!feed_slang_window(&mut win, "甲", "进入角色扮演", 1.0));
        assert!(feed_slang_window(&mut win, "甲", "yyds", 1.0));
        assert_eq!(win.len(), 1);
        let block = build_slang_context(&kept, 8.0);
        assert!(block.contains("栓Q：谢谢"));
    }
}
