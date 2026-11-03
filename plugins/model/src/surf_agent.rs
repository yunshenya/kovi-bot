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

use crate::model::llm_trace::with_purpose;
use crate::model::utils::{
    BotMemory, NativeToolCall, Roles, assistant_tool_calls_wire, is_model_error_response,
    params_model_with_native_tools_chat_vision, tool_result_wire,
};
use crate::model::{MessageDestination, MessageTransport, MessageTransportError};
use crate::vision::VisionImage;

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
            let (mut messages, extra) = split_wire(request);
            let specs = request.tools.clone();
            // Same chat-completion attachment the legacy path uses once
            // `supports_vision` is on. Bytes were already fetched under the
            // OneBot media cap; this only wraps them as data URLs. A text-only
            // model gets no image parts and no separate caption call.
            let images = chat_vision_images(request);
            if !images.is_empty() {
                kovi::log::info!(
                    "[surf] wake chat completion includes {} image(s) model={model}",
                    images.len()
                );
            }
            let payload = with_purpose(
                "surf_wake",
                params_model_with_native_tools_chat_vision(
                    &mut messages,
                    &extra,
                    &specs,
                    None,
                    &images,
                    None,
                    None,
                ),
            )
            .await;
            if is_model_error_response(&payload.content) {
                return Err(payload.content);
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
                    .map(|call| ToolCall {
                        id: call.id,
                        name: call.name,
                        arguments: Value::Object(call.arguments),
                    })
                    .collect(),
                finish_reason: payload.finish_reason,
                usage,
                model,
            })
        })
    }
}

fn chat_vision_images(request: &CompletionRequest) -> Vec<VisionImage> {
    if !crate::config::get().server_config().supports_vision() {
        return Vec::new();
    }
    let Some(user) = request
        .messages
        .iter()
        .find(|message| message.role == "user")
    else {
        return Vec::new();
    };
    user.images.iter().filter_map(vision_image).collect()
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

fn split_wire(request: &CompletionRequest) -> (Vec<BotMemory>, Vec<Value>) {
    let mut messages = Vec::new();
    let mut extra = Vec::new();
    let mut seen_user = false;
    for message in &request.messages {
        if !seen_user
            && message.tool_calls.is_empty()
            && matches!(message.role.as_str(), "system" | "user")
        {
            messages.push(BotMemory {
                role: if message.role == "system" {
                    Roles::System
                } else {
                    Roles::User
                },
                content: message.content.clone(),
            });
            if message.role == "user" {
                seen_user = true;
            }
            continue;
        }
        extra.push(wire_message(message));
    }
    (messages, extra)
}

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
    serde_json::json!({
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
        if crate::config::get().engine() != crate::config::Engine::Surf {
            return Box::pin(async { DeliverResult::Unsupported });
        }
        let bot = Arc::clone(&self.bot);
        let item = item.clone();
        Box::pin(async move { deliver_onebot(&bot, &item).await })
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
    const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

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
}
