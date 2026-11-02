// SPDX-License-Identifier: GPL-3.0-only
//! M15 conversation closure: judge whether a conversation has reached a
//! natural end, inject that judgement into wakes, record closures and apply a
//! soft cooldown. Port of surfcore `src/conversation-closure.js` (59ec306).
//!
//! Only advice: the model decides by calling `qq_close_conversation`. The two
//! hard rules are (1) refusing to close while the other side's question is
//! unanswered and (2) a short cooldown that only suppresses soft wakes.

use std::sync::LazyLock;

use fancy_regex::Regex;
use serde::Serialize;

use crate::js::{self, Val};

/// `DEFAULT_CLOSURE_CONFIG.cooldownMs` — surfcore `src/conversation-closure.js:26`.
pub const DEFAULT_COOLDOWN_MS: f64 = 20.0 * 60.0 * 1000.0;
/// surfcore `src/conversation-closure.js:29`.
pub const DEFAULT_MAX_SUMMARY_CHARS: f64 = 160.0;
/// surfcore `src/conversation-closure.js:30`.
pub const DEFAULT_MAX_NEXT_OPENING_CHARS: f64 = 120.0;
/// Window of messages considered. surfcore `src/conversation-closure.js:159`.
pub const ASSESS_WINDOW_MS: f64 = 45.0 * 60.0 * 1000.0;
/// Max messages per list after windowing. surfcore `src/conversation-closure.js:131`.
pub const ASSESS_MAX_MESSAGES: usize = 80;
/// "Turns" window. surfcore `src/conversation-closure.js:198`.
pub const TURNS_WINDOW_MS: f64 = 30.0 * 60.0 * 1000.0;
/// Group silence after which a conversation counts as dispersed. surfcore `src/conversation-closure.js:290`.
pub const GROUP_DISPERSED_MS: f64 = 30.0 * 60.0 * 1000.0;
/// Verdict thresholds. surfcore `src/conversation-closure.js:293-296`.
pub const VERDICT_THEIR_INTENT_CONTINUE: f64 = 0.9;
pub const VERDICT_OWN_INTENT_LINGER: f64 = 0.6;
pub const VERDICT_SCORE_CLOSE: f64 = 0.62;
pub const VERDICT_SCORE_LINGER: f64 = 0.45;
/// A reopened record is "fresh" for this long. surfcore `src/conversation-closure.js:407`.
pub const REOPEN_FRESH_MS: f64 = 10.0 * 60.0 * 1000.0;
/// Re-marking a reopen is debounced by this. surfcore `src/conversation-closure.js:503`.
pub const REOPEN_DEBOUNCE_MS: f64 = 60.0 * 1000.0;
/// Wakes suppressed by the post-closure cooldown. surfcore `src/conversation-closure.js:491`.
pub const SOFT_WAKE_REASONS: [&str; 3] = ["probability", "replyCheck", "proactiveCheck"];
/// Allowed closure reasons. surfcore `src/conversation-closure.js:444`.
pub const CLOSURE_REASONS: [&str; 6] = [
    "natural",
    "topic-done",
    "explicit-end",
    "busy",
    "tired",
    "other",
];

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosureConfig {
    pub enabled: bool,
    pub cooldown_ms: f64,
    pub require_no_open_question: bool,
    pub max_summary_chars: f64,
    pub max_next_opening_chars: f64,
    pub prompt_in_wake: bool,
}

impl Default for ClosureConfig {
    fn default() -> Self {
        normalize_closure_config(&Val::Undefined)
    }
}

fn bool_or(v: &Val, fallback: bool) -> bool {
    v.as_bool().unwrap_or(fallback)
}

fn num_clamp(v: &Val, fallback: f64, min: f64, max: f64) -> f64 {
    let n = v.to_number();
    if !n.is_finite() {
        return fallback;
    }
    js::round(n).max(min).min(max)
}

fn clamp01(n: f64) -> f64 {
    js::or_num(n, 0.0).clamp(0.0, 1.0)
}

/// `text(v)` = `String(v ?? '').trim()`.
fn text(v: &Val) -> String {
    js::trim(&v.to_string_or_empty()).to_string()
}

/// `normalizeClosureConfig` — surfcore `src/conversation-closure.js:44`.
pub fn normalize_closure_config(raw: &Val) -> ClosureConfig {
    let src = if raw.is_object() {
        raw
    } else {
        &Val::Undefined
    };
    ClosureConfig {
        enabled: bool_or(src.get("enabled"), true),
        cooldown_ms: num_clamp(
            src.get("cooldownMs"),
            DEFAULT_COOLDOWN_MS,
            60_000.0,
            24.0 * 60.0 * 60.0 * 1000.0,
        ),
        require_no_open_question: bool_or(src.get("requireNoOpenQuestion"), true),
        max_summary_chars: num_clamp(
            src.get("maxSummaryChars"),
            DEFAULT_MAX_SUMMARY_CHARS,
            20.0,
            500.0,
        ),
        max_next_opening_chars: num_clamp(
            src.get("maxNextOpeningChars"),
            DEFAULT_MAX_NEXT_OPENING_CHARS,
            10.0,
            300.0,
        ),
        prompt_in_wake: bool_or(src.get("promptInWake"), true),
    }
}

// surfcore `src/conversation-closure.js:66-73`
static END_ANY_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "(晚安|拜拜|再见|886|先这样|先这么着|先撤|溜了|去忙|下了|睡了|不聊了|回头聊|改天聊|明天聊|下次聊|到此为止)",
        "",
    )
});
static END_STRONG_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        r"^(晚安|拜拜|再见|886|先这样|先这么着|先撤|溜了|去忙了?|下了|睡了|不聊了|回头聊|改天聊|明天聊|下次聊)[呀啦哦喔~～。！!？?…，,、\s]*$",
        "",
    )
});
static QUESTION_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[?？]\s*$", ""));
static QUESTION_WORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        r"(吗|嘛|么|咋|怎么|为什么|为啥|什么|哪个|哪里|哪儿|谁|多少|几点|是不是|有没有|能不能|可不可以|要不要|好不好|对不对|行不行|在不在|忙不忙|睡了吗|吃了吗)\s*[。！!…～~]*$",
        "",
    )
});
static REQUEST_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "(帮我|帮忙|麻烦你|请你|能不能帮我|可以帮我|教我|告诉我|说说|讲讲|发我|给我|推荐|查一下|搜一下|找一下|看一下|写一个|弄一个|来个|整一个)",
        "",
    )
});
static ACK_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        r"^(?:嗯+|哦+|噢+|喔+|好+|行+|可以|收到|了解|明白|懂了|知道了|ok|okay|没问题|谢谢|多谢|感谢|辛苦了|哈哈+|hhh+|嘻嘻|草|艹|笑死|绝了|666|？+|\?+|在|嗯哼|确实|对的|是啊|是的|成)[呀啦哦喔呢吧啊嘛的滴嘞~～。！!？?…，,、\s]*$",
        "i",
    )
});
static SETTLED_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "(说好了|就这么定|扯平|一言为定|成交|定了|好啦|行啦|算啦|先这样|以后再说|下次再说|不说了|不提了|到此为止|翻篇)",
        "",
    )
});
static MEDIA_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| js::regex(r"\[(图片|表情|视频|语音|文件)\]", "i"));
static WS_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\s+", "g"));

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Classification {
    pub kind: &'static str,
    pub text: String,
    pub length: f64,
    pub has_media: bool,
    pub at_self: bool,
    pub quote_self: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled: Option<bool>,
}

/// `classifyMessage` — surfcore `src/conversation-closure.js:75`.
pub fn classify_message(msg: &Val) -> Classification {
    let raw = match msg {
        Val::Str(_) => msg.clone(),
        m => m.get("plain").or(m.get("text")).or(m.get("tail")).clone(),
    };
    let t = js::replace_all(&WS_RE, &text(&raw), " ");
    let length = js::len_chars(&t) as f64;
    let has_media =
        msg.get("media").as_array().is_some_and(|a| !a.is_empty()) || js::test(&MEDIA_TAG_RE, &t);
    let at_self = msg.get("atSelf").truthy();
    let quote_self = msg.get("quoteSelf").truthy();
    let mk = |kind, settled| Classification {
        kind,
        text: t.clone(),
        length,
        has_media,
        at_self,
        quote_self,
        settled,
    };
    if t.is_empty() {
        let mut c = mk(if has_media { "substantive" } else { "silence" }, None);
        c.length = 0.0;
        return c;
    }
    if js::test(&END_STRONG_RE, &t) || (js::test(&END_ANY_RE, &t) && length <= 14.0) {
        return mk("ending", None);
    }
    if js::test(&QUESTION_TAIL_RE, &t) || js::test(&QUESTION_WORD_RE, &t) {
        return mk("question", None);
    }
    if js::test(&REQUEST_RE, &t) {
        return mk("request", None);
    }
    let settled = Some(js::test(&SETTLED_RE, &t));
    if js::test(&ACK_RE, &t) || has_media {
        return mk("ack", settled);
    }
    mk("substantive", settled)
}

/// `labelOf` — surfcore `src/conversation-closure.js:113-124`.
pub fn label_of(kind: &str) -> &'static str {
    match kind {
        "ending" => "道别/结束语",
        "question" => "在问你",
        "request" => "在请你帮忙",
        "ack" => "纯附和/应答",
        "substantive" => "有实际内容",
        "silence" => "没有文字",
        _ => "普通消息",
    }
}

fn time_or(m: &Val, fallback: f64) -> f64 {
    js::or_num(m.get("time").to_number(), fallback)
}

/// `chatMessages` — surfcore `src/conversation-closure.js:127`.
fn chat_messages(list: &Val, now: f64, window_ms: f64) -> Vec<&Val> {
    let cutoff = now - window_ms;
    let v: Vec<&Val> = list
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter(|m| {
            let t = m.get("time");
            let t = if t.truthy() { t.to_number() } else { 0.0 };
            m.truthy() && !m.get("kind").strict_eq(&Val::str("poke")) && t >= cutoff
        })
        .collect();
    let skip = v.len().saturating_sub(ASSESS_MAX_MESSAGES);
    v[skip..].to_vec()
}

/// `sameMessage` — surfcore `src/conversation-closure.js:134`.
fn same_message(a: &Val, b: &Val) -> bool {
    if !a.truthy() || !b.truthy() {
        return false;
    }
    let (ia, ib) = (a.get("messageId"), b.get("messageId"));
    if !ia.is_nullish() && !ib.is_nullish() {
        return ia.to_js_string() == ib.to_js_string();
    }
    let sa = a.get("seq").to_number();
    sa > 0.0 && sa == b.get("seq").to_number()
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Signals {
    pub last_other_kind: Option<&'static str>,
    pub last_self_kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_other_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_self_text: Option<String>,
    pub own_intent: f64,
    pub their_intent: f64,
    pub topic_closure: f64,
    pub fatigue: f64,
    pub open_loops: f64,
    pub explicit_end: bool,
    pub direct_address: bool,
    pub awaiting_their_answer: bool,
    pub turns: f64,
    pub since_last_other_ms: Option<f64>,
    pub since_last_self_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_count: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_question_count: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LastMessage {
    pub text: String,
    pub kind: &'static str,
    pub time: Val,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Assessment {
    pub verdict: &'static str,
    pub score: f64,
    pub configured: bool,
    pub signals: Signals,
    pub reasons: Vec<String>,
    pub advice: &'static str,
    pub last_other: Option<LastMessage>,
    pub last_self: Option<LastMessage>,
}

fn r2(n: f64) -> f64 {
    js::round(n * 100.0) / 100.0
}

/// `assessConversationClosure` — surfcore `src/conversation-closure.js:155`.
/// `input` carries `kind`, `messages`, `unread`, `now`, `activeTopics`,
/// `pendingThoughts`, `config` (all loosely shaped, as persisted).
pub fn assess_conversation_closure(input: &Val, clock_now: f64) -> Assessment {
    let now = js::or_num(input.get("now").to_number(), clock_now);
    let cfg = normalize_closure_config(input.get("config"));
    let private = input.get("kind").strict_eq(&Val::str("private"));
    let recent = chat_messages(input.get("messages"), now, ASSESS_WINDOW_MS);
    let unread = chat_messages(input.get("unread"), now, ASSESS_WINDOW_MS);
    let mut merged: Vec<&Val> = Vec::new();
    for msg in recent.into_iter().chain(unread) {
        if !merged.iter().any(|x| same_message(x, msg)) {
            merged.push(msg);
        }
    }
    merged.sort_by(|a, b| {
        (time_or(a, 0.0) - time_or(b, 0.0))
            .partial_cmp(&0.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let others: Vec<&Val> = merged
        .iter()
        .copied()
        .filter(|m| m.truthy() && !m.get("isSelf").truthy())
        .collect();
    let selves: Vec<&Val> = merged
        .iter()
        .copied()
        .filter(|m| m.truthy() && m.get("isSelf").truthy())
        .collect();
    let last_other = others.last().copied();
    let last_self = selves.last().copied();

    if last_other.is_none() && last_self.is_none() {
        return Assessment {
            verdict: "continue",
            score: 0.0,
            configured: cfg.enabled,
            signals: Signals {
                last_other_kind: None,
                last_self_kind: None,
                last_other_text: None,
                last_self_text: None,
                own_intent: 0.0,
                their_intent: 0.0,
                topic_closure: 0.0,
                fatigue: 0.0,
                open_loops: 0.0,
                explicit_end: false,
                direct_address: private,
                awaiting_their_answer: false,
                turns: 0.0,
                since_last_other_ms: None,
                since_last_self_ms: None,
                thought_count: None,
                pending_question_count: None,
            },
            reasons: vec!["没有可判断的近期对话".into()],
            advice: "没有正在进行的对话，不用做收尾判断。",
            last_other: None,
            last_self: None,
        };
    }

    let other_class = last_other.map(classify_message);
    let self_class = last_self.map(classify_message);
    let other_kind = other_class.as_ref().map(|c| c.kind);
    let self_kind = self_class.as_ref().map(|c| c.kind);
    let since_last_other_ms = last_other.map(|m| (now - time_or(m, now)).max(0.0));
    let since_last_self_ms = last_self.map(|m| (now - time_or(m, now)).max(0.0));

    let other_recent: Vec<&Val> = others
        .iter()
        .copied()
        .filter(|m| now - time_or(m, 0.0) <= TURNS_WINDOW_MS)
        .collect();
    let turns = other_recent.len() as f64;

    let fresh_thoughts = input
        .get("pendingThoughts")
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter(|t| {
            let exp = t.get("expiresAt");
            t.truthy()
                && !text(t.get("text")).is_empty()
                && (!exp.truthy() || now < exp.to_number())
        })
        .count() as f64;
    let topics: Vec<&Val> = input
        .get("activeTopics")
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter(|t| t.truthy() && !text(t.get("text")).is_empty())
        .collect();
    let topics_with_question = topics
        .iter()
        .filter(|t| !text(t.get("pendingQuestion")).is_empty())
        .count() as f64;

    let mut own_intent = 0.0;
    own_intent += (fresh_thoughts * 0.35).min(0.7);
    if topics_with_question > 0.0 {
        own_intent += 0.3;
    }
    if self_kind == Some("question") {
        own_intent += 0.35;
    }
    if self_kind == Some("ending") {
        own_intent -= 0.45;
    }
    if self_kind == Some("ack") && fresh_thoughts == 0.0 {
        own_intent -= 0.15;
    }
    let own_intent = clamp01(own_intent);

    let mut their_intent = match other_kind {
        Some("request") => 1.0,
        Some("question") => 0.95,
        Some("substantive") => 0.62,
        Some("ack") => 0.18,
        Some("ending") => 0.02,
        _ => 0.1,
    };
    if other_class
        .as_ref()
        .is_some_and(|c| c.at_self || c.quote_self)
    {
        their_intent += 0.15;
    }
    if private && last_other.is_some() && last_self.is_none() {
        their_intent += 0.05;
    }
    if other_recent
        .iter()
        .filter(|m| now - time_or(m, 0.0) <= 5.0 * 60.0 * 1000.0)
        .count()
        >= 3
    {
        their_intent += 0.1;
    }
    let their_intent = clamp01(their_intent);

    let msg_len = |m: &&Val| js::len_chars(&text(m.get("plain").or(m.get("text")))) as f64;
    let other_settled = other_class
        .as_ref()
        .and_then(|c| c.settled)
        .unwrap_or(false);
    let mut topic_closure = if other_kind == Some("ending") {
        1.0
    } else if other_settled {
        0.85
    } else if other_kind == Some("ack") && matches!(self_kind, Some("ack" | "ending")) {
        0.9
    } else if other_kind == Some("ack") {
        0.62
    } else if matches!(other_kind, Some("question" | "request")) {
        0.08
    } else if other_kind == Some("substantive") {
        0.42
    } else {
        0.35
    };
    if turns >= 6.0 {
        let tail = &others[others.len().saturating_sub(4)..];
        let avg = tail.iter().map(msg_len).fold(0.0, |s, l| s + l) / (tail.len() as f64).max(1.0);
        if avg <= 6.0 {
            topic_closure += 0.12;
        }
    }
    let topic_closure = clamp01(topic_closure);

    let mut fatigue = 0.0;
    let recent10 = merged
        .iter()
        .filter(|m| now - time_or(m, 0.0) <= 10.0 * 60.0 * 1000.0)
        .count();
    if recent10 >= 12 {
        fatigue += 0.3;
    }
    let other_tail = &others[others.len().saturating_sub(3)..];
    if other_tail.len() >= 2 {
        let avg = other_tail.iter().map(msg_len).fold(0.0, |s, l| s + l) / other_tail.len() as f64;
        if avg <= 5.0 {
            fatigue += 0.25;
        }
    }
    if since_last_other_ms.is_some_and(|ms| ms >= 30.0 * 60.0 * 1000.0) {
        fatigue += 0.25;
    }
    if selves
        .iter()
        .filter(|m| now - time_or(m, 0.0) <= 5.0 * 60.0 * 1000.0)
        .count()
        >= 3
    {
        fatigue += 0.2;
    }
    let fatigue = clamp01(fatigue);

    let other_open = matches!(other_kind, Some("question" | "request"));
    let awaiting_their_answer = other_open
        && match (last_self, last_other) {
            (None, _) => true,
            (Some(s), Some(o)) => time_or(s, 0.0) < time_or(o, 0.0),
            (Some(_), None) => false,
        };
    let open_loops = if awaiting_their_answer { 1.0 } else { 0.0 };
    let explicit_end = other_kind == Some("ending");
    let direct_address = private
        || other_class
            .as_ref()
            .is_some_and(|c| c.at_self || c.quote_self)
        || other_open;

    let mut score = 0.0;
    score += topic_closure * 0.32;
    score += (1.0 - own_intent) * 0.24;
    score += (1.0 - their_intent) * 0.22;
    score += fatigue * 0.12;
    if matches!(self_kind, Some("ack" | "ending")) {
        score += 0.18;
    }
    if explicit_end {
        score += 0.15;
    }
    if open_loops > 0.0 {
        score -= 0.35;
    }
    if direct_address {
        score -= 0.06;
    }
    let score = clamp01(score);

    // Branch order mirrors surfcore verbatim (two branches share a result).
    #[allow(clippy::if_same_then_else)]
    let verdict = if open_loops > 0.0 {
        "continue"
    } else if explicit_end {
        "close"
    } else if !private
        && since_last_other_ms.is_some_and(|ms| ms >= GROUP_DISPERSED_MS)
        && !other_open
        && own_intent < 0.5
    {
        "close"
    } else if their_intent >= VERDICT_THEIR_INTENT_CONTINUE {
        "continue"
    } else if own_intent >= VERDICT_OWN_INTENT_LINGER {
        "linger"
    } else if score >= VERDICT_SCORE_CLOSE {
        "close"
    } else if score >= VERDICT_SCORE_LINGER {
        "linger"
    } else {
        "continue"
    };

    let mut reasons = Vec::new();
    if let Some(k) = other_kind {
        reasons.push(format!("对方最后一句：{}", label_of(k)));
    }
    if let Some(k) = self_kind {
        reasons.push(format!("我最后一句：{}", label_of(k)));
    }
    if fresh_thoughts > 0.0 {
        reasons.push(format!(
            "还有 {} 条想说没说的",
            js::num_to_string(fresh_thoughts)
        ));
    }
    if topics_with_question > 0.0 {
        reasons.push(format!(
            "有 {} 个话题在等追问",
            js::num_to_string(topics_with_question)
        ));
    }
    if open_loops > 0.0 {
        reasons.push("对方明确在提问/求助，还没答".into());
    }
    if explicit_end {
        reasons.push("对方已经明确道别/收束".into());
    }
    if fatigue >= 0.4 {
        reasons.push("来回节奏已经偏疲".into());
    }
    if topic_closure >= 0.8 {
        reasons.push("话题已基本闭环".into());
    }
    if their_intent >= 0.9 {
        reasons.push("对方明显还想继续".into());
    }
    if own_intent >= 0.6 {
        reasons.push("你自己还有想说的".into());
    }
    let advice = if open_loops > 0.0 {
        "先回答对方，不要收尾逃避。"
    } else if verdict == "close" {
        "可以自然收尾：不必再补一句。"
    } else if verdict == "linger" {
        "先别急着补话；等对方补充，或过一会儿再看。"
    } else {
        "还在聊，正常接。"
    };
    let last_msg = |m: Option<&Val>, c: &Option<Classification>| {
        m.zip(c.as_ref()).map(|(m, c)| LastMessage {
            text: c.text.clone(),
            kind: c.kind,
            time: m.get("time").or(&Val::Null).clone(),
        })
    };
    Assessment {
        verdict,
        score: r2(score),
        configured: cfg.enabled,
        signals: Signals {
            last_other_kind: other_kind,
            last_self_kind: self_kind,
            last_other_text: Some(
                other_class
                    .as_ref()
                    .map(|c| c.text.clone())
                    .unwrap_or_default(),
            ),
            last_self_text: Some(
                self_class
                    .as_ref()
                    .map(|c| c.text.clone())
                    .unwrap_or_default(),
            ),
            own_intent: r2(own_intent),
            their_intent: r2(their_intent),
            topic_closure: r2(topic_closure),
            fatigue: r2(fatigue),
            open_loops,
            explicit_end,
            direct_address,
            awaiting_their_answer,
            turns,
            since_last_other_ms,
            since_last_self_ms,
            thought_count: Some(fresh_thoughts),
            pending_question_count: Some(topics_with_question),
        },
        reasons,
        advice,
        last_other: last_msg(last_other, &other_class),
        last_self: last_msg(last_self, &self_class),
    }
}

/// `VERDICT_ADVICE` — surfcore `src/conversation-closure.js:350`.
fn verdict_advice(verdict: &str) -> &'static str {
    match verdict {
        "close" => "可以自然收尾",
        "linger" => "先等一等，别急着补话",
        "continue" => "还在聊，正常接",
        _ => "继续观察",
    }
}

fn level(n: f64, low: f64, high: f64) -> &'static str {
    if n >= high {
        "高"
    } else if n >= low {
        "中"
    } else {
        "低"
    }
}

fn minutes_ago(ms: f64) -> String {
    let min = js::round(ms / 60000.0).max(0.0);
    if min < 1.0 {
        "刚刚".into()
    } else if min < 60.0 {
        format!("{} 分钟前", js::num_to_string(min))
    } else {
        format!("{} 小时前", js::num_to_string(js::round(min / 60.0)))
    }
}

/// `formatClosureRecord` — surfcore `src/conversation-closure.js:371`.
pub fn format_closure_record(record: &Val, now: f64) -> String {
    if !record.truthy() || !record.get("at").truthy() {
        return String::new();
    }
    let when = minutes_ago((now - record.get("at").to_number()).max(0.0));
    let reason_text = match record.get("reason").as_str() {
        Some("topic-done") => "话题聊完",
        Some("explicit-end") => "对方道别",
        Some("busy") => "各自去忙",
        Some("tired") => "聊累了",
        _ => "自然收尾",
    };
    let mut parts = vec![format!("上次这段在{when}{reason_text}")];
    if record.get("summary").truthy() {
        parts.push(format!("收在「{}」", record.get("summary").to_js_string()));
    }
    if record.get("nextOpening").truthy() {
        parts.push(format!(
            "下次可以这样接「{}」",
            record.get("nextOpening").to_js_string()
        ));
    }
    parts.join("；") + "。"
}

/// `closurePromptBlock` — surfcore `src/conversation-closure.js:392`.
pub fn closure_prompt_block(
    assessment: Option<&Assessment>,
    record: &Val,
    now: f64,
    config: &Val,
) -> String {
    let cfg = normalize_closure_config(config);
    if !cfg.enabled || !cfg.prompt_in_wake {
        return String::new();
    }
    let Some(a) = assessment else {
        return String::new();
    };
    let s = &a.signals;
    if s.last_other_kind.is_none() && s.last_self_kind.is_none() {
        return String::new();
    }
    let last_other = s.last_other_kind.map_or("暂无", label_of);
    let last_self = s.last_self_kind.map_or("暂无", label_of);
    let mut lines = vec![
        "【对话收尾判断】先判断这段是否已经自然走到终点，再决定要不要开口。".to_string(),
        format!("- 对方最后一句：{last_other}；我最后一句：{last_self}。"),
        format!(
            "- 我的继续意愿：{}（想说没说的 {} 条）；对方的继续意愿：{}；话题闭环：{}；节奏疲劳：{}。",
            level(s.own_intent, 0.25, 0.6),
            s.thought_count
                .map_or("undefined".into(), js::num_to_string),
            level(s.their_intent, 0.25, 0.6),
            level(s.topic_closure, 0.4, 0.75),
            level(s.fatigue, 0.25, 0.55)
        ),
    ];
    let open_text = if s.open_loops > 0.0 {
        "有未答的提问/请求"
    } else {
        "没有未答的提问"
    };
    lines.push(format!(
        "- 未完成：{open_text}。判断：{}。",
        verdict_advice(a.verdict)
    ));
    lines.push("如果判断可以收尾：不要再补一句，调用 qq_close_conversation（可留 summary / nextOpening）。这不是潜水，不用沉睡前观察；对方再找你、开新话题仍会照常醒。如果还要聊就正常回；只是等对方补充，用 qq_wait_for_messages(purpose=\"reply\")。不要用收尾逃避提问/求助，也不要每轮都收尾。".into());
    if record.truthy() && record.get("at").truthy() {
        let reopened = record.get("reopenedAt");
        if reopened.truthy() && now - reopened.to_number() < REOPEN_FRESH_MS {
            lines.push(format!(
                "上次这段刚收过尾，现在对方又开口了：这是新的开始，别复读上次的结尾。{}",
                format_closure_record(record, now)
            ));
        } else {
            lines.push(format_closure_record(record, now));
        }
    }
    lines.join("\n")
}

/// `truncateChars` — surfcore `src/conversation-closure.js:433` (code points).
fn truncate_chars(value: &Val, max: f64) -> String {
    let s = text(value);
    let n = js::len_chars(&s);
    if (n as f64) <= max {
        return s;
    }
    let keep = if max > 0.0 { max as usize } else { 0 };
    s.chars().take(keep).collect::<String>() + "…"
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosureRecord {
    pub at: f64,
    pub key: String,
    pub kind: &'static str,
    pub reason: String,
    pub summary: String,
    pub next_opening: String,
    pub cooldown_until: f64,
    pub turns: f64,
    pub last_other_kind: Option<String>,
    pub last_self_kind: Option<String>,
    pub reopened_at: f64,
    pub reopen_reason: String,
}

impl ClosureRecord {
    pub fn to_val(&self) -> Val {
        serde_json::to_value(self)
            .map(|v| Val::from_json(&v))
            .unwrap_or_default()
    }
}

fn valid_reason(v: &Val) -> Option<String> {
    v.as_str()
        .filter(|r| CLOSURE_REASONS.contains(r))
        .map(str::to_string)
}

/// `makeClosureRecord` — surfcore `src/conversation-closure.js:440`.
pub fn make_closure_record(
    key: &Val,
    kind: &Val,
    assessment: Option<&Assessment>,
    body: &Val,
    now: f64,
    config: &Val,
) -> ClosureRecord {
    let cfg = normalize_closure_config(config);
    let reason = valid_reason(body.get("reason")).unwrap_or_else(|| {
        if assessment.is_some_and(|a| a.signals.explicit_end) {
            "explicit-end"
        } else {
            "natural"
        }
        .into()
    });
    ClosureRecord {
        at: now,
        key: key.to_string_or_empty(),
        kind: if kind.strict_eq(&Val::str("private")) {
            "private"
        } else {
            "group"
        },
        reason,
        summary: truncate_chars(body.get("summary").or(&Val::str("")), cfg.max_summary_chars),
        next_opening: truncate_chars(
            body.get("nextOpening").or(&Val::str("")),
            cfg.max_next_opening_chars,
        ),
        cooldown_until: now + cfg.cooldown_ms,
        turns: assessment.map_or(0.0, |a| js::or_num(a.signals.turns, 0.0)),
        last_other_kind: assessment
            .and_then(|a| a.signals.last_other_kind)
            .map(str::to_string),
        last_self_kind: assessment
            .and_then(|a| a.signals.last_self_kind)
            .map(str::to_string),
        reopened_at: 0.0,
        reopen_reason: String::new(),
    }
}

/// `normalizeClosureRecord` — surfcore `src/conversation-closure.js:463`.
pub fn normalize_closure_record(raw: &Val, config: &Val) -> Option<ClosureRecord> {
    if !raw.is_object() {
        return None;
    }
    let at = raw.get("at").to_number();
    if !at.is_finite() || at <= 0.0 {
        return None;
    }
    let cfg = normalize_closure_config(config);
    let cooldown = raw.get("cooldownUntil").to_number();
    let reopened = raw.get("reopenedAt").to_number();
    let kind_str = |k: &str| raw.get(k).as_str().map(str::to_string);
    Some(ClosureRecord {
        at: js::round(at),
        key: raw.get("key").to_string_or_empty(),
        kind: if raw.get("kind").strict_eq(&Val::str("private")) {
            "private"
        } else {
            "group"
        },
        reason: valid_reason(raw.get("reason")).unwrap_or_else(|| "natural".into()),
        summary: truncate_chars(raw.get("summary"), cfg.max_summary_chars),
        next_opening: truncate_chars(raw.get("nextOpening"), cfg.max_next_opening_chars),
        cooldown_until: if cooldown > 0.0 {
            cooldown
        } else {
            at + cfg.cooldown_ms
        },
        turns: js::or_num(raw.get("turns").to_number(), 0.0),
        last_other_kind: kind_str("lastOtherKind"),
        last_self_kind: kind_str("lastSelfKind"),
        reopened_at: if reopened > 0.0 { reopened } else { 0.0 },
        reopen_reason: truncate_chars(raw.get("reopenReason").or(&Val::str("")), 40.0),
    })
}

/// `closureSuppressesWake` — surfcore `src/conversation-closure.js:493`.
pub fn closure_suppresses_wake(record: &Val, reason: Option<&str>, now: f64) -> bool {
    let until = record.get("cooldownUntil").to_number();
    if !record.truthy() || js::or_num(until, 0.0) == 0.0 || now >= until {
        return false;
    }
    let base = reason.unwrap_or("").split(':').next().unwrap_or("");
    SOFT_WAKE_REASONS.contains(&base)
}

/// `reopenClosure` — surfcore `src/conversation-closure.js:501`.
/// Returns `None` for a missing record.
pub fn reopen_closure(record: &Val, reason: &Val, now: f64) -> Option<Val> {
    if !record.truthy() {
        return None;
    }
    let reopened = record.get("reopenedAt");
    if reopened.truthy() && now - reopened.to_number() < REOPEN_DEBOUNCE_MS {
        return Some(record.clone());
    }
    let reason = if reason.is_undefined() {
        Val::str("new-message")
    } else {
        reason.clone()
    };
    let mut out = record.clone();
    out.set("reopenedAt", Val::Num(now));
    out.set("reopenReason", Val::Str(truncate_chars(&reason, 40.0)));
    Some(out)
}

/// `new Date(ms).toLocaleString()` under the parity runtime (default `en-US`
/// locale, `TZ=Asia/Shanghai`), e.g. `10/26/2026, 3:33:20 PM`. The JS output
/// depends on the host locale; the port pins the parity driver's.
pub fn to_locale_string_en_us(ms: f64) -> String {
    use chrono::{Datelike, TimeZone, Timelike};
    if !ms.is_finite() {
        return "Invalid Date".into();
    }
    let Some(t) = crate::token_guard::DEFAULT_TZ
        .timestamp_millis_opt(ms as i64)
        .single()
    else {
        return "Invalid Date".into();
    };
    let h = t.hour();
    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
    format!(
        "{}/{}/{}, {}:{:02}:{:02} {}",
        t.month(),
        t.day(),
        t.year(),
        h12,
        t.minute(),
        t.second(),
        if h < 12 { "AM" } else { "PM" }
    )
}

/// `closureStatus` — surfcore `src/conversation-closure.js:417`. Console /
/// status summary of a closure record; `None` when there is no record.
pub fn closure_status(record: &Val, now: f64) -> Option<Val> {
    if !record.truthy() || !record.get("at").truthy() {
        return None;
    }
    let num0 = |k: &str| js::or_num(record.get(k).to_number(), 0.0);
    let nullish_or = |k: &str, d: &str| {
        let v = record.get(k);
        if v.is_nullish() {
            Val::str(d)
        } else {
            v.clone()
        }
    };
    let at = num0("at");
    Some(
        Val::obj()
            .with("at", at)
            .with("atText", to_locale_string_en_us(at))
            .with("reason", nullish_or("reason", "natural"))
            .with("summary", nullish_or("summary", ""))
            .with("nextOpening", nullish_or("nextOpening", ""))
            .with("cooldownUntil", num0("cooldownUntil"))
            .with(
                "cooldownActive",
                record.get("cooldownUntil").to_number() > now,
            )
            .with("reopenedAt", num0("reopenedAt")),
    )
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CloseGate {
    pub blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
}

/// `closeGate` — surfcore `src/conversation-closure.js:511`.
pub fn close_gate(assessment: Option<&Assessment>, config: &Val) -> CloseGate {
    let cfg = normalize_closure_config(config);
    if !cfg.enabled {
        return CloseGate {
            blocked: true,
            reason: Some("disabled"),
            error: Some("对话收尾判断已关闭"),
        };
    }
    match assessment {
        Some(a) if cfg.require_no_open_question && a.signals.awaiting_their_answer => CloseGate {
            blocked: true,
            reason: Some("open-question"),
            error: Some(
                "对方最后一句是在提问/求助，还没回答；先用 qq_send_message 回完再收尾。如果已经答完，先发出去，再调用 qq_close_conversation。",
            ),
        },
        _ => CloseGate {
            blocked: false,
            reason: None,
            error: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(text: &str, time: f64, is_self: bool) -> Val {
        Val::obj()
            .with("plain", text)
            .with("time", time)
            .with("isSelf", is_self)
    }

    #[test]
    fn classifies() {
        assert_eq!(classify_message(&Val::str("晚安~")).kind, "ending");
        assert_eq!(classify_message(&Val::str("你吃了吗")).kind, "question");
        assert_eq!(classify_message(&Val::str("帮我查一下")).kind, "request");
        assert_eq!(classify_message(&Val::str("嗯嗯")).kind, "ack");
        assert_eq!(
            classify_message(&Val::str("今天去爬山了")).kind,
            "substantive"
        );
    }

    #[test]
    fn open_question_blocks_close() {
        let now = 1_000_000_000.0;
        let input = Val::obj().with("now", now).with(
            "messages",
            Val::Arr(vec![
                msg("好呀", now - 60_000.0, true),
                msg("那你明天去吗？", now - 1000.0, false),
            ]),
        );
        let a = assess_conversation_closure(&input, now);
        assert!(a.signals.awaiting_their_answer);
        assert_eq!(a.verdict, "continue");
        assert!(close_gate(Some(&a), &Val::Undefined).blocked);
    }

    #[test]
    fn goodbye_closes() {
        let now = 1_000_000_000.0;
        let input = Val::obj().with("now", now).with(
            "messages",
            Val::Arr(vec![
                msg("明天见", now - 60_000.0, true),
                msg("晚安", now - 1000.0, false),
            ]),
        );
        assert_eq!(assess_conversation_closure(&input, now).verdict, "close");
    }

    #[test]
    fn cooldown_only_suppresses_soft_wakes() {
        let rec = Val::obj().with("cooldownUntil", 2000.0);
        assert!(closure_suppresses_wake(&rec, Some("probability"), 1000.0));
        assert!(!closure_suppresses_wake(&rec, Some("atMention"), 1000.0));
        assert!(!closure_suppresses_wake(&rec, Some("probability"), 2000.0));
    }
}
