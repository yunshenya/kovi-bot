// SPDX-License-Identifier: GPL-3.0-only
//! Surf's model client and OneBot read port.
//!
//! The loop calls `params_model_with_native_tools`, the same tool-calling
//! request the legacy path uses, so the configured model (production:
//! deepseek-flash / deepseek-v4-flash) and the existing OneBot connection stay
//! in place. Sends go through the same `MessageTransport` / `api_tx` channel.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use kovi::bot::SendApi;
use kovi::bot::message::Segment;
use kovi::tokio::sync::{Mutex, oneshot};
use kovi::{Message, RuntimeBot};
use serde_json::{Map, Value, json};
use surf::agent::{ChatMessage, Completer, Completion, CompletionRequest, ProviderUsage, ToolCall};
use surf::qq_port::{
    BoxFuture, DeliverResult, ImageBytes, Outbound, QqAnswer, QqPort, QqQuery, QzoneResult,
    RecallOutcome,
};

use crate::host::llm::{
    ModelPayload, NativeToolCall, assistant_tool_calls_wire, complete_chat_vision,
    is_model_error_response, tool_result_wire, with_purpose,
};
use crate::host::transport::{MessageDestination, MessageTransport, MessageTransportError};
use crate::host::vision::VisionImage;

pub(crate) struct GatewayCompleter;

impl GatewayCompleter {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl Completer for GatewayCompleter {
    fn complete<'a>(
        &'a mut self,
        request: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, String>> {
        Box::pin(async move {
            let model = crate::config::get()
                .server_config()
                .model_name()
                .to_string();
            let (messages, images) = fit_request(request);
            let estimate = wire_token_estimate(&messages);
            let specs = request.tools.clone();
            // tick 回合把输出压到 200 token；其他回合沿用配置里的默认上限。
            let max_output = request.max_output_tokens;
            if images > 0 {
                kovi::log::info!(
                    "[surf] wake chat completion includes {images} image(s) model={model} est_tokens={estimate:.0}"
                );
            }
            let mut payload = with_purpose(
                "surf_wake",
                complete_chat_vision(messages.clone(), &specs, max_output),
            )
            .await;
            if is_model_error_response(&payload.content) {
                // 预算闸只是估算：端点真报超限时，摘掉图片再试一次，别让整轮
                // 因为一张图静默死掉（2026-11-10 的 5,514,572 token 事故）。
                if images > 0 && is_context_overflow(&payload.content) {
                    kovi::log::warn!(
                        "[surf] 端点报上下文超限（估算 {estimate:.0} token），摘掉 {images} 张图重试一次"
                    );
                    let (bare, _) = wire_messages(request, false);
                    let retry =
                        with_purpose("surf_wake", complete_chat_vision(bare, &specs, max_output))
                            .await;
                    if !is_model_error_response(&retry.content) {
                        payload = retry;
                        log_argumentless_tool_calls(&payload.tool_calls);
                        return Ok(completion_from(payload, model));
                    }
                }
                return Err(payload.content);
            }
            log_argumentless_tool_calls(&payload.tool_calls);
            if payload
                .tool_calls
                .iter()
                .any(|call| call.arguments.is_empty() && !takes_no_arguments(&call.name))
            {
                // A tool call whose arguments did not parse can never run: the
                // tool would see an empty object and fail on the missing session
                // key. Ask once more rather than repairing the text — a repaired
                // value (`"dive"` for `diving`) would silently apply a config the
                // model never asked for.
                kovi::log::warn!("[surf] 模型给出的工具参数不是合法 JSON，重新请求一次");
                let retry = with_purpose(
                    "surf_wake",
                    complete_chat_vision(messages, &specs, max_output),
                )
                .await;
                if !is_model_error_response(&retry.content) {
                    log_argumentless_tool_calls(&retry.tool_calls);
                    payload = retry;
                }
            }
            Ok(completion_from(payload, model))
        })
    }
}

fn completion_from(payload: ModelPayload, model: String) -> Completion {
    let usage = payload.usage.map(|usage| ProviderUsage {
        prompt_tokens: usage.prompt_tokens as f64,
        completion_tokens: usage.completion_tokens as f64,
        cached_tokens: usage.cached_tokens.unwrap_or(0) as f64,
    });
    Completion {
        content: payload.content,
        tool_calls: payload
            .tool_calls
            .into_iter()
            .map(|call| {
                let arguments = wire_arguments(&call);
                ToolCall {
                    id: call.id,
                    name: call.name,
                    arguments,
                }
            })
            .collect(),
        finish_reason: payload.finish_reason,
        usage,
        model,
    }
}

/// Arguments handed to the tool loop, with an explicit marker when the
/// provider sent nothing we could parse.
///
/// The model answers `qq_set_wake_config` with `{}` or with a bareword value
/// (`"mode": diving`) often enough to matter. Without the marker the tool ran
/// on an empty object and failed with "key 不能为空", which `turn_guard`
/// classifies as an expected business rejection — so one turn retried it more
/// than ten times. The marker turns that into one distinct protocol error the
/// repeated-error breaker can see, and the text tells the model what was wrong.
fn takes_no_arguments(name: &str) -> bool {
    name == surf::tools::CALL_HANGUP_TOOL
}

fn wire_arguments(call: &NativeToolCall) -> Value {
    // 挂断工具本来就不需要参数；`{}` 是合法调用，不能当成“参数没解析出来”。
    if takes_no_arguments(&call.name) {
        return Value::Object(Map::new());
    }
    if !call.arguments.is_empty() {
        return Value::Object(call.arguments.clone());
    }
    let raw = call.raw_arguments.trim();
    let detail = if raw.is_empty() {
        "没有发出任何字段".to_string()
    } else {
        match serde_json::from_str::<Map<String, Value>>(raw) {
            Err(error) => parse_failure_detail(&error.to_string()).to_string(),
            Ok(_) => "只发了一个空对象".to_string(),
        }
    };
    let mut object = Map::new();
    object.insert(
        surf::tools::BAD_ARGUMENTS_KEY.to_string(),
        Value::String(detail),
    );
    Value::Object(object)
}

/// Chinese label for a serde failure, deliberately free of the words
/// `turn_guard` treats as expected business rejections (参数 / 格式 / invalid /
/// 不能为空 / 令牌 …): this one has to count toward the repeated-error breaker.
fn parse_failure_detail(error: &str) -> &'static str {
    if error.contains("EOF while parsing") {
        "JSON 被截断"
    } else if error.contains("control character") {
        "字符串里有未转义的控制字符"
    } else if error.contains("expected value") {
        "某个字段的字符串值漏了引号"
    } else {
        "JSON 无法解析"
    }
}

/// Diagnose tool calls whose provider arguments did not parse into an object.
///
/// `qq_set_wake_config` fails in production with "key 不能为空" on every call
/// while other tools work, and the audit only sees the parsed map. The shape
/// (empty / object / double-encoded string / other) plus the raw length tells
/// us whether the model sent nothing or our stream assembly dropped it —
/// without logging any argument content.
fn log_argumentless_tool_calls(calls: &[NativeToolCall]) {
    for call in calls {
        if !call.arguments.is_empty() || takes_no_arguments(&call.name) {
            continue;
        }
        let raw = call.raw_arguments.trim();
        let (shape, double_encoded) = argument_shape(raw);
        let error = arguments_parse_error(raw);
        kovi::log::warn!(
            "[surf] tool call {} parsed no arguments: raw_len={} shape={} double_encoded={} parse_error={:?} window={:?}",
            call.name,
            raw.len(),
            shape,
            double_encoded,
            error,
            parse_error_window(raw)
        );
    }
}

/// serde's reason for rejecting object-shaped raw arguments (position and
/// kind only — never the argument text). Empty when the object parses; the
/// caller only asks when the parsed map came back empty.
fn arguments_parse_error(raw: &str) -> String {
    match serde_json::from_str::<Map<String, Value>>(raw) {
        Ok(_) => String::new(),
        Err(error) => error.to_string(),
    }
}

/// Character classes around the parse error, so the log says *what kind* of
/// token broke the JSON (`letter` = bareword, `'` = single-quoted string, …)
/// without recording any argument text.
///
/// Only JSON punctuation is printed as itself; letters, digits and non-ASCII
/// characters are reduced to a class name.
fn parse_error_window(raw: &str) -> Vec<String> {
    // Wide enough to show the whole local structure (keys, punctuation,
    // positions of barewords); content is still reduced to classes.
    const RADIUS: usize = 40;
    let error = match serde_json::from_str::<Map<String, Value>>(raw) {
        Ok(_) => return Vec::new(),
        Err(error) => error,
    };
    // serde columns are 1-based byte offsets; snap to a char boundary first.
    let mut at = error.column().saturating_sub(1).min(raw.len());
    while at > 0 && !raw.is_char_boundary(at) {
        at -= 1;
    }
    let chars: Vec<char> = raw.chars().collect();
    let index = raw[..at].chars().count();
    let start = index.saturating_sub(RADIUS);
    let end = (index + RADIUS + 1).min(chars.len());
    chars[start..end].iter().map(|c| char_class(*c)).collect()
}

/// One character's class: JSON punctuation stays visible (that is what names
/// the malformation), everything else is reduced to a category.
fn char_class(c: char) -> String {
    match c {
        '{' | '}' | '[' | ']' | ':' | ',' | '"' | '\'' | '-' | '+' | '.' | '/' | '\\' => {
            c.to_string()
        }
        '\n' => "newline".into(),
        ' ' | '\t' | '\r' => "space".into(),
        c if c.is_ascii_alphabetic() => "letter".into(),
        c if c.is_ascii_digit() => "digit".into(),
        c if c.is_ascii() => "symbol".into(),
        _ => "cjk".into(),
    }
}

/// Shape of a tool call's raw arguments, for the diagnostic above.
///
/// `"string"` + `double_encoded = true` means the model handed us a JSON
/// string that itself contains the arguments object: our parser stores it as
/// `Map::new()`, which is exactly the "key 不能为空" failure mode. That is a
/// candidate root cause — this function only reports, it does not repair.
fn argument_shape(raw: &str) -> (&'static str, bool) {
    let shape = match raw.chars().next() {
        None => "empty",
        Some('{') => "object",
        Some('"') => "string",
        Some('[') => "array",
        Some(_) => "other",
    };
    let double_encoded = shape == "string"
        && serde_json::from_str::<String>(raw)
            .ok()
            .is_some_and(|inner| serde_json::from_str::<Map<String, Value>>(inner.trim()).is_ok());
    (shape, double_encoded)
}

/// The completion request as wire messages, plus how many images were attached.
///
/// The loop sends a real multi-turn chat (fixed system, runtime system, history
/// `assistant` / `user`, then the tool exchange), so the wire list keeps the
/// exact order it was built in — it can no longer be split into a "leading
/// system/user prefix" and a "tool tail". Images ride on the last user turn:
/// that is the wake's current message, not a history line.
fn wire_messages(request: &CompletionRequest, supports_vision: bool) -> (Vec<Value>, usize) {
    let mut messages: Vec<Value> = request.messages.iter().map(wire_message).collect();
    let mut attached = 0;
    if supports_vision
        && let Some(index) = request
            .messages
            .iter()
            .rposition(|message| message.role == "user" && !message.images.is_empty())
    {
        // Already fetched under the OneBot media cap; this only wraps them as
        // data URLs. A text-only model gets no image parts and no caption call.
        let images: Vec<VisionImage> = request.messages[index]
            .images
            .iter()
            .filter_map(vision_image)
            .collect();
        attached = images.len();
        if attached > 0 {
            messages[index] = user_with_images(&request.messages[index].content, &images);
        }
    }
    (messages, attached)
}

/// 单次请求的 token 预算。
///
/// 端点窗口 1,048,576、completion 上限 1,200，剩下的才是 prompt。取 70 万是
/// 给估算误差留三成：`estimate_tokens` 按 ASCII 4 字符/token 估，base64 这类
/// 高熵文本实际可能更费；真超了还有一次「摘图重试」兜底。
const REQUEST_TOKEN_BUDGET: f64 = 700_000.0;

/// 把请求压进 [`REQUEST_TOKEN_BUDGET`]：先摘图，再丢最早的历史，最后截断
/// 单条超长正文。
///
/// 顺序不是随意的：图片是最贵的单项（一张 256 KiB 的图 ≈ 8.7 万 token），
/// 摘掉它通常就够；历史可以按「轮」丢而不破坏 tool_calls 与 tool 结果的配对；
/// 截断单条消息是最后手段，只在一条工具结果自己就撑爆预算时才用。
fn fit_request(request: &CompletionRequest) -> (Vec<Value>, usize) {
    let supports_vision = crate::config::get().server_config().supports_vision();
    let (mut messages, mut attached) = wire_messages(request, supports_vision);
    let mut estimate = wire_token_estimate(&messages);
    if estimate <= REQUEST_TOKEN_BUDGET {
        return (messages, attached);
    }
    let requested = estimate;
    if attached > 0 {
        messages = wire_messages(request, false).0;
        attached = 0;
        note_images_dropped(&mut messages);
        estimate = wire_token_estimate(&messages);
        kovi::log::warn!(
            "[surf] 请求超预算：估算 {requested:.0} token（上限 {REQUEST_TOKEN_BUDGET:.0}），先摘掉图片，重估 {estimate:.0}"
        );
        if estimate <= REQUEST_TOKEN_BUDGET {
            return (messages, attached);
        }
    }
    let dropped = trim_history(&mut messages, REQUEST_TOKEN_BUDGET);
    if dropped > 0 {
        estimate = wire_token_estimate(&messages);
        kovi::log::warn!("[surf] 摘图后仍超预算，丢掉最早 {dropped} 条历史，重估 {estimate:.0}");
    }
    let cut = truncate_longest_message(&mut messages, REQUEST_TOKEN_BUDGET);
    if cut > 0 {
        estimate = wire_token_estimate(&messages);
        kovi::log::warn!("[surf] 仍超预算，截断最长正文 {cut} 字符，重估 {estimate:.0}");
    }
    (messages, attached)
}

/// 估算 wire 消息的 token 数，口径与 `surf::pricing::estimate_tokens` 一致：
/// ASCII 4 字符/token，其余 1 token/字符。
///
/// 不序列化整份 JSON 再估算：那会为了一个读数再复制一遍几十 MB 的 base64。
fn wire_token_estimate(messages: &[Value]) -> f64 {
    let (wide, narrow) = messages.iter().fold((0_u64, 0_u64), |acc, message| {
        let (wide, narrow) = json_char_counts(message);
        (acc.0 + wide, acc.1 + narrow)
    });
    (wide + narrow.div_ceil(4)) as f64
}

fn json_char_counts(value: &Value) -> (u64, u64) {
    match value {
        Value::String(text) => char_counts(text),
        Value::Array(items) => items.iter().fold((0, 0), |acc, item| {
            let (wide, narrow) = json_char_counts(item);
            (acc.0 + wide, acc.1 + narrow)
        }),
        Value::Object(map) => map.iter().fold((0, 0), |acc, (key, item)| {
            let (key_wide, key_narrow) = char_counts(key);
            let (wide, narrow) = json_char_counts(item);
            (acc.0 + key_wide + wide, acc.1 + key_narrow + narrow)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => (0, 0),
    }
}

fn char_counts(text: &str) -> (u64, u64) {
    text.chars().fold((0_u64, 0_u64), |(wide, narrow), ch| {
        if ch.is_ascii() {
            (wide, narrow + 1)
        } else {
            (wide + 1, narrow)
        }
    })
}

/// 图片被预算摘掉时，在最后一条用户消息上留一句实话，免得她「看见」了空气。
fn note_images_dropped(messages: &mut [Value]) {
    let Some(last_user) = messages
        .iter_mut()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return;
    };
    if let Some(Value::String(text)) = last_user.get_mut("content") {
        text.push_str("\n（本轮图片已因上下文预算省略，看不到。）");
    }
}

/// 从最早的一轮开始丢历史，只在 `user` 边界切：这样不会把 assistant 的
/// tool_calls 和它的 tool 结果拆散。返回丢掉的条数。
fn trim_history(messages: &mut Vec<Value>, budget: f64) -> usize {
    let keep = messages
        .iter()
        .position(|message| message.get("role").and_then(Value::as_str) != Some("system"))
        .unwrap_or(messages.len());
    let mut dropped = 0;
    while wire_token_estimate(messages) > budget {
        let Some(cut) = (keep + 1..messages.len())
            .find(|index| messages[*index].get("role").and_then(Value::as_str) == Some("user"))
        else {
            break;
        };
        dropped += cut - keep;
        messages.drain(keep..cut);
    }
    dropped
}

/// 最后手段：把最长的那条正文按超出的比例截短，最多试四次。返回截掉的字符数。
fn truncate_longest_message(messages: &mut [Value], budget: f64) -> usize {
    let mut cut_total = 0;
    for _ in 0..4 {
        let estimate = wire_token_estimate(messages);
        if estimate <= budget {
            break;
        }
        let mut longest: Option<(usize, usize)> = None;
        for (index, message) in messages.iter().enumerate() {
            let Some(Value::String(text)) = message.get("content") else {
                continue;
            };
            let chars = text.chars().count();
            match longest {
                Some((_, best)) if best >= chars => {}
                _ => longest = Some((index, chars)),
            }
        }
        let Some((index, chars)) = longest else {
            break;
        };
        let ratio = ((estimate - budget) / estimate).clamp(0.0, 1.0);
        let cut = (((chars as f64) * ratio).ceil() as usize).max(1).min(chars);
        let keep_chars = chars - cut;
        let Some(Value::String(text)) = messages[index].get_mut("content") else {
            break;
        };
        let kept: String = text.chars().take(keep_chars).collect();
        *text = format!("{kept}\n…（内容过长，已截断 {cut} 字符）");
        cut_total += cut;
    }
    cut_total
}

/// 端点明确说「超上下文」。这句是供应商原文，只在 400 里出现。
fn is_context_overflow(content: &str) -> bool {
    let lowered = content.to_ascii_lowercase();
    lowered.contains("maximum context length") || lowered.contains("context_length_exceeded")
}

fn user_with_images(text: &str, images: &[VisionImage]) -> Value {
    let mut parts = vec![json!({"type": "text", "text": text})];
    parts.extend(images.iter().map(|image| {
        json!({
            "type": "image_url",
            "image_url": {"url": image.url, "detail": "high"},
        })
    }));
    json!({"role": "user", "content": parts})
}

fn vision_image(image: &surf::qq_port::ImageBytes) -> Option<VisionImage> {
    let payload = image.base64.trim().trim_start_matches("base64://");
    if payload.is_empty() {
        return None;
    }
    let mime = match image.mime.as_str() {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" => image.mime.as_str(),
        _ => "image/jpeg",
    };
    Some(VisionImage {
        url: format!("data:{mime};base64,{payload}"),
    })
}

/// One `ChatMessage` as its wire shape. `assistant` + `tool_calls` and
/// `role: "tool"` results keep the tool loop; everything else is plain text.
fn wire_message(message: &ChatMessage) -> Value {
    if message.role == "tool" {
        return tool_result_wire(&message.tool_call_id, &message.content);
    }
    if !message.tool_calls.is_empty() {
        let calls: Vec<NativeToolCall> = message
            .tool_calls
            .iter()
            .map(|call| NativeToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: Map::new(),
                raw_arguments: call.arguments.to_string(),
            })
            .collect();
        return assistant_tool_calls_wire(&message.content, &calls);
    }
    json!({
        "role": message.role,
        "content": message.content,
    })
}

pub(crate) struct KoviPort {
    pub(crate) bot: Arc<RuntimeBot>,
    /// Wake preload (`load_wake_images`) spends this pool.
    wake_images_left: usize,
    /// `qq_get_message_images` and other on-demand fetches spend this pool.
    /// Kept separate so a full wake preload cannot starve the current message.
    tool_images_left: usize,
    spend_tool_budget: bool,
    tool_reads: Option<surf::qq_port::ToolReads>,
}

impl KoviPort {
    pub(crate) fn new(bot: Arc<RuntimeBot>) -> Self {
        let media = crate::config::get()
            .model()
            .intrinsic()
            .runtime_config()
            .media;
        let n = media.max_images_per_turn.clamp(1, 5);
        Self {
            bot,
            wake_images_left: n,
            tool_images_left: n,
            spend_tool_budget: false,
            tool_reads: None,
        }
    }

    /// Switch subsequent image fetches onto the on-demand tool budget.
    pub(crate) fn for_tools(mut self) -> Self {
        self.spend_tool_budget = true;
        self.tool_reads = Some(Default::default());
        self
    }
}

/// 工具读请求的总预算，涵盖入队和回包。不要直接 await Kovi 的 get_*：
/// 桥接仍在线却漏掉回包时，它们会无限等待。
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) type OneBotQueue = kovi::tokio::sync::mpsc::Sender<kovi::types::ApiAndOneshot>;

async fn read_onebot(
    queue: &OneBotQueue,
    action: &str,
    params: Value,
    budget: Duration,
) -> Result<Value, String> {
    kovi::tokio::time::timeout(budget, request_onebot(queue, action, params))
        .await
        .map_err(|_| format!("{action} 查询超时"))?
}

pub(super) async fn query_onebot(
    queue: &OneBotQueue,
    query: QqQuery,
    budget: Duration,
) -> QqAnswer {
    let started = kovi::tokio::time::Instant::now();
    let (action, params) = match query {
        QqQuery::GetMsg { message_id } => {
            let Ok(id) = i32::try_from(message_id) else {
                return QqAnswer::Error("message_id 超出 OneBot 的 i32".into());
            };
            ("get_msg", json!({"message_id": id}))
        }
        QqQuery::GroupMemberCount { group_id } => (
            "get_group_info",
            json!({"group_id": group_id, "no_cache": false}),
        ),
        QqQuery::GroupMembers { group_id } => {
            ("get_group_member_list", json!({"group_id": group_id}))
        }
        QqQuery::GroupList => ("get_group_list", json!({})),
        QqQuery::LoginInfo => ("get_login_info", json!({})),
        QqQuery::Forward { ref id } => ("get_forward_msg", json!({"id": id})),
        QqQuery::GroupHistory { group_id, count } => (
            "get_group_msg_history",
            json!({"group_id": group_id, "count": count}),
        ),
        QqQuery::FriendHistory { user_id, count } => (
            "get_friend_msg_history",
            json!({"user_id": user_id, "count": count}),
        ),
        QqQuery::UserProfile { user_id, group_id } => {
            // 群名片优先，至少留一半预算给昵称回退。两次尝试共用一次查询的时限。
            if let Some(group_id) = group_id
                && let Ok(data) = read_onebot(
                    queue,
                    "get_group_member_info",
                    json!({"group_id": group_id, "user_id": user_id, "no_cache": false}),
                    budget / 2,
                )
                .await
            {
                return QqAnswer::Json(data);
            }
            (
                "get_stranger_info",
                json!({"user_id": user_id, "no_cache": false}),
            )
        }
        QqQuery::Image { .. } => return QqAnswer::Error("图片查询必须走带额度的端口".into()),
    };
    let remaining = budget.saturating_sub(started.elapsed());
    let data = match read_onebot(queue, action, params, remaining).await {
        Ok(data) => data,
        Err(error) => return QqAnswer::Error(error),
    };
    match query {
        QqQuery::GroupMemberCount { .. } => {
            match surf::qq_port::member_count_of(&surf::js::Val::from_json(&data)) {
                Some(n) => QqAnswer::Count(n as u64),
                None => QqAnswer::Json(data),
            }
        }
        QqQuery::GroupMembers { .. } => member_ids(&data),
        _ => QqAnswer::Json(data),
    }
}

impl QqPort for KoviPort {
    fn tool_reads(&mut self) -> Option<&mut surf::qq_port::ToolReads> {
        self.tool_reads.as_mut()
    }

    fn dial_call<'a>(&'a mut self, target: i64) -> BoxFuture<'a, DeliverResult> {
        Box::pin(async move {
            let Some(bridge) = crate::qq_call::bridge() else {
                return DeliverResult::Unsupported;
            };
            match bridge.dial(target).await {
                Ok(()) => DeliverResult::Sent { message_id: None },
                Err(error) => DeliverResult::Failed {
                    error: error.to_string(),
                },
            }
        })
    }

    fn post_qzone<'a>(
        &'a mut self,
        content: &'a str,
        images: Vec<ImageBytes>,
    ) -> BoxFuture<'a, QzoneResult> {
        let bot = Arc::clone(&self.bot);
        let content = content.to_string();
        Box::pin(async move { crate::host::qzone::post(&bot, content, images).await })
    }

    fn delete_qzone<'a>(&'a mut self, tid: &'a str) -> BoxFuture<'a, QzoneResult> {
        let bot = Arc::clone(&self.bot);
        let tid = tid.to_string();
        Box::pin(async move { crate::host::qzone::delete(&bot, tid).await })
    }

    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer> {
        let bot = Arc::clone(&self.bot);
        if let QqQuery::Image { file, url } = query {
            let left = if self.spend_tool_budget {
                &mut self.tool_images_left
            } else {
                &mut self.wake_images_left
            };
            if *left == 0 {
                return Box::pin(async {
                    QqAnswer::Error(surf::qq_port::IMAGE_BUDGET_ERROR.into())
                });
            }
            let limits = crate::config::get()
                .model()
                .intrinsic()
                .runtime_config()
                .media;
            *left = left.saturating_sub(1);
            return Box::pin(async move {
                fetch_image_bytes(&bot, file, url, limits.max_bytes, limits.max_pixels).await
            });
        }
        Box::pin(async move { query_onebot(&bot.api_tx, query, QUERY_TIMEOUT).await })
    }

    fn prefer_tool_image_budget(&mut self) {
        self.spend_tool_budget = true;
    }

    fn deliver<'a>(&'a mut self, item: &'a Outbound) -> BoxFuture<'a, DeliverResult> {
        if !crate::config::get().surf_rollout().tick_open() {
            return Box::pin(async { DeliverResult::Unsupported });
        }
        let bot = Arc::clone(&self.bot);
        let item = item.clone();
        Box::pin(async move { deliver_onebot(&bot, &item).await })
    }

    fn supports_typo_recall(&self) -> bool {
        crate::config::get().surf_rollout().tick_open()
    }

    fn recall_typo<'a>(&'a mut self, message_id: i32) -> BoxFuture<'a, RecallOutcome> {
        Box::pin(request_typo_recall(
            &self.bot.api_tx,
            self.supports_typo_recall(),
            message_id,
        ))
    }

    fn show_typing<'a>(&'a mut self, user_id: i64) -> BoxFuture<'a, ()> {
        let queue = &self.bot.api_tx;
        Box::pin(async move {
            let start = kovi::tokio::time::Instant::now();
            let receipt = request_typing(queue, user_id).await;
            kovi::log::info!(
                "[surf] set_input_status {receipt} elapsed_ms={}",
                start.elapsed().as_millis()
            );
        })
    }

    fn deliver_voice<'a>(
        &'a mut self,
        key: &'a str,
        text: &'a str,
        _reply_to: Option<&'a str>,
    ) -> BoxFuture<'a, DeliverResult> {
        if !crate::config::get().qq_voice().enabled() {
            return Box::pin(async { DeliverResult::Unsupported });
        }
        let bot = Arc::clone(&self.bot);
        let key = key.to_string();
        let text = text.to_string();
        Box::pin(async move {
            let Some(destination) = destination(&key) else {
                return DeliverResult::Failed {
                    error: "key 格式应为 group:群号 或 private:QQ号".into(),
                };
            };
            match crate::qq_voice::build_message(&text).await {
                Ok(message) => {
                    transport_result(MessageTransport::new(&bot).send(destination, message).await)
                }
                Err(error) => {
                    tracing::warn!("语音消息生成失败: {error}");
                    DeliverResult::Failed { error }
                }
            }
        })
    }
}

/// Kovi 的 delete_msg 不等待回执，错字更正必须等到 NapCat 明确确认。
async fn request_typo_recall(queue: &OneBotQueue, enabled: bool, message_id: i32) -> RecallOutcome {
    if !enabled || message_id <= 0 {
        return RecallOutcome::Rejected;
    }
    let params = json!({"message_id": message_id});
    match request_onebot_reply(queue, "delete_msg", params).await {
        Ok(Ok(reply)) if reply.status == "ok" && reply.retcode == 0 && reply.data.is_null() => {
            RecallOutcome::Recalled
        }
        Ok(Err(reply)) if reply.status == "failed" => RecallOutcome::Rejected,
        _ => RecallOutcome::Unknown,
    }
}

/// NapCat `set_input_status` 的参数。
///
/// 协议契约（2026-09-26 真机核过，2026-11-30 回归）：`user_id` 必须是**字符串**，
/// 写成数字协议端不认；`event_type = 1` 点亮"对方正在输入…"，客户端几秒后自己淡掉。
/// 我们**不发**"停止"（漏一次就会把对方卡在"正在输入"上，NapCat issue #763）。
fn input_status_params(user_id: i64) -> Value {
    json!({
        "user_id": user_id.to_string(),
        "event_type": 1,
    })
}

/// 只记录固定分类和两层数字码。NapCat 受理不代表对方客户端已经展示。
async fn request_typing(queue: &OneBotQueue, user_id: i64) -> String {
    let reply = request_onebot_reply(queue, "set_input_status", input_status_params(user_id)).await;
    let (accepted, response) = match reply {
        Ok(Ok(response)) => (true, response),
        Ok(Err(response)) => (false, response),
        Err(_) => return "outcome=unknown retcode=- result=-".into(),
    };
    let retcode = response.retcode;
    let result = response.data.get("result").and_then(Value::as_i64);
    let outcome = match (accepted, retcode, result) {
        (true, 0, Some(0)) => "ok",
        (true, 0, None) => "unknown",
        _ => "failed",
    };
    let result = result.map_or_else(|| "-".into(), |code| code.to_string());
    format!("outcome={outcome} retcode={retcode} result={result}")
}

fn member_ids(data: &Value) -> QqAnswer {
    let Some(items) = data.as_array() else {
        return QqAnswer::Json(data.clone());
    };
    let ids = items
        .iter()
        .filter_map(|item| {
            item.get("user_id").and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            })
        })
        .collect();
    QqAnswer::MemberIds(ids)
}

fn send_chain() -> &'static Mutex<()> {
    static CHAIN: OnceLock<Mutex<()>> = OnceLock::new();
    CHAIN.get_or_init(|| Mutex::new(()))
}

pub(crate) async fn raw_api(
    bot: &RuntimeBot,
    action: &str,
    params: Value,
) -> Result<Value, String> {
    request_onebot(&bot.api_tx, action, params).await
}

pub(crate) async fn request_onebot(
    queue: &OneBotQueue,
    action: &str,
    params: Value,
) -> Result<Value, String> {
    match request_onebot_reply(queue, action, params).await? {
        Ok(response) => Ok(response.data),
        Err(rejected) => Err(format!(
            "{action} status={} retcode={}",
            rejected.status, rejected.retcode
        )),
    }
}

/// 外层错误表示传输失败，内层保留 Kovi 按 status 区分的成功或拒绝回执。
async fn request_onebot_reply(
    queue: &OneBotQueue,
    action: &str,
    params: Value,
) -> Result<Result<kovi::ApiReturn, kovi::ApiReturn>, String> {
    let (response_tx, response_rx) = oneshot::channel();
    let request = SendApi::new(action, params);
    match kovi::tokio::time::timeout(
        Duration::from_secs(5),
        queue.send((request, Some(response_tx))),
    )
    .await
    {
        Ok(Ok(())) => {}
        _ => return Err(format!("{action} 请求队列不可用")),
    }
    match kovi::tokio::time::timeout(Duration::from_secs(15), response_rx).await {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(_)) => Err(format!("{action} 响应通道关闭")),
        Err(_) => Err(format!("{action} 超时")),
    }
}

async fn deliver_onebot(bot: &RuntimeBot, item: &Outbound) -> DeliverResult {
    let _guard = send_chain().lock().await;
    match item {
        Outbound::Text {
            key,
            text,
            reply_to,
            at_user,
        } => {
            let Some(destination) = destination(key) else {
                return DeliverResult::Failed {
                    error: "key 格式应为 group:群号 或 private:QQ号".into(),
                };
            };
            let mut message = Message::new();
            if let Some(reply) = reply_to {
                message.push(Segment::new("reply", json!({"id": reply})));
            }
            if let Some(at) = at_user {
                message.push(Segment::new("at", json!({"qq": at})));
            }
            message.push(Segment::new("text", json!({"text": text})));
            transport_result(MessageTransport::new(bot).send(destination, message).await)
        }
        Outbound::Poke {
            key,
            target_user_id,
        } => {
            let Some((kind, id)) = split_key(key) else {
                return DeliverResult::Failed {
                    error: "key 格式应为 group:群号 或 private:QQ号".into(),
                };
            };
            let (action, params) = if kind == "group" {
                let Ok(user_id) = target_user_id.parse::<i64>() else {
                    return DeliverResult::Failed {
                        error: "targetUserId 必须是正整数 QQ 号".into(),
                    };
                };
                ("group_poke", json!({"group_id": id, "user_id": user_id}))
            } else {
                ("send_poke", json!({"user_id": id}))
            };
            match raw_api(bot, action, params).await {
                Ok(_) => DeliverResult::Sent { message_id: None },
                Err(error) => DeliverResult::Failed { error },
            }
        }
        Outbound::Sticker {
            key,
            sticker_id,
            image_base64,
            image_url,
            reply_to,
        } => {
            let Some(destination) = destination(key) else {
                return DeliverResult::Failed {
                    error: "key 格式应为 group:群号 或 private:QQ号".into(),
                };
            };
            let limits = crate::config::get()
                .model()
                .intrinsic()
                .runtime_config()
                .media;
            let Some(payload) = sticker_base64(
                bot,
                image_base64,
                image_url,
                limits.max_bytes,
                limits.max_pixels,
            )
            .await
            else {
                return DeliverResult::Failed {
                    error: format!("表情 {sticker_id} 没有可发送的图片"),
                };
            };
            let mut message = Message::new();
            if let Some(reply) = reply_to {
                message.push(Segment::new("reply", json!({"id": reply})));
            }
            message.push(Segment::new(
                "image",
                json!({"file": format!("base64://{payload}")}),
            ));
            transport_result(MessageTransport::new(bot).send(destination, message).await)
        }
        Outbound::Image {
            key,
            message_id,
            image_base64,
            image_url,
            reply_to,
        } => {
            let Some(destination) = destination(key) else {
                return DeliverResult::Failed {
                    error: "key 格式应为 group:群号 或 private:QQ号".into(),
                };
            };
            let limits = crate::config::get()
                .model()
                .intrinsic()
                .runtime_config()
                .media;
            let Some(payload) = sticker_base64(
                bot,
                image_base64,
                image_url,
                limits.max_bytes,
                limits.max_pixels,
            )
            .await
            else {
                return DeliverResult::Failed {
                    error: format!("图片 {message_id} 没有可发送的图片数据"),
                };
            };
            let mut message = Message::new();
            if let Some(reply) = reply_to {
                message.push(Segment::new("reply", json!({"id": reply})));
            }
            message.push(Segment::new(
                "image",
                json!({"file": format!("base64://{payload}")}),
            ));
            transport_result(MessageTransport::new(bot).send(destination, message).await)
        }
    }
}

fn transport_result(result: Result<i32, MessageTransportError>) -> DeliverResult {
    match result {
        Ok(id) => DeliverResult::Sent {
            message_id: Some(i64::from(id)),
        },
        Err(error) => {
            let text = error.to_string();
            DeliverResult::Failed {
                error: if error.is_indeterminate() {
                    format!("投递结果不确定，已保留未记为已发送，不会自动重试：{text}")
                } else {
                    text
                },
            }
        }
    }
}

fn destination(key: &str) -> Option<MessageDestination> {
    let (kind, id) = split_key(key)?;
    match kind {
        "group" => Some(MessageDestination::Group(id)),
        "private" => Some(MessageDestination::Private(id)),
        _ => None,
    }
}

fn split_key(key: &str) -> Option<(&str, i64)> {
    let (kind, id) = key.split_once(':')?;
    let id = id.parse().ok()?;
    (id > 0).then_some((kind, id))
}

async fn sticker_base64(
    bot: &RuntimeBot,
    image_base64: &Option<String>,
    image_url: &Option<String>,
    max_bytes: usize,
    max_pixels: u64,
) -> Option<String> {
    if let Some(raw) = image_base64.as_deref().filter(|raw| !raw.is_empty()) {
        return Some(raw.trim().trim_start_matches("base64://").to_string());
    }
    let url = image_url.as_deref().filter(|url| !url.is_empty())?;
    match fetch_image_bytes(bot, None, Some(url.to_string()), max_bytes, max_pixels).await {
        QqAnswer::Image { base64, .. } => Some(base64),
        _ => None,
    }
}

/// 送进模型上下文的单图字节预算。
///
/// 这个端点的视觉输入按普通文本计 token：data URL 里的 base64 是 ASCII，
/// 约 4 字符/token，所以一张图 ≈ `bytes × 4/3 ÷ 4 = bytes/3` 个 token。
/// 2026-11-10 线上那张图顶到了配置上限 8 MiB，折算约 280 万 token，比
/// 1,048,576 的上下文窗口还大；当时同一个 base64 又在工具结果里重复了一遍，
/// 合计 5,514,572 token，整轮以 400 失败。
///
/// 256 KiB → 单图约 8.7 万 token，四张图 35 万，给对话与工具结果留足余量。
const WIRE_IMAGE_BYTES: usize = 256 * 1024;

/// 视觉输入的有效像素上限。字节预算是硬约束，像素上限只决定这 256 KiB
/// 花在分辨率还是压缩质量上；再高的分辨率也会被重编码掉。
const WIRE_IMAGE_PIXELS: u64 = 1_000_000;

/// 配置上限与上行预算取小：进来的图允许大，送出去的必须小。
fn wire_limits(max_bytes: usize, max_pixels: u64) -> (usize, u64) {
    (
        max_bytes.min(WIRE_IMAGE_BYTES),
        max_pixels.min(WIRE_IMAGE_PIXELS),
    )
}

async fn fetch_image_bytes(
    bot: &RuntimeBot,
    file: Option<String>,
    url: Option<String>,
    max_bytes: usize,
    max_pixels: u64,
) -> QqAnswer {
    // 配置里的上限是「允许多大进来」，WIRE_* 是「实际送多大出去」：
    // 下载与解码必须先接住大图，才有机会把它缩小。
    let (wire_bytes, wire_pixels) = wire_limits(max_bytes, max_pixels);
    let mut resolved = url.filter(|value| !value.is_empty());
    if let Some(file) = file
        .as_deref()
        .filter(|file| crate::image_security::is_safe_onebot_image_file(file))
    {
        match read_onebot(
            &bot.api_tx,
            "get_image",
            json!({"file":file}),
            QUERY_TIMEOUT,
        )
        .await
        {
            Ok(response) => {
                if let Some(found) = response.get("url").and_then(Value::as_str) {
                    resolved = Some(found.to_string());
                } else if let Some(encoded) = response
                    .get("base64")
                    .or_else(|| response.get("file"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.starts_with("http"))
                {
                    // 这条路以前只查字节上限、完全不做缩放，是唯一能绕过
                    // 像素预算的入口；现在和 URL 那条路走同一段重编码。
                    return shrink_base64_image(encoded, max_bytes, wire_bytes, wire_pixels).await;
                }
            }
            Err(error) => {
                if resolved.is_none() {
                    return QqAnswer::Error(error);
                }
            }
        }
    }
    let Some(url) = resolved.filter(|value| crate::image_security::is_supported_url(value)) else {
        return QqAnswer::Missing;
    };
    let materialized = match crate::image_security::materialize_image_url(&url, max_bytes).await {
        Ok(image) => image,
        Err(error) => return QqAnswer::Error(error.to_string()),
    };
    shrink_data_url(materialized.data_url, max_bytes, wire_bytes, wire_pixels).await
}

/// 把 data URL 重编码到上行预算之内。
async fn shrink_data_url(
    data_url: String,
    input_bytes: usize,
    output_bytes: usize,
    max_pixels: u64,
) -> QqAnswer {
    let scaled = match kovi::tokio::task::spawn_blocking(move || {
        crate::image_security::shrink_image_data_url(
            &data_url,
            input_bytes,
            output_bytes,
            max_pixels,
        )
    })
    .await
    {
        Ok(Ok(url)) => url,
        Ok(Err(error)) => return QqAnswer::Error(error.to_string()),
        Err(error) => return QqAnswer::Error(format!("图片解码任务失败: {error}")),
    };
    bounded_data_url(&scaled, output_bytes)
}

/// `get_image` 回来的裸 base64：先按签名补上真实格式，再走同一条缩图路径。
async fn shrink_base64_image(
    payload: &str,
    input_bytes: usize,
    output_bytes: usize,
    max_pixels: u64,
) -> QqAnswer {
    let payload = payload.trim().trim_start_matches("base64://");
    if payload.is_empty() {
        return QqAnswer::Missing;
    }
    let mime = sniff_base64_mime(payload);
    shrink_data_url(
        format!("data:{mime};base64,{payload}"),
        input_bytes,
        output_bytes,
        max_pixels,
    )
    .await
}

/// 从 base64 前缀判图片真实类型：解前 24 个字符（18 字节）就够看签名。
///
/// 声明错格式会被 `decode_validated_image_data_url` 的签名校验拒绝。
fn sniff_base64_mime(payload: &str) -> &'static str {
    let head: String = payload.chars().take(24).collect();
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(head.as_bytes()) else {
        return "image/jpeg";
    };
    crate::image_security::image_mime_from_signature(&bytes).unwrap_or("image/jpeg")
}

/// 把 data URL 拆回 mime + base64，并再确认一次上行预算。
fn bounded_data_url(data_url: &str, output_bytes: usize) -> QqAnswer {
    let Some((header, payload)) = data_url.split_once(',') else {
        return QqAnswer::Error("图片数据不是 data URL".into());
    };
    let mime = header
        .trim_start_matches("data:")
        .split(';')
        .next()
        .unwrap_or("image/jpeg")
        .to_string();
    bounded_base64(&mime, payload, output_bytes)
}

fn bounded_base64(mime: &str, payload: &str, max_bytes: usize) -> QqAnswer {
    let payload = payload.trim().trim_start_matches("base64://");
    if payload.len().saturating_mul(3) / 4 > max_bytes {
        return QqAnswer::Error(format!("图片超过 {max_bytes} 字节上限"));
    }
    QqAnswer::Image {
        mime: mime.to_string(),
        base64: payload.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use base64::Engine as _;

    use surf::agent::{ChatMessage, Completer, CompletionRequest};
    use surf::qq_port::ImageBytes;

    use super::{
        GatewayCompleter, QqAnswer, REQUEST_TOKEN_BUDGET, WIRE_IMAGE_BYTES, WIRE_IMAGE_PIXELS,
        fit_request, shrink_base64_image, wire_limits, wire_token_estimate,
    };
    use crate::host::llm::wire::MODEL_FAILURE_RESPONSE_PREFIX;
    use crate::model::llm_mock::{MockPayload, with_mock_payload_model};

    /// Same 1x1 PNG the surf wake test feeds the OneBot port.
    const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="; // pragma: allowlist secret (1x1 PNG test fixture)

    #[tokio::test]
    async fn onebot_read_bounds_enqueue_and_a_missing_reply() {
        use super::{QqQuery, query_onebot};
        use kovi::tokio::{
            sync::mpsc,
            time::{Duration, timeout},
        };

        // 留着接收端、一直不消费：首次调用会卡在回包，第二次会卡在入队。
        let (tx, mut rx) = mpsc::channel(1);
        for _ in 0..2 {
            let query = QqQuery::GroupMembers { group_id: 42 };
            let result = timeout(
                Duration::from_secs(1),
                query_onebot(&tx, query, Duration::from_millis(10)),
            )
            .await
            .expect("查询必须在预算内结束");
            assert!(matches!(result, QqAnswer::Error(error)
                if error.contains("get_group_member_list") && error.contains("超时")));
        }
        let (request, reply) = rx.try_recv().expect("首条请求进队");
        assert_eq!(request.action, "get_group_member_list");
        assert!(reply.unwrap().is_closed());
        assert!(rx.try_recv().is_err());
    }

    struct Restore(crate::config::ModelConfig);

    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = crate::config::install(self.0.clone());
        }
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            messages: vec![
                ChatMessage {
                    role: "system".into(),
                    content: "system".into(),
                    tool_calls: Vec::new(),
                    tool_call_id: String::new(),
                    images: Vec::new(),
                },
                ChatMessage {
                    role: "user".into(),
                    content: "看这张".into(),
                    tool_calls: Vec::new(),
                    tool_call_id: String::new(),
                    images: vec![ImageBytes {
                        mime: "image/png".into(),
                        base64: TINY_PNG.into(),
                    }],
                },
            ],
            tools: Vec::new(),
            max_output_tokens: None,
        }
    }

    async fn captured_body(supports_vision: bool) -> serde_json::Value {
        let source = format!(
            "[server_config]\nmodel_name = \"deepseek-flash\"\nsupports_vision = {supports_vision}\nrequires_auth = false\nenabled = true\nwire_api = \"chat_completions\"\n\n[vision]\nprovider = \"intrinsic\"\n"
        );
        let config = crate::config::validate_candidate(&source).expect("候选配置应合法");
        crate::config::install(config).expect("应安装测试配置");
        let seen = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&seen);
        with_mock_payload_model(
            "surf vision",
            move |body| {
                *sink.lock().expect("capture") = Some(body.clone());
                MockPayload {
                    content: String::new(),
                    tool_calls: Vec::new(),
                }
            },
            async {
                let mut completer = GatewayCompleter::new();
                let request = request();
                completer
                    .complete(&request)
                    .await
                    .expect("mocked completion");
            },
        )
        .await;
        seen.lock()
            .expect("capture")
            .clone()
            .expect("the mock should see the chat completion body")
    }

    #[test]
    fn unparseable_tool_arguments_are_re_asked_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use serde_json::{Map, Value};

        use super::NativeToolCall;

        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        let source = "[server_config]\nmodel_name = \"deepseek-flash\"\nsupports_vision = false\nrequires_auth = false\nenabled = true\nwire_api = \"chat_completions\"\n";
        let config = crate::config::validate_candidate(source).expect("候选配置应合法");
        crate::config::install(config).expect("应安装测试配置");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let completion = kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async move {
                with_mock_payload_model(
                    "surf argument retry",
                    move |_body| {
                        let attempt = seen.fetch_add(1, Ordering::SeqCst);
                        // First answer: the model's dropped-quote failure. Second:
                        // a call it can actually make.
                        let (id, arguments, raw) = if attempt == 0 {
                            (
                                "call_1",
                                Map::new(),
                                r#"{"key":"private:1","config":{"mode": dive"}}"#.to_string(),
                            )
                        } else {
                            let mut map = Map::new();
                            map.insert("key".into(), Value::String("private:1".into()));
                            ("call_2", map, r#"{"key":"private:1"}"#.to_string())
                        };
                        MockPayload {
                            content: String::new(),
                            tool_calls: vec![NativeToolCall {
                                id: id.into(),
                                name: "qq_set_wake_config".into(),
                                arguments,
                                raw_arguments: raw,
                            }],
                        }
                    },
                    async {
                        let mut completer = GatewayCompleter::new();
                        completer
                            .complete(&request())
                            .await
                            .expect("mocked completion")
                    },
                )
                .await
            });
        assert_eq!(calls.load(Ordering::SeqCst), 2, "must re-ask exactly once");
        assert_eq!(completion.tool_calls[0].id, "call_2");
        assert_eq!(
            completion.tool_calls[0].arguments.get("key"),
            Some(&Value::String("private:1".into()))
        );
    }

    #[test]
    fn unparseable_arguments_become_one_explicit_protocol_error() {
        use serde_json::{Map, Value};

        use super::{NativeToolCall, parse_failure_detail, wire_arguments};
        let call = |arguments: Map<String, Value>, raw: &str| NativeToolCall {
            id: "call_1".into(),
            name: "qq_set_wake_config".into(),
            arguments,
            raw_arguments: raw.into(),
        };
        // A bareword value: the model's `"mode": diving` failure.
        let marked = wire_arguments(&call(
            Map::new(),
            r#"{"key":"private:1","config":{"mode": diving}}"#,
        ));
        assert_eq!(
            marked
                .get(surf::tools::BAD_ARGUMENTS_KEY)
                .and_then(Value::as_str),
            Some("某个字段的字符串值漏了引号")
        );
        // A literal empty object.
        let marked = wire_arguments(&call(Map::new(), "{}"));
        assert_eq!(
            marked
                .get(surf::tools::BAD_ARGUMENTS_KEY)
                .and_then(Value::as_str),
            Some("只发了一个空对象")
        );
        // No arguments at all.
        let marked = wire_arguments(&call(Map::new(), ""));
        assert_eq!(
            marked
                .get(surf::tools::BAD_ARGUMENTS_KEY)
                .and_then(Value::as_str),
            Some("没有发出任何字段")
        );
        // Parsed arguments pass through untouched.
        let mut good = Map::new();
        good.insert("key".into(), Value::String("private:1".into()));
        let mut expected = Map::new();
        expected.insert("key".into(), Value::String("private:1".into()));
        assert_eq!(
            wire_arguments(&call(good, r#"{"key":"private:1"}"#)),
            Value::Object(expected)
        );
        // The label must not look like a business rejection to turn_guard.
        for detail in [
            parse_failure_detail("EOF while parsing a string at line 1 column 3"),
            parse_failure_detail("expected value at line 1 column 86"),
            parse_failure_detail("control character found while parsing a string"),
            parse_failure_detail("invalid type: string"),
        ] {
            assert!(
                !surf::turn_guard::is_expected_tool_error(detail),
                "{detail}"
            );
        }
    }

    #[test]
    fn parse_error_window_names_the_token_without_text() {
        use super::parse_error_window;
        assert!(parse_error_window(r#"{"key":"x"}"#).is_empty());
        // A bareword where a value belongs: the window shows letters, not text.
        let window = parse_error_window(r#"{"key":"x","mode": diving}"#);
        assert!(window.contains(&"letter".to_string()), "{window:?}");
        assert!(
            !window.iter().any(|item| item.contains("diving")),
            "{window:?}"
        );
        // A single-quoted string names the quote itself.
        let window = parse_error_window(r#"{"key":"x","mode": 'diving'}"#);
        assert!(window.contains(&"'".to_string()), "{window:?}");
        // A truncated object ends the window at the closing quote it wanted.
        let window = parse_error_window("{\"key\":\"x");
        assert!(window.contains(&"\"".to_string()), "{window:?}");
    }

    #[test]
    fn arguments_parse_error_reports_position_without_content() {
        use super::arguments_parse_error;
        assert!(arguments_parse_error(r#"{"key":"x"}"#).is_empty());
        let truncated = arguments_parse_error(r#"{"key":"x","#);
        assert!(truncated.contains("EOF"), "{truncated}");
        assert!(!truncated.contains('x'), "{truncated}");
        // A literal newline inside a string is the shape we see in
        // production tool calls; the diagnostic must name it, not print it.
        let bad = arguments_parse_error("{\"key\": \"a\nb\"}");
        assert!(bad.contains("control character"), "{bad}");
        assert!(bad.contains("line 2"), "{bad}");
        // serde's message is position + kind only: no argument text leaks.
        assert!(!bad.contains("key"), "{bad}");
    }

    #[test]
    fn argument_shape_separates_empty_from_double_encoded_arguments() {
        use super::argument_shape;
        assert_eq!(argument_shape(""), ("empty", false));
        assert_eq!(argument_shape("{}"), ("object", false));
        assert_eq!(argument_shape(r#"{"key":"private:1"}"#), ("object", false));
        assert_eq!(argument_shape("[1]"), ("array", false));
        assert_eq!(
            argument_shape(r#""{\"key\":\"private:1\"}""#),
            ("string", true)
        );
        assert_eq!(argument_shape(r#""just text""#), ("string", false));
    }

    fn message(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: String::new(),
            images: Vec::new(),
        }
    }

    fn history_request() -> CompletionRequest {
        let mut assistant_call = message("assistant", "");
        assistant_call.tool_calls = vec![surf::agent::ToolCall {
            id: "t1".into(),
            name: "qq_mark_read".into(),
            arguments: serde_json::json!({"throughSeq": 2}),
        }];
        let mut tool_result = message("tool", "{\"ok\":true}");
        tool_result.tool_call_id = "t1".into();
        let mut current = message("user", "[甲] 看这张");
        current.images = vec![ImageBytes {
            mime: "image/png".into(),
            base64: TINY_PNG.into(),
        }];
        CompletionRequest {
            // The history window can start with her own line (a proactive
            // message earlier), so her turn may precede the first user turn.
            messages: vec![
                message("system", "fixed"),
                message("system", "runtime context"),
                message("assistant", "刚忙完"),
                message("user", "[甲] 你在吗"),
                message("assistant", "我在"),
                current,
                assistant_call,
                tool_result,
            ],
            tools: Vec::new(),
            max_output_tokens: None,
        }
    }

    /// The wire list keeps the order the loop built: fixed system, runtime
    /// system, real history, then the current turn and the tool exchange.
    /// Images ride the current (last) user turn, never a history line.
    ///
    /// Mutation: bring back the old "leading prefix + tool tail" split → the
    /// assistant/user history order breaks and this goes red.
    #[test]
    fn multi_turn_history_keeps_wire_order_and_images_ride_the_current_turn() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        let body = kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let source = "[server_config]\nmodel_name = \"deepseek-flash\"\nsupports_vision = true\nrequires_auth = false\nenabled = true\nwire_api = \"chat_completions\"\n\n[vision]\nprovider = \"intrinsic\"\n";
                let config = crate::config::validate_candidate(source).expect("候选配置应合法");
                crate::config::install(config).expect("应安装测试配置");
                let seen = Arc::new(Mutex::new(None));
                let sink = Arc::clone(&seen);
                with_mock_payload_model(
                    "surf history",
                    move |body| {
                        *sink.lock().expect("capture") = Some(body.clone());
                        MockPayload {
                            content: String::new(),
                            tool_calls: Vec::new(),
                        }
                    },
                    async {
                        let mut completer = GatewayCompleter::new();
                        let request = history_request();
                        completer
                            .complete(&request)
                            .await
                            .expect("mocked completion");
                    },
                )
                .await;
                seen.lock()
                    .expect("capture")
                    .clone()
                    .expect("the mock should see the chat completion body")
            });
        let messages = body["messages"].as_array().expect("messages");
        let roles: Vec<&str> = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            roles,
            vec![
                "system",
                "system",
                "assistant",
                "user",
                "assistant",
                "user",
                "assistant",
                "tool"
            ]
        );
        assert_eq!(messages[2]["content"], "刚忙完");
        assert_eq!(messages[3]["content"], "[甲] 你在吗");
        assert_eq!(messages[4]["content"], "我在");
        // The current turn carries the image parts; the history line stays text.
        assert_eq!(messages[5]["content"][0]["text"], "[甲] 看这张");
        assert_eq!(messages[5]["content"][1]["type"], "image_url");
        assert_eq!(
            messages[6]["tool_calls"][0]["function"]["name"],
            "qq_mark_read"
        );
        assert_eq!(messages[7]["tool_call_id"], "t1");
    }

    #[test]
    fn surf_wake_sends_image_url_parts_on_the_deepseek_flash_request() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        let body = kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(captured_body(true));
        assert_eq!(body["model"], "deepseek-flash");
        let user = body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|message| message["role"] == "user")
            .expect("user message");
        assert_eq!(user["content"][0]["type"], "text");
        assert_eq!(user["content"][0]["text"], "看这张");
        assert_eq!(user["content"][1]["type"], "image_url");
        assert_eq!(user["content"][1]["image_url"]["detail"], "high");
        let url = user["content"][1]["image_url"]["url"]
            .as_str()
            .expect("data url");
        assert_eq!(url, format!("data:image/png;base64,{TINY_PNG}"));
        assert_eq!(body["tools"], serde_json::json!([]));
    }

    #[test]
    fn surf_wake_stays_text_only_when_the_chat_model_has_no_vision() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        let body = kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(captured_body(false));
        assert_eq!(body["model"], "deepseek-flash");
        let user = body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|message| message["role"] == "user")
            .expect("user message");
        assert!(user["content"].is_string(), "{user}");
        assert!(body.to_string().contains("看这张"));
        assert!(!body.to_string().contains("image_url"));
        assert!(!body.to_string().contains(TINY_PNG));
    }

    /// 预算闸只是估算；端点真报超限时也必须摘图重试，别让整轮静默死掉。
    #[test]
    fn context_overflow_retry_drops_images() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        install_vision_config(true);
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&bodies);
        let result = kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async move {
                with_mock_payload_model(
                    "surf overflow retry",
                    move |body| {
                        let mut seen = sink.lock().expect("capture");
                        seen.push(body.clone());
                        MockPayload {
                            content: if seen.len() == 1 {
                                format!(
                                    "{MODEL_FAILURE_RESPONSE_PREFIX}模型请求返回 HTTP 400 Bad Request: invalid_request_error: This model's maximum context length is 1048576 tokens."
                                )
                            } else {
                                "好".into()
                            },
                            tool_calls: Vec::new(),
                        }
                    },
                    async {
                        let mut completer = GatewayCompleter::new();
                        completer.complete(&request()).await
                    },
                )
                .await
            });

        assert!(result.is_ok(), "超限后应摘图重试成功");
        let bodies = bodies.lock().expect("capture");
        assert_eq!(bodies.len(), 2, "应恰好重试一次");
        assert!(
            bodies[0].to_string().contains("image_url"),
            "第一次请求本该带图"
        );
        assert!(
            !bodies[1].to_string().contains("image_url"),
            "重试不该再带图：{}",
            bodies[1]
        );
    }

    fn install_vision_config(supports_vision: bool) {
        let source = format!(
            "[server_config]\nmodel_name = \"deepseek-flash\"\nsupports_vision = {supports_vision}\nrequires_auth = false\nenabled = true\nwire_api = \"chat_completions\"\n\n[vision]\nprovider = \"intrinsic\"\n"
        );
        let config = crate::config::validate_candidate(&source).expect("候选配置应合法");
        crate::config::install(config).expect("应安装测试配置");
    }

    /// 2026-11-10 线上事故：一张图让请求到了 5,514,572 token（上限 1,048,576）。
    /// 预算闸必须先把图摘掉，而不是把超限请求发出去换一个 400。
    #[test]
    fn oversized_image_is_dropped_before_the_request_leaves() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        install_vision_config(true);
        let mut request = request();
        // 4 MiB base64 ≈ 100 万 token：单图就超过整个预算。
        request.messages[1].images = vec![ImageBytes {
            mime: "image/jpeg".into(),
            base64: "A".repeat(4 * 1024 * 1024),
        }];

        let (messages, attached) = fit_request(&request);

        assert_eq!(attached, 0, "超预算的图必须被摘掉");
        assert!(
            !serde_json::to_string(&messages)
                .expect("序列化")
                .contains("image_url"),
            "摘图后不该还有 image_url 分片"
        );
        assert!(
            wire_token_estimate(&messages) <= REQUEST_TOKEN_BUDGET,
            "摘图后仍超预算：{}",
            wire_token_estimate(&messages)
        );
        let last_user = messages
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .expect("user message");
        assert!(
            last_user["content"]
                .as_str()
                .expect("text content")
                .contains("图片已因上下文预算省略"),
            "摘图后要告诉她看不到，别让她以为看见了：{last_user}"
        );
    }

    #[test]
    fn history_is_trimmed_at_user_boundaries_when_over_budget() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        install_vision_config(false);
        // 每条 10 万字 CJK ≈ 10 万 token；8 轮 ≈ 160 万 token，必须丢。
        let filler = "长".repeat(100_000);
        let mut messages = vec![message("system", "system"), message("system", "runtime")];
        for round in 0..8 {
            messages.push(message("user", &format!("{filler}{round}")));
            if round == 0 {
                // 最早一轮里放一对 tool_calls/tool 结果：整轮被丢时必须一起走，
                // 否则剩下的 tool 消息会因为找不到 assistant 配对被端点拒绝。
                messages.push(ChatMessage {
                    role: "assistant".into(),
                    content: String::new(),
                    tool_calls: vec![super::ToolCall {
                        id: "t1".into(),
                        name: "qq_mark_read".into(),
                        arguments: serde_json::json!({}),
                    }],
                    tool_call_id: String::new(),
                    images: Vec::new(),
                });
                messages.push(message("tool", &filler));
            } else {
                messages.push(message("assistant", &filler));
            }
        }
        let before = messages.len();
        let request = CompletionRequest {
            messages,
            tools: Vec::new(),
            max_output_tokens: None,
        };

        let (fitted, attached) = fit_request(&request);

        assert_eq!(attached, 0);
        assert!(fitted.len() < before, "超预算时必须丢历史");
        assert!(
            wire_token_estimate(&fitted) <= REQUEST_TOKEN_BUDGET,
            "裁剪后仍超预算：{}",
            wire_token_estimate(&fitted)
        );
        let first = fitted
            .iter()
            .find(|message| message["role"] != "system")
            .expect("history");
        assert_eq!(first["role"], "user", "历史必须从一整轮的开头切入: {first}");
        assert!(
            !fitted.iter().any(|message| message["role"] == "tool"),
            "最早那轮的 tool 结果应随整轮一起丢掉"
        );
    }

    /// 配置允许 8 MiB 进来，但送进上下文的必须是 256 KiB 以内。
    #[test]
    fn base64_images_are_shrunk_to_the_wire_budget() {
        let payload = noisy_png_base64(900, 900);
        let raw_bytes = payload.len() * 3 / 4;
        assert!(
            raw_bytes > WIRE_IMAGE_BYTES * 4,
            "夹具要明显超过预算，实际 {raw_bytes} 字节"
        );

        let answer = kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(shrink_base64_image(
                &format!("base64://{payload}"),
                8 * 1024 * 1024,
                WIRE_IMAGE_BYTES,
                WIRE_IMAGE_PIXELS,
            ));

        let (mime, base64) = match answer {
            QqAnswer::Image { mime, base64 } => (mime, base64),
            other => panic!("应得到图片: {other:?}"),
        };
        assert!(
            base64.len() * 3 / 4 <= WIRE_IMAGE_BYTES,
            "送出 {} 字节，超过 {WIRE_IMAGE_BYTES} 的预算",
            base64.len() * 3 / 4
        );
        assert!(
            mime == "image/jpeg" || mime == "image/png",
            "重编码后应是 JPEG/PNG: {mime}"
        );
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&base64)
            .expect("base64");
        let decoded = image::load_from_memory(&bytes).expect("缩放结果应能解码");
        let pixels = u64::from(decoded.width()) * u64::from(decoded.height());
        assert!(pixels <= WIRE_IMAGE_PIXELS, "缩放后仍有 {pixels} 像素");
    }

    #[test]
    fn wire_limits_clamp_the_configured_caps() {
        assert_eq!(
            wire_limits(8 * 1024 * 1024, 4_000_000),
            (WIRE_IMAGE_BYTES, WIRE_IMAGE_PIXELS)
        );
        assert_eq!(
            wire_limits(64 * 1024, 500_000),
            (64 * 1024, 500_000),
            "比预算更小的配置不该被放大"
        );
    }

    /// 900x900 的伪噪声 PNG：体积够大，缩放后仍可解码。
    fn noisy_png_base64(width: u32, height: u32) -> String {
        let mut seed = 0x1234_5678_u32;
        let bitmap = image::ImageBuffer::from_fn(width, height, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(seed >> 16) as u8, (seed >> 8) as u8, seed as u8])
        });
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(bitmap)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("编码测试图片");
        base64::engine::general_purpose::STANDARD.encode(&png)
    }

    #[test]
    fn hangup_with_empty_object_is_a_valid_call() {
        use serde_json::{Map, Value};

        use super::wire_arguments;
        use crate::host::llm::wire::NativeToolCall;

        let call = NativeToolCall {
            id: "call-1".into(),
            name: surf::tools::CALL_HANGUP_TOOL.into(),
            arguments: Map::new(),
            raw_arguments: "{}".into(),
        };
        let arguments = wire_arguments(&call);
        assert_eq!(arguments, Value::Object(Map::new()));
        assert!(arguments.get(surf::tools::BAD_ARGUMENTS_KEY).is_none());
    }

    #[tokio::test]
    async fn typo_recall_requires_an_enabled_port_and_positive_id() {
        use surf::qq_port::{NoQq, QqPort, RecallOutcome};

        assert!(!NoQq.supports_typo_recall());
        assert_eq!(NoQq.recall_typo(42).await, RecallOutcome::Unknown);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        for (enabled, id) in [(false, 42), (true, 0), (true, -1)] {
            tokio::select! {
                result = super::request_typo_recall(&tx, enabled, id) => {
                    assert_eq!(result, RecallOutcome::Rejected);
                }
                _ = rx.recv() => panic!("没有撤回权限或回执号时不应入队"),
            }
            assert!(rx.is_empty());
        }
    }

    #[tokio::test]
    async fn typo_recall_only_confirms_a_successful_delete_receipt() {
        use serde_json::{Value, json};
        use surf::qq_port::RecallOutcome::{Recalled, Rejected, Unknown};

        let (tx, mut rx) = tokio::sync::mpsc::channel::<kovi::types::ApiAndOneshot>(1);
        for (status, retcode, data, expected) in [
            ("ok", 0, Value::Null, Recalled),
            ("failed", 100, Value::Null, Rejected),
            ("async", 1, Value::Null, Unknown),
            ("ok", 1, Value::Null, Unknown),
            ("ok", 0, json!({"result": 7}), Unknown),
            ("OK", 0, Value::Null, Unknown),
        ] {
            let respond = async {
                let (request, reply) = rx.recv().await.unwrap();
                assert_eq!(request.action, "delete_msg");
                assert_eq!(request.params, json!({"message_id": 42}));
                let receipt = kovi::ApiReturn {
                    status: status.into(),
                    retcode,
                    data,
                    echo: String::new(),
                };
                let result = if status.eq_ignore_ascii_case("ok") {
                    Ok(receipt)
                } else {
                    Err(receipt)
                };
                reply.unwrap().send(result).unwrap();
            };
            let (outcome, ()) = tokio::join!(super::request_typo_recall(&tx, true, 42), respond);
            assert_eq!(outcome, expected);
            assert!(rx.is_empty());
        }
        drop(rx);
        assert_eq!(super::request_typo_recall(&tx, true, 42).await, Unknown);
    }

    /// 输入状态的参数契约：user_id 必须是字符串、点亮值是 1。
    /// 变异：把 `user_id.to_string()` 改成数字 → 本条红（旧账：数字会被协议端丢掉）。
    #[test]
    fn typing_params_use_a_string_user_id() {
        let params = super::input_status_params(20002);
        assert_eq!(params["user_id"], serde_json::json!("20002"));
        assert_eq!(params["event_type"], serde_json::json!(1));
    }

    #[tokio::test]
    async fn typing_receipts_distinguish_both_codes_without_logging_payloads() {
        use serde_json::json;

        let (tx, mut rx) = tokio::sync::mpsc::channel::<kovi::types::ApiAndOneshot>(1);
        for (ok, retcode, result, expected) in [
            (true, 0, json!(0), "outcome=ok retcode=0 result=0"),
            (true, 0, json!(7), "outcome=failed retcode=0 result=7"),
            (true, 4, json!(0), "outcome=failed retcode=4 result=0"),
            (false, 0, json!(0), "outcome=failed retcode=0 result=0"),
            (false, 8, json!(-1), "outcome=failed retcode=8 result=-1"),
            (
                true,
                0,
                json!("私密内容"),
                "outcome=unknown retcode=0 result=-",
            ),
        ] {
            let respond = async {
                let (request, reply) = rx.recv().await.unwrap();
                assert_eq!(request.action, "set_input_status");
                assert_eq!(request.params, super::input_status_params(20002));
                let response = kovi::ApiReturn {
                    status: if ok { "ok" } else { "私密错误" }.into(),
                    retcode,
                    data: json!({"result":result, "message":"私密正文","user_id":"20002"}),
                    echo: "私密回显".into(),
                };
                reply
                    .unwrap()
                    .send(if ok { Ok(response) } else { Err(response) })
                    .unwrap();
            };
            let (receipt, ()) = tokio::join!(super::request_typing(&tx, 20002), respond);
            assert_eq!(receipt, expected);
        }
        drop(rx);
        assert_eq!(
            super::request_typing(&tx, 20002).await,
            "outcome=unknown retcode=- result=-"
        );
    }
}
