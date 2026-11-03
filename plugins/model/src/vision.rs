//! 图片附件解析与视觉模型输入。

use crate::image_security::{
    MAX_DATA_IMAGE_URL_BYTES, MAX_REMOTE_IMAGE_URL_BYTES, MAX_TOTAL_IMAGE_BYTES,
    is_safe_onebot_image_file, is_supported_url, materialize_image_url,
};
use crate::model::{ReplyTicket, is_current};
use crate::redis_store;
use anyhow::{Result, anyhow};
use kovi::bot::message::{Message, Segment};
use kovi::tokio::sync::Mutex;
use kovi::{RuntimeBot, serde_json::Value};
use reqwest::Client;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::IpAddr;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tracing::warn;
use url::Url;

const MAX_VISION_IMAGES: usize = 4;
const MAX_VISION_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
static VISION_CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("视觉模型 HTTP 客户端应可创建")
});
static PENDING_IMAGE_REQUESTS: LazyLock<Mutex<HashMap<ImageRequestScope, PendingImageRequest>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PENDING_IMAGE_UPDATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
const PENDING_IMAGE_REQUEST_TTL: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy)]
struct PendingImageRequest {
    deadline: Instant,
    reply_ticket: ReplyTicket,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageAttachment {
    pub(crate) key: String,
    pub(crate) file: Option<String>,
    pub(crate) url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VisionImage {
    pub(crate) url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ImageRequestScope {
    Group { group_id: i64, user_id: i64 },
    Private(i64),
}

pub(crate) async fn set_pending_image_request_for_reply(
    scope: ImageRequestScope,
    requested: bool,
    reply_ticket: ReplyTicket,
) -> bool {
    let _update_guard = PENDING_IMAGE_UPDATE_LOCK.lock().await;
    if !is_current(reply_ticket).await {
        return false;
    }

    let now = Instant::now();
    let previous = {
        let mut pending = PENDING_IMAGE_REQUESTS.lock().await;
        pending.retain(|_, state| state.deadline > now);
        if !is_current(reply_ticket).await {
            return false;
        }
        if requested {
            pending.insert(
                scope,
                PendingImageRequest {
                    deadline: now + PENDING_IMAGE_REQUEST_TTL,
                    reply_ticket,
                },
            )
        } else {
            pending.remove(&scope)
        }
    };
    if !is_current(reply_ticket).await {
        restore_pending_image_request(scope, previous).await;
        return false;
    }

    let suffix = pending_image_request_key(scope);
    if let Some(store) = redis_store::get().await {
        if !is_current(reply_ticket).await {
            restore_pending_image_request(scope, previous).await;
            return false;
        }
        let result = if requested {
            store
                .set_expiring_text(&suffix, "1", PENDING_IMAGE_REQUEST_TTL)
                .await
        } else {
            store.delete(&suffix).await
        };
        if let Err(error) = result {
            warn!("Redis 图片请求状态同步失败: {}", error);
        }
        if !is_current(reply_ticket).await {
            restore_pending_image_request(scope, previous).await;
            let compensation = if requested {
                store.delete(&suffix).await
            } else if previous.is_some() {
                store
                    .set_expiring_text(&suffix, "1", PENDING_IMAGE_REQUEST_TTL)
                    .await
            } else {
                Ok(())
            };
            if let Err(error) = compensation {
                warn!("Redis 过期图片请求状态补偿失败: {}", error);
            }
            return false;
        }
    } else if !is_current(reply_ticket).await {
        restore_pending_image_request(scope, previous).await;
        return false;
    }
    true
}

async fn restore_pending_image_request(
    scope: ImageRequestScope,
    previous: Option<PendingImageRequest>,
) {
    let mut pending = PENDING_IMAGE_REQUESTS.lock().await;
    if let Some(previous) = previous {
        pending.insert(scope, previous);
    } else {
        pending.remove(&scope);
    }
}

pub(crate) async fn consume_pending_image_request(
    scope: ImageRequestScope,
    has_images: bool,
) -> bool {
    if !has_images {
        return false;
    }
    let _update_guard = PENDING_IMAGE_UPDATE_LOCK.lock().await;
    let now = Instant::now();
    let mut pending = PENDING_IMAGE_REQUESTS.lock().await;
    pending.retain(|_, state| state.deadline > now);
    let local_pending = pending.remove(&scope);
    drop(pending);
    if let Some(local_pending) = local_pending {
        let is_current_request = is_current(local_pending.reply_ticket).await;
        if let Some(store) = redis_store::get().await
            && let Err(error) = store.delete(&pending_image_request_key(scope)).await
        {
            warn!("Redis 图片请求状态清理失败: {}", error);
        }
        return is_current_request;
    }

    let Some(store) = redis_store::get().await else {
        return false;
    };
    match store.take_text(&pending_image_request_key(scope)).await {
        Ok(value) => value.is_some(),
        Err(error) => {
            warn!("Redis 图片请求状态读取失败: {}", error);
            false
        }
    }
}

/// 清理指定群聊的本地图片请求状态，并删除本进程已知的对应 Redis 键。
pub(crate) async fn clear_group_pending_image_requests(group_id: i64) -> usize {
    let _update_guard = PENDING_IMAGE_UPDATE_LOCK.lock().await;
    let scopes = {
        let mut pending = PENDING_IMAGE_REQUESTS.lock().await;
        let scopes = pending
            .keys()
            .filter(|scope| {
                matches!(scope, ImageRequestScope::Group { group_id: id, .. } if *id == group_id)
            })
            .copied()
            .collect::<Vec<_>>();
        for scope in &scopes {
            pending.remove(scope);
        }
        scopes
    };
    if let Some(store) = redis_store::get().await {
        for scope in &scopes {
            if let Err(error) = store.delete(&pending_image_request_key(*scope)).await {
                warn!("Redis 群聊图片请求状态清理失败: {}", error);
            }
        }
    }
    scopes.len()
}

/// 清理指定用户在私聊及各群聊中的本地图片请求状态与本进程已知的 Redis 键。
pub(crate) async fn clear_user_pending_image_requests(user_id: i64) -> usize {
    let _update_guard = PENDING_IMAGE_UPDATE_LOCK.lock().await;
    let scopes = {
        let mut pending = PENDING_IMAGE_REQUESTS.lock().await;
        let scopes = pending
            .keys()
            .filter(|scope| match scope {
                ImageRequestScope::Private(id) => *id == user_id,
                ImageRequestScope::Group { user_id: id, .. } => *id == user_id,
            })
            .copied()
            .collect::<Vec<_>>();
        for scope in &scopes {
            pending.remove(scope);
        }
        scopes
    };
    if let Some(store) = redis_store::get().await {
        let private_scope = ImageRequestScope::Private(user_id);
        if let Err(error) = store
            .delete(&pending_image_request_key(private_scope))
            .await
        {
            warn!("Redis 私聊图片请求状态清理失败: {}", error);
        }
        for scope in scopes
            .iter()
            .filter(|scope| matches!(scope, ImageRequestScope::Group { .. }))
        {
            if let Err(error) = store.delete(&pending_image_request_key(*scope)).await {
                warn!("Redis 群内用户图片请求状态清理失败: {}", error);
            }
        }
    }
    scopes.len()
}

fn pending_image_request_key(scope: ImageRequestScope) -> String {
    match scope {
        ImageRequestScope::Group { group_id, user_id } => {
            format!("vision:pending:group:{group_id}:user:{user_id}")
        }
        ImageRequestScope::Private(user_id) => format!("vision:pending:private:{user_id}"),
    }
}

pub(crate) fn with_social_image_context(message: &str) -> String {
    format!(
        "{message}\n<图片使用方式 data-only=\"true\">这张图片更像随聊天附带的状态或情绪表达。只结合它的整体语气自然回应当前文字；除非对方明确询问图片内容，不要逐项描述画面、识别角色或罗列视觉细节。</图片使用方式>"
    )
}

/// 提取普通图片消息段。商城表情和 QQ 内置表情不作为截图输入。
pub(crate) fn extract_image_attachments(message: &Message) -> Vec<ImageAttachment> {
    let mut seen = HashSet::new();
    message
        .iter()
        .filter(|segment| segment.type_ == "image")
        .filter_map(image_attachment_from_segment)
        .filter(|attachment| seen.insert(attachment.key.clone()))
        .take(MAX_VISION_IMAGES)
        .collect()
}

pub(crate) fn image_segments_are_resolvable(message: &Message) -> bool {
    message
        .iter()
        .filter(|segment| segment.type_ == "image")
        .all(|segment| {
            let Some(attachment) = image_attachment_from_segment(segment) else {
                return false;
            };
            attachment.url.as_deref().is_some_and(is_supported_url)
                || attachment
                    .file
                    .as_deref()
                    .is_some_and(is_safe_onebot_image_file)
        })
}

pub(crate) fn image_attachment_from_segment(segment: &Segment) -> Option<ImageAttachment> {
    image_attachment_from_data(&segment.data)
}

/// Image locator from a OneBot `data` object (or a flat segment). Field names
/// are the segment schema, not a reading of the user's words.
pub(crate) fn image_attachment_from_data(data: &Value) -> Option<ImageAttachment> {
    let file = value_as_bounded_string(data, "file", 512);
    let url = value_as_image_url(data, "url").or_else(|| {
        file.as_deref()
            .filter(|file| is_supported_url(file))
            .map(ToString::to_string)
    });
    let identifier = value_as_bounded_string(data, "file_unique", 512)
        .or_else(|| value_as_bounded_string(data, "md5", 512))
        .or_else(|| file.clone())
        .or_else(|| url.as_deref().map(hashed_image_url_key))?;
    Some(ImageAttachment {
        key: format!("image:{identifier}"),
        file,
        url,
    })
}

pub(crate) fn merge_image_attachments(
    first: &[ImageAttachment],
    second: &[ImageAttachment],
) -> Vec<ImageAttachment> {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    for image in first.iter().chain(second) {
        if seen.insert(image.key.clone()) {
            merged.push(image.clone());
            if merged.len() >= MAX_VISION_IMAGES {
                break;
            }
        }
    }
    merged
}

/// 将消息段中的 URL 转为视觉模型可以访问的 URL；没有 URL 时通过 OneBot get_image 补全。
pub(crate) async fn resolve_image_urls(
    attachments: &[ImageAttachment],
    bot: &RuntimeBot,
) -> Result<Vec<VisionImage>> {
    let mut images = Vec::new();
    let mut total_bytes = 0usize;
    for attachment in attachments.iter().take(MAX_VISION_IMAGES) {
        let source_url = if let Some(url) = attachment
            .url
            .as_deref()
            .filter(|url| is_supported_url(url))
        {
            url.to_string()
        } else {
            let Some(file) = attachment
                .file
                .as_deref()
                .filter(|file| is_safe_onebot_image_file(file))
            else {
                continue;
            };
            let response = bot
                .get_image(file)
                .await
                .map_err(|response| anyhow!("读取图片地址失败: {}", response.retcode))?;
            response
                .data
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| is_supported_url(url))
                .ok_or_else(|| anyhow!("OneBot get_image 未返回可用 URL"))?
                .to_string()
        };
        let remaining = MAX_TOTAL_IMAGE_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err(anyhow!(
                "图片总大小超过 {} MB 限制",
                MAX_TOTAL_IMAGE_BYTES / 1024 / 1024
            ));
        }
        let materialized = materialize_image_url(&source_url, remaining).await?;
        total_bytes = total_bytes.saturating_add(materialized.byte_len);
        images.push(VisionImage {
            url: materialized.data_url,
        });
    }
    Ok(images)
}

pub(crate) fn is_vision_command(message: &str) -> bool {
    let text = message.trim_start();
    ["#看截图", "#看图", "#识图"].iter().any(|command| {
        text == *command
            || text.strip_prefix(command).is_some_and(|rest| {
                rest.starts_with(char::is_whitespace) || rest.starts_with([':', '：', '，', ','])
            })
    })
}

pub(crate) fn strip_vision_command(message: &str) -> String {
    let text = message.trim();
    for command in ["#看截图", "#看图", "#识图"] {
        if let Some(remainder) = text.strip_prefix(command) {
            return remainder
                .trim_start_matches(|character: char| {
                    character.is_whitespace() || matches!(character, ':' | '：' | '，' | ',')
                })
                .trim()
                .to_string();
        }
    }
    text.to_string()
}

pub(crate) fn default_vision_prompt() -> &'static str {
    "请认真查看这张图片，先描述其中真正能确认的主要内容；如果图片里有清晰可读的文字、报错、按钮或关键数据，请提取出来，并结合当前问题给出帮助。只有具体区域、小字或被遮挡内容真的无法辨认时，才说明哪里看不清，不要泛泛说整张图看不清。"
}

/// 后台配图：一句中性描述 + OCR，中文，短。
pub(crate) fn caption_prompt(max_chars: u32) -> String {
    format!(
        "用中文写一句不超过{max_chars}字的中性描述，并抄出图中清晰可读的文字。不要评价、不调侃、不猜测看不见的内容。"
    )
}

/// OpenAI 兼容视觉端点（DeepSeek 主网关或 VISION_API_URL）。
#[derive(Debug, Clone)]
pub(crate) struct CaptionGateway {
    pub(crate) url: String,
    pub(crate) model: String,
    pub(crate) wire_api: String,
    pub(crate) token: Option<String>,
    pub(crate) actor_authorization: Option<String>,
}

/// 配图请求体：短输出、关掉 thinking，图用 `image_url` data URL。
pub(crate) fn build_caption_request(
    gateway: &CaptionGateway,
    image_url: &str,
    prompt: &str,
    max_output_tokens: u32,
) -> serde_json::Value {
    let wire_api = gateway.wire_api.trim().to_ascii_lowercase();
    let mut request = if wire_api == "responses" {
        json!({
            "model": gateway.model,
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": prompt},
                    {"type": "input_image", "image_url": image_url, "detail": "low"},
                ],
            }],
            "max_output_tokens": max_output_tokens,
        })
    } else {
        json!({
            "model": gateway.model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": prompt},
                    {"type": "image_url", "image_url": {"url": image_url, "detail": "low"}},
                ],
            }],
            "stream": false,
            "temperature": 0.1,
            "max_tokens": max_output_tokens,
        })
    };
    disable_caption_thinking(&mut request, &wire_api);
    request
}

fn disable_caption_thinking(request: &mut serde_json::Value, wire_api: &str) {
    let serde_json::Value::Object(object) = request else {
        return;
    };
    if wire_api == "responses" {
        object.insert("reasoning".to_string(), json!({"effort": "none"}));
    } else {
        object.insert("thinking".to_string(), json!({"type": "disabled"}));
    }
}

/// 配图 HTTP 的结局分类。调用方按这个打日志，不再从 anyhow 字符串猜。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptionHttpOutcome {
    Ok,
    HttpError(u16),
    Timeout,
    ParseError,
}

/// 一次配图 HTTP 的结构化结果。失败也返回这里，不靠 `Err` 丢细节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptionHttpResult {
    pub(crate) outcome: CaptionHttpOutcome,
    pub(crate) text: Option<String>,
    pub(crate) prompt_tokens: Option<u64>,
    pub(crate) completion_tokens: Option<u64>,
    pub(crate) error_excerpt: Option<String>,
    pub(crate) latency_ms: u128,
}

/// 把 reqwest 错误分成 timeout / 其它（按 parse_error 记，正文里带原因）。
pub(crate) fn classify_caption_reqwest_error(error: &reqwest::Error) -> CaptionHttpOutcome {
    if error.is_timeout() {
        CaptionHttpOutcome::Timeout
    } else {
        CaptionHttpOutcome::ParseError
    }
}

const CAPTION_ERROR_EXCERPT_CHARS: usize = 200;

/// 错误正文进日志前：截到约 200 字，并抹掉像 key 的片段。
pub(crate) fn redact_caption_error_excerpt(text: &str) -> String {
    let redacted = redact_key_like(text);
    truncate_chars(&redacted, CAPTION_ERROR_EXCERPT_CHARS)
}

fn redact_key_like(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if let Some((prefix_len, skip_ws)) = key_prefix_len(&chars, index) {
            output.push_str("[redacted]");
            index += prefix_len;
            if skip_ws {
                while index < chars.len() && chars[index].is_whitespace() {
                    index += 1;
                }
                if index < chars.len() && matches!(chars[index], ':' | '=' | '"') {
                    output.push(chars[index]);
                    index += 1;
                    while index < chars.len()
                        && (chars[index].is_whitespace() || chars[index] == '"')
                    {
                        index += 1;
                    }
                }
            }
            while index < chars.len() && is_secret_char(chars[index]) {
                index += 1;
            }
            continue;
        }
        output.push(chars[index]);
        index += 1;
    }
    output
}

fn key_prefix_len(chars: &[char], index: usize) -> Option<(usize, bool)> {
    let rest: String = chars[index..]
        .iter()
        .take(16)
        .collect::<String>()
        .to_ascii_lowercase();
    if rest.starts_with("sk-") {
        Some((3, false))
    } else if rest.starts_with("bearer") {
        Some((6, true))
    } else if rest.starts_with("api_key") {
        Some((7, true))
    } else if rest.starts_with("apikey") {
        Some((6, true))
    } else if rest.starts_with("authorization") {
        Some((13, true))
    } else {
        None
    }
}

fn is_secret_char(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(character, '-' | '_' | '.' | '+' | '/' | '=' | ':')
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut truncated: String = value.chars().take(max_chars).collect();
    if value.chars().count() > max_chars {
        truncated.push('…');
    }
    truncated
}

fn caption_usage_tokens(body: &Value) -> (Option<u64>, Option<u64>) {
    let Some(usage) = body.get("usage") else {
        return (None, None);
    };
    (
        usage.get("prompt_tokens").and_then(Value::as_u64),
        usage.get("completion_tokens").and_then(Value::as_u64),
    )
}

/// 走现有 DeepSeek / OpenAI 兼容网关配一张图。失败由调用方 fail-soft。
pub(crate) async fn caption_image_via_gateway(
    gateway: &CaptionGateway,
    image_url: &str,
    prompt: &str,
    timeout_ms: u64,
    max_output_tokens: u32,
) -> CaptionHttpResult {
    let started = Instant::now();
    let finish =
        |outcome, text, prompt_tokens, completion_tokens, error_excerpt| CaptionHttpResult {
            outcome,
            text,
            prompt_tokens,
            completion_tokens,
            error_excerpt,
            latency_ms: started.elapsed().as_millis(),
        };
    let endpoint = vision_endpoint(&gateway.url, &gateway.wire_api);
    if let Err(error) = validate_vision_endpoint(&endpoint) {
        return finish(
            CaptionHttpOutcome::ParseError,
            None,
            None,
            None,
            Some(redact_caption_error_excerpt(&error.to_string())),
        );
    }
    let request_body = build_caption_request(gateway, image_url, prompt, max_output_tokens);
    let mut request = VISION_CLIENT
        .post(endpoint)
        .timeout(Duration::from_millis(timeout_ms.max(1)))
        .json(&request_body);
    if let Some(token) = gateway.token.as_deref() {
        request = request.bearer_auth(token);
    }
    if let Some(actor) = gateway
        .actor_authorization
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        request = request.header("x-openai-actor-authorization", actor);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            let outcome = classify_caption_reqwest_error(&error);
            return finish(
                outcome,
                None,
                None,
                None,
                Some(redact_caption_error_excerpt(&error.to_string())),
            );
        }
    };
    let status = response.status();
    if !status.is_success() {
        let excerpt = match read_bounded_vision_response(response).await {
            Ok(bytes) => redact_caption_error_excerpt(&String::from_utf8_lossy(&bytes)),
            Err(error) => redact_caption_error_excerpt(&error.to_string()),
        };
        return finish(
            CaptionHttpOutcome::HttpError(status.as_u16()),
            None,
            None,
            None,
            Some(excerpt),
        );
    }
    let body_bytes = match read_bounded_vision_response(response).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return finish(
                CaptionHttpOutcome::ParseError,
                None,
                None,
                None,
                Some(redact_caption_error_excerpt(&error.to_string())),
            );
        }
    };
    let body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(body) => body,
        Err(error) => {
            let excerpt = format!(
                "{error}; body={}",
                redact_caption_error_excerpt(&String::from_utf8_lossy(&body_bytes))
            );
            return finish(
                CaptionHttpOutcome::ParseError,
                None,
                None,
                None,
                Some(redact_caption_error_excerpt(&excerpt)),
            );
        }
    };
    let (prompt_tokens, completion_tokens) = caption_usage_tokens(&body);
    match extract_response_content(&body) {
        Some(text) => finish(
            CaptionHttpOutcome::Ok,
            Some(text),
            prompt_tokens,
            completion_tokens,
            None,
        ),
        None => finish(
            CaptionHttpOutcome::ParseError,
            None,
            prompt_tokens,
            completion_tokens,
            Some("配图响应中缺少可读内容".to_owned()),
        ),
    }
}

/// 使用单独的 OpenAI 兼容视觉接口分析图片，主聊天模型只接收分析后的文字。
pub(crate) async fn analyze_images_with_builtin(
    images: &[VisionImage],
    question: &str,
) -> Result<String> {
    let url = std::env::var("VISION_API_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("未配置 VISION_API_URL"))?;
    let wire_api = std::env::var("VISION_WIRE_API")
        .unwrap_or_else(|_| "responses".to_string())
        .trim()
        .to_ascii_lowercase();
    if !matches!(wire_api.as_str(), "responses" | "chat_completions") {
        return Err(anyhow!(
            "VISION_WIRE_API 只支持 responses 或 chat_completions"
        ));
    }
    let model = std::env::var("VISION_MODEL_NAME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("未配置 VISION_MODEL_NAME"))?;
    let requires_auth = std::env::var("VISION_REQUIRES_AUTH")
        .map(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no"
            )
        })
        .unwrap_or(true);
    let token = if requires_auth {
        std::env::var("VISION_API_TOKEN")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                std::env::var("OPENAI_API_KEY")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            })
    } else {
        None
    };
    if requires_auth && token.is_none() {
        return Err(anyhow!("未配置 VISION_API_TOKEN 或 OPENAI_API_KEY"));
    }
    let question = if question.trim().is_empty() {
        default_vision_prompt()
    } else {
        question.trim()
    };

    let prompt = format!(
        "请分析用户提供的截图，只陈述图片中能确认的事实。提取清晰可读的文字、页面或应用名称、错误信息、按钮和关键状态；结合用户问题指出相关内容，但不要臆测。只有具体区域、小字或被遮挡内容真的无法辨认时，才说明哪里看不清，不要泛泛说整张图看不清。\n\n用户问题：{}",
        question
    );
    let endpoint = vision_endpoint(&url, &wire_api);
    validate_vision_endpoint(&endpoint)?;
    let request_body = if wire_api == "responses" {
        let mut content = vec![json!({
            "type": "input_text",
            "text": prompt,
        })];
        content.extend(images.iter().map(|image| {
            json!({
                "type": "input_image",
                "image_url": image.url,
                "detail": "high",
            })
        }));
        json!({
            "model": model,
            "input": [{"role": "user", "content": content}],
            "max_output_tokens": 800,
        })
    } else {
        let mut content = vec![json!({
            "type": "text",
            "text": prompt,
        })];
        content.extend(images.iter().map(|image| {
            json!({
                "type": "image_url",
                "image_url": {"url": image.url, "detail": "high"},
            })
        }));
        json!({
            "model": model,
            "messages": [{"role": "user", "content": content}],
            "stream": false,
            "temperature": 0.2,
            "max_tokens": 800,
        })
    };

    let mut request = VISION_CLIENT
        .post(endpoint)
        .timeout(Duration::from_secs(60))
        .json(&request_body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Ok(actor_authorization) = std::env::var("VISION_ACTOR_AUTHORIZATION")
        && !actor_authorization.trim().is_empty()
    {
        request = request.header("x-openai-actor-authorization", actor_authorization);
    }
    let response = request
        .send()
        .await
        .map_err(|error| anyhow!("视觉模型请求失败: {error}"))?;
    if !response.status().is_success() {
        return Err(anyhow!("视觉模型返回 HTTP {}", response.status()));
    }

    let body_bytes = read_bounded_vision_response(response).await?;
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|error| anyhow!("视觉模型响应解析失败: {error}"))?;
    extract_response_content(&body).ok_or_else(|| anyhow!("视觉模型响应中缺少可读内容"))
}

async fn read_bounded_vision_response(mut response: reqwest::Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_VISION_RESPONSE_BYTES as u64)
    {
        return Err(anyhow!("视觉模型响应超过大小上限"));
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| anyhow!("读取视觉模型响应失败: {error}"))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_VISION_RESPONSE_BYTES {
            return Err(anyhow!("视觉模型响应超过大小上限"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) fn extract_response_content(body: &Value) -> Option<String> {
    if let Some(text) = body.get("output_text").and_then(Value::as_str) {
        let text = text.trim();
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    let output_text = body
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("content"))
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|part| part.get("text"))
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !output_text.is_empty() {
        return Some(output_text);
    }
    let content = body
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))?;
    if let Some(text) = content.as_str() {
        let text = text.trim();
        return (!text.is_empty()).then_some(text.to_string());
    }
    let parts = content.as_array()?.iter().filter_map(|part| {
        part.get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    });
    let text = parts.collect::<Vec<_>>().join("\n");
    (!text.is_empty()).then_some(text)
}

fn vision_endpoint(base_url: &str, wire_api: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    let suffix = if wire_api == "responses" {
        "/responses"
    } else {
        "/chat/completions"
    };
    if base_url.ends_with(suffix) {
        base_url.to_string()
    } else {
        format!("{base_url}{suffix}")
    }
}

fn validate_vision_endpoint(raw_url: &str) -> Result<()> {
    let url = Url::parse(raw_url).map_err(|_| anyhow!("VISION_API_URL 格式无效"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(anyhow!("VISION_API_URL 不能携带用户名或密码"));
    }
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(url.host_str().unwrap_or_default()) => Ok(()),
        "http" => Err(anyhow!(
            "非本机视觉模型端点必须使用 HTTPS，避免 API Token 明文传输"
        )),
        _ => Err(anyhow!(
            "VISION_API_URL 只支持 HTTPS；本机回环地址可使用 HTTP"
        )),
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn value_as_bounded_string(data: &Value, field: &str, max_bytes: usize) -> Option<String> {
    data.get(field).and_then(|value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= max_bytes)
            .map(ToString::to_string)
            .or_else(|| value.as_i64().map(|value| value.to_string()))
    })
}

fn value_as_image_url(data: &Value, field: &str) -> Option<String> {
    let value = data.get(field)?.as_str()?.trim();
    if value.is_empty() {
        return None;
    }
    let max_bytes = if value.starts_with("data:image/") {
        MAX_DATA_IMAGE_URL_BYTES
    } else {
        MAX_REMOTE_IMAGE_URL_BYTES
    };
    (value.len() <= max_bytes).then(|| value.to_string())
}

fn hashed_image_url_key(url: &str) -> String {
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    format!("url:{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::{
        CaptionGateway, CaptionHttpOutcome, build_caption_request, caption_image_via_gateway,
        caption_prompt, default_vision_prompt, extract_image_attachments, extract_response_content,
        image_segments_are_resolvable, is_vision_command, merge_image_attachments,
        redact_caption_error_excerpt, strip_vision_command, validate_vision_endpoint,
        vision_endpoint,
    };
    use kovi::Message;
    use kovi::bot::message::Segment;
    use serde_json::json;

    #[test]
    fn extracts_and_deduplicates_image_attachments() {
        let message = Message::from(vec![
            Segment::new(
                "image",
                json!({"file_unique": "a", "file": "a.png", "url": "https://example.com/a"}),
            ),
            Segment::new(
                "image",
                json!({"file_unique": "a", "file": "a.png", "url": "https://example.com/a"}),
            ),
        ]);
        let images = extract_image_attachments(&message);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].file.as_deref(), Some("a.png"));
        assert_eq!(images[0].url.as_deref(), Some("https://example.com/a"));
        assert!(image_segments_are_resolvable(&message));

        let invalid = Message::from(vec![Segment::new("image", json!({}))]);
        assert!(!image_segments_are_resolvable(&invalid));

        let file_url = Message::from(vec![Segment::new(
            "image",
            json!({"file": "https://example.com/from-file-field.png"}),
        )]);
        let file_url_images = extract_image_attachments(&file_url);
        assert_eq!(file_url_images.len(), 1);
        assert_eq!(
            file_url_images[0].url.as_deref(),
            Some("https://example.com/from-file-field.png")
        );
        assert!(image_segments_are_resolvable(&file_url));
    }

    #[test]
    fn recognizes_and_strips_vision_commands() {
        assert!(is_vision_command("#看截图 这个报错怎么解决"));
        assert!(!is_vision_command("请看看截图"));
        assert_eq!(
            strip_vision_command("#看截图：这个报错怎么解决"),
            "这个报错怎么解决"
        );
        assert_eq!(strip_vision_command("请看看截图"), "请看看截图");
        assert!(!default_vision_prompt().is_empty());
    }

    #[test]
    fn merges_images_without_duplicate_keys() {
        let image = super::ImageAttachment {
            key: "image:a".to_string(),
            file: Some("a.png".to_string()),
            url: None,
        };
        let other = super::ImageAttachment {
            key: "image:b".to_string(),
            file: Some("b.png".to_string()),
            url: None,
        };
        let duplicate = image.clone();
        assert_eq!(
            merge_image_attachments(std::slice::from_ref(&image), &[duplicate, other]).len(),
            2
        );
    }

    #[test]
    fn extracts_responses_api_output_text() {
        let body = json!({
            "output": [{
                "content": [
                    {"type": "output_text", "text": "第一段"},
                    {"type": "output_text", "text": "第二段"}
                ]
            }]
        });
        assert_eq!(
            extract_response_content(&body).as_deref(),
            Some("第一段\n第二段")
        );
    }

    #[test]
    fn caption_request_disables_thinking_and_uses_image_url() {
        let request = build_caption_request(
            &CaptionGateway {
                url: "https://api.deepseek.com/v1".into(),
                model: "deepseek-v4-flash".into(),
                wire_api: "chat_completions".into(),
                token: Some("sk-test".into()),
                actor_authorization: None,
            },
            "data:image/png;base64,abc",
            &caption_prompt(80),
            96,
        );
        assert_eq!(request["thinking"]["type"], "disabled");
        assert_eq!(
            request["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,abc"
        );
    }

    #[test]
    fn keeps_explicit_vision_endpoints_and_appends_missing_suffix() {
        assert_eq!(
            vision_endpoint("https://example.com/v1/responses", "responses"),
            "https://example.com/v1/responses"
        );
        assert_eq!(
            vision_endpoint("https://example.com/v1", "chat_completions"),
            "https://example.com/v1/chat/completions"
        );
    }

    #[test]
    fn rejects_unsafe_vision_endpoints() {
        assert!(validate_vision_endpoint("https://example.com/v1/responses").is_ok());
        assert!(validate_vision_endpoint("http://localhost:8080/v1/responses").is_ok());
        assert!(validate_vision_endpoint("http://127.0.0.1:8080/v1/responses").is_ok());
        assert!(validate_vision_endpoint("http://example.com/v1/responses").is_err());
        assert!(validate_vision_endpoint("https://user:password@example.com/").is_err());
        assert!(validate_vision_endpoint("file:///tmp/vision.sock").is_err());
    }

    #[test]
    fn caption_error_excerpt_redacts_key_like_tokens() {
        let excerpt = redact_caption_error_excerpt(
            r#"{"error":"invalid api_key sk-secret-abc123456 and Bearer tok_live_abcdef"}"#,
        );
        assert!(
            !excerpt.contains("sk-secret"),
            "API key must not appear in the log excerpt: {excerpt}"
        );
        assert!(
            !excerpt.contains("tok_live_abcdef"),
            "bearer token must not appear: {excerpt}"
        );
        assert!(excerpt.contains("[redacted]"), "{excerpt}");
        let long = "x".repeat(400);
        assert!(redact_caption_error_excerpt(&long).chars().count() <= 201);
    }

    fn http_outcome_label(outcome: CaptionHttpOutcome) -> String {
        match outcome {
            CaptionHttpOutcome::Ok => "ok".to_owned(),
            CaptionHttpOutcome::HttpError(status) => format!("http_error({status})"),
            CaptionHttpOutcome::Timeout => "timeout".to_owned(),
            CaptionHttpOutcome::ParseError => "parse_error".to_owned(),
        }
    }

    #[test]
    fn caption_http_outcome_labels_match_the_log_contract() {
        assert_eq!(http_outcome_label(CaptionHttpOutcome::Ok), "ok");
        assert_eq!(
            http_outcome_label(CaptionHttpOutcome::HttpError(400)),
            "http_error(400)"
        );
        assert_eq!(http_outcome_label(CaptionHttpOutcome::Timeout), "timeout");
        assert_eq!(
            http_outcome_label(CaptionHttpOutcome::ParseError),
            "parse_error"
        );
    }

    fn spawn_caption_http_service(
        status: u16,
        body: String,
        stall: Option<std::time::Duration>,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind caption mock");
        let address = listener.local_addr().expect("addr");
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0_u8; 8192];
            let _ = stream.read(&mut buffer);
            if let Some(stall) = stall {
                std::thread::sleep(stall);
                return;
            }
            let reason = if status == 200 { "OK" } else { "Error" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        (format!("http://{address}/v1"), handle)
    }

    fn caption_http_runtime() -> kovi::tokio::runtime::Runtime {
        kovi::tokio::runtime::Runtime::new().expect("caption http test runtime")
    }

    fn mock_caption_gateway(url: String) -> CaptionGateway {
        CaptionGateway {
            url,
            model: "deepseek-v4-flash".into(),
            wire_api: "chat_completions".into(),
            token: Some("sk-must-not-leak".into()),
            actor_authorization: None,
        }
    }

    #[test]
    fn caption_http_200_returns_text_and_usage() {
        let (url, handle) = spawn_caption_http_service(
            200,
            r#"{"choices":[{"message":{"content":"截图里写老登"}}],"usage":{"prompt_tokens":12,"completion_tokens":8}}"#.into(),
            None,
        );
        let result = caption_http_runtime().block_on(caption_image_via_gateway(
            &mock_caption_gateway(url),
            "data:image/png;base64,abc",
            &caption_prompt(80),
            2_000,
            96,
        ));
        handle.join().ok();
        assert_eq!(result.outcome, CaptionHttpOutcome::Ok);
        assert_eq!(http_outcome_label(result.outcome), "ok");
        assert_eq!(result.text.as_deref(), Some("截图里写老登"));
        assert_eq!(result.prompt_tokens, Some(12));
        assert_eq!(result.completion_tokens, Some(8));
        assert!(result.error_excerpt.is_none());
    }

    #[test]
    fn caption_http_400_is_http_error_and_redacts_the_body() {
        let (url, handle) = spawn_caption_http_service(
            400,
            r#"{"error":{"message":"bad key sk-leaked-secret-999","type":"invalid_request"}}"#
                .into(),
            None,
        );
        let result = caption_http_runtime().block_on(caption_image_via_gateway(
            &mock_caption_gateway(url),
            "data:image/png;base64,abc",
            &caption_prompt(80),
            2_000,
            96,
        ));
        handle.join().ok();
        assert_eq!(result.outcome, CaptionHttpOutcome::HttpError(400));
        assert_eq!(http_outcome_label(result.outcome), "http_error(400)");
        let excerpt = result.error_excerpt.expect("400 body should be logged");
        assert!(
            !excerpt.contains("sk-leaked-secret-999"),
            "key-like token leaked: {excerpt}"
        );
        assert!(excerpt.contains("[redacted]"), "{excerpt}");
        assert!(result.text.is_none());
    }

    #[test]
    fn caption_http_timeout_is_classified_as_timeout() {
        let (url, handle) = spawn_caption_http_service(
            200,
            r#"{"choices":[{"message":{"content":"太慢"}}]}"#.into(),
            Some(std::time::Duration::from_millis(400)),
        );
        let result = caption_http_runtime().block_on(caption_image_via_gateway(
            &mock_caption_gateway(url),
            "data:image/png;base64,abc",
            &caption_prompt(80),
            50,
            96,
        ));
        handle.join().ok();
        assert_eq!(result.outcome, CaptionHttpOutcome::Timeout);
        assert_eq!(http_outcome_label(result.outcome), "timeout");
        assert!(result.text.is_none());
        assert!(result.error_excerpt.is_some());
    }
}
