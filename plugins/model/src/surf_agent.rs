// SPDX-License-Identifier: GPL-3.0-only
//! Surf's model client and OneBot read port.
//!
//! The loop calls `params_model_with_native_tools`, the same tool-calling
//! request the legacy path uses, so the configured model (production:
//! deepseek-flash / deepseek-v4-flash) and the existing OneBot connection stay
//! in place. Sends go through the same `MessageTransport` / `api_tx` channel.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kovi::bot::SendApi;
use kovi::bot::message::Segment;
use kovi::tokio::sync::{Mutex, oneshot};
use kovi::{Message, RuntimeBot};
use serde_json::{Map, Value, json};
use surf::agent::{ChatMessage, Completer, Completion, CompletionRequest, ProviderUsage, ToolCall};
use surf::qq_port::{BoxFuture, DeliverResult, Outbound, QqAnswer, QqPort, QqQuery};

use crate::host::llm::{
    NativeToolCall, assistant_tool_calls_wire, complete_chat_vision, is_model_error_response,
    tool_result_wire, with_purpose,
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
            let (messages, images) = wire_messages(request);
            let specs = request.tools.clone();
            if images > 0 {
                kovi::log::info!(
                    "[surf] wake chat completion includes {images} image(s) model={model}"
                );
            }
            let mut payload = with_purpose(
                "surf_wake",
                complete_chat_vision(messages.clone(), &specs, None),
            )
            .await;
            if is_model_error_response(&payload.content) {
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
                let retry =
                    with_purpose("surf_wake", complete_chat_vision(messages, &specs, None)).await;
                if !is_model_error_response(&retry.content) {
                    log_argumentless_tool_calls(&retry.tool_calls);
                    payload = retry;
                }
            }
            let usage = payload.usage.map(|usage| ProviderUsage {
                prompt_tokens: usage.prompt_tokens as f64,
                completion_tokens: usage.completion_tokens as f64,
                cached_tokens: usage.cached_tokens.unwrap_or(0) as f64,
            });
            Ok(Completion {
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
            })
        })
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
fn wire_messages(request: &CompletionRequest) -> (Vec<Value>, usize) {
    let supports_vision = crate::config::get().server_config().supports_vision();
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
        }
    }

    /// Switch subsequent image fetches onto the on-demand tool budget.
    pub(crate) fn for_tools(mut self) -> Self {
        self.spend_tool_budget = true;
        self
    }
}

async fn query_onebot(bot: &RuntimeBot, query: QqQuery) -> QqAnswer {
    match query {
        QqQuery::GetMsg { message_id } => {
            let Ok(id) = i32::try_from(message_id) else {
                return QqAnswer::Error("message_id 超出 OneBot 的 i32".into());
            };
            match bot.get_msg(id).await {
                Ok(response) if response.status == "ok" => QqAnswer::Json(response.data),
                Ok(response) => QqAnswer::Error(format!("get_msg status={}", response.status)),
                Err(error) => QqAnswer::Error(format!("get_msg retcode={}", error.retcode)),
            }
        }
        QqQuery::GroupMemberCount { group_id } => match bot.get_group_info(group_id, false).await {
            Ok(response) if response.status == "ok" => {
                let count =
                    surf::qq_port::member_count_of(&surf::js::Val::from_json(&response.data));
                match count {
                    Some(n) => QqAnswer::Count(n as u64),
                    None => QqAnswer::Json(response.data),
                }
            }
            Ok(response) => QqAnswer::Error(format!("get_group_info status={}", response.status)),
            Err(error) => QqAnswer::Error(format!("get_group_info retcode={}", error.retcode)),
        },
        QqQuery::GroupMembers { group_id } => match bot.get_group_member_list(group_id).await {
            Ok(response) if response.status == "ok" => member_ids(&response.data),
            Ok(response) => {
                QqAnswer::Error(format!("get_group_member_list status={}", response.status))
            }
            Err(error) => {
                QqAnswer::Error(format!("get_group_member_list retcode={}", error.retcode))
            }
        },
        QqQuery::GroupList => match bot.get_group_list().await {
            Ok(response) if response.status == "ok" => QqAnswer::Json(response.data),
            Ok(response) => QqAnswer::Error(format!("get_group_list status={}", response.status)),
            Err(error) => QqAnswer::Error(format!("get_group_list retcode={}", error.retcode)),
        },
        QqQuery::LoginInfo => match bot.get_login_info().await {
            Ok(response) if response.status == "ok" => QqAnswer::Json(response.data),
            Ok(response) => QqAnswer::Error(format!("get_login_info status={}", response.status)),
            Err(error) => QqAnswer::Error(format!("get_login_info retcode={}", error.retcode)),
        },
        QqQuery::Forward { id } => match raw_api(bot, "get_forward_msg", json!({"id": id})).await {
            Ok(data) => QqAnswer::Json(data),
            Err(error) => QqAnswer::Error(error),
        },
        QqQuery::GroupHistory { group_id, count } => {
            match raw_api(
                bot,
                "get_group_msg_history",
                json!({"group_id": group_id, "count": count}),
            )
            .await
            {
                Ok(data) => QqAnswer::Json(data),
                Err(error) => QqAnswer::Error(error),
            }
        }
        QqQuery::FriendHistory { user_id, count } => {
            match raw_api(
                bot,
                "get_friend_msg_history",
                json!({"user_id": user_id, "count": count}),
            )
            .await
            {
                Ok(data) => QqAnswer::Json(data),
                Err(error) => QqAnswer::Error(error),
            }
        }
        QqQuery::Image { .. } => QqAnswer::Error("图片查询必须走带额度的端口".into()),
    }
}

impl QqPort for KoviPort {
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
        Box::pin(async move { query_onebot(&bot, query).await })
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

async fn raw_api(bot: &RuntimeBot, action: &str, params: Value) -> Result<Value, String> {
    let (response_tx, response_rx) = oneshot::channel();
    let request = SendApi::new(action, params);
    match kovi::tokio::time::timeout(
        Duration::from_secs(5),
        bot.api_tx.send((request, Some(response_tx))),
    )
    .await
    {
        Ok(Ok(())) => {}
        _ => return Err(format!("{action} 请求队列不可用")),
    }
    match kovi::tokio::time::timeout(Duration::from_secs(15), response_rx).await {
        Ok(Ok(Ok(response))) => Ok(response.data),
        Ok(Ok(Err(rejected))) => Err(format!(
            "{action} status={} retcode={}",
            rejected.status, rejected.retcode
        )),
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

async fn fetch_image_bytes(
    bot: &RuntimeBot,
    file: Option<String>,
    url: Option<String>,
    max_bytes: usize,
    max_pixels: u64,
) -> QqAnswer {
    let mut resolved = url.filter(|value| !value.is_empty());
    if let Some(file) = file
        .as_deref()
        .filter(|file| crate::image_security::is_safe_onebot_image_file(file))
    {
        match bot.get_image(file).await {
            Ok(response) => {
                if let Some(found) = response.data.get("url").and_then(Value::as_str) {
                    resolved = Some(found.to_string());
                } else if let Some(encoded) = response
                    .data
                    .get("base64")
                    .or_else(|| response.data.get("file"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.starts_with("http"))
                {
                    return bounded_base64("image/jpeg", encoded, max_bytes);
                }
            }
            Err(error) => {
                if resolved.is_none() {
                    return QqAnswer::Error(format!("get_image retcode={}", error.retcode));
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
    let data_url = materialized.data_url;
    let scaled = match kovi::tokio::task::spawn_blocking(move || {
        crate::image_security::downscale_image_data_url_to_pixel_limit(
            &data_url, max_bytes, max_pixels,
        )
    })
    .await
    {
        Ok(Ok(url)) => url,
        Ok(Err(error)) => return QqAnswer::Error(error.to_string()),
        Err(error) => return QqAnswer::Error(format!("图片解码任务失败: {error}")),
    };
    let Some((header, payload)) = scaled.split_once(',') else {
        return QqAnswer::Error("图片数据不是 data URL".into());
    };
    let mime = header
        .trim_start_matches("data:")
        .split(';')
        .next()
        .unwrap_or("image/jpeg")
        .to_string();
    bounded_base64(&mime, payload, max_bytes)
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

    use surf::agent::{ChatMessage, Completer, CompletionRequest};
    use surf::qq_port::ImageBytes;

    use super::GatewayCompleter;
    use crate::model::llm_mock::{MockPayload, with_mock_payload_model};

    /// Same 1x1 PNG the surf wake test feeds the OneBot port.
    const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="; // pragma: allowlist secret (1x1 PNG test fixture)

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
}
