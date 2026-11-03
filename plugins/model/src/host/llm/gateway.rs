// SPDX-License-Identifier: GPL-3.0-only
//! 一次原生工具调用的编排：消息装配、视图片段、并发闸门与失败信封。
//!
//! 整段从 `model::utils` 搬来，行为不变。两个风格入口（reply guidance /
//! plain style）仍调用 `model::utils` 里的生成器，它们是 legacy 专用路径，
//! 随 legacy 一起删；surf 只用 `params_model_with_native_tools_chat_vision`。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use kovi::serde_json::Value;

use crate::config;
use crate::host::llm::payload::ModelPayload;
use crate::host::llm::queue::{MODEL_QUEUE_DEPTH, MODEL_REQUEST_LIMIT, ModelQueueGuard};
use crate::host::llm::request::{
    ModelConf, apply_stream_usage_option, apply_thinking_mode, build_model_messages,
};
use crate::host::llm::transport::round_trip_model_request;
use crate::host::llm::wire::{BotMemory, Roles, is_model_error_response};
use crate::model::interrupt::ReplyTicket;
use crate::model::thinking::ThinkingReporter;
use crate::model::utils::{
    append_vision_analysis_or_degrade, generate_plain_style_context, generate_reply_guidance,
};
use crate::vision::VisionImage;

/// 原生 function-calling 请求：把工具声明透传给 OpenAI 兼容的 chat
/// completions API，并返回结构化载荷（正文 + provider 出的 tool_calls）。
///
/// `extra_wire` 是宿主工具循环累积的已序列化消息（带 `tool_calls` 的
/// assistant 消息与 `role: "tool"` 的结果消息），它们必须按顺序接在
/// `messages` 之后发送；工具名与参数校验不再经过任何文本协议。
pub(crate) async fn params_model_with_native_tools(
    messages: &mut [BotMemory],
    extra_wire: &[Value],
    tool_specs: &[Value],
    max_tokens: Option<u32>,
    vision_images: &[VisionImage],
    progress: Option<Arc<ThinkingReporter>>,
    reply_ticket: Option<ReplyTicket>,
) -> ModelPayload {
    params_model_with_native_tools_mode(
        messages,
        extra_wire,
        tool_specs,
        max_tokens,
        vision_images,
        progress,
        reply_ticket,
        NativeToolStyle::None,
        VisionDelivery::FollowProvider,
    )
    .await
}

/// Surf wake turns. When `[server_config] supports_vision` is on, pictures
/// ride this chat completion as `image_url` parts. They are not diverted to
/// the separate vision provider, and a text-only model does not start a
/// caption job. `engine = "legacy"` keeps [`params_model_with_native_tools`].
pub(crate) async fn params_model_with_native_tools_chat_vision(
    messages: &mut [BotMemory],
    extra_wire: &[Value],
    tool_specs: &[Value],
    max_tokens: Option<u32>,
    vision_images: &[VisionImage],
    progress: Option<Arc<ThinkingReporter>>,
    reply_ticket: Option<ReplyTicket>,
) -> ModelPayload {
    params_model_with_native_tools_mode(
        messages,
        extra_wire,
        tool_specs,
        max_tokens,
        vision_images,
        progress,
        reply_ticket,
        NativeToolStyle::None,
        VisionDelivery::ChatCompletionOnly,
    )
    .await
}

/// Where inbound pictures go on a native-tool chat completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VisionDelivery {
    /// Host reply path: a dedicated vision provider can take the pictures.
    FollowProvider,
    /// Surf wake: `supports_vision` puts the pictures on this request.
    /// Otherwise the turn stays text-only and does not start a caption job.
    ChatCompletionOnly,
}

/// 原生工具调用要附带的语气参考。
///
/// 三条路各自的口径不同，迁移前后必须一一对上，不能因为"多加了一个工具"顺手换掉语气：
/// 工具轮历来不带；宿主的结构化回复回合（原 legacy 文本协议那条路）带
/// `generate_reply_guidance`；普通可见回合带 `generate_plain_style_context`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeToolStyle {
    /// 不附带语气参考。
    None,
    /// `generate_reply_guidance`：宿主结构化回复回合本来就有这一份。
    ReplyGuidance,
    /// `generate_plain_style_context`：普通可见回合。
    PlainStyle,
}

/// 原生工具 + 宿主结构化回复回合的语气上下文。
///
/// 结构化回复回合（原先靠正文里的动作标记，现在靠 `reply_action` 工具）在非工具轮上
/// 一直带 `generate_reply_guidance`；加了工具不该把它丢掉——这与
/// [`params_model_with_native_tools_and_plain_style`] 修的是同一类问题。
pub(crate) async fn params_model_with_native_tools_and_reply_guidance(
    messages: &mut [BotMemory],
    extra_wire: &[Value],
    tool_specs: &[Value],
    max_tokens: Option<u32>,
    vision_images: &[VisionImage],
    progress: Option<Arc<ThinkingReporter>>,
    reply_ticket: Option<ReplyTicket>,
) -> ModelPayload {
    params_model_with_native_tools_mode(
        messages,
        extra_wire,
        tool_specs,
        max_tokens,
        vision_images,
        progress,
        reply_ticket,
        NativeToolStyle::ReplyGuidance,
        VisionDelivery::FollowProvider,
    )
    .await
}

/// 原生工具 + 普通可见回合的语气上下文。
///
/// 普通可见回合一直走 `PlainStyleContext`：它会把 `generate_plain_style_context`
/// （由心情/精力驱动的语气参考）作为最后一条 system 附上。为了给这样的回合加上
/// `sticker.list`，不能改用不带语气上下文的那条路——那等于为了让一次工具调用可用而
/// 把语气调丢了。所以这里保留语气上下文，只是多带工具。
pub(crate) async fn params_model_with_native_tools_and_plain_style(
    messages: &mut [BotMemory],
    extra_wire: &[Value],
    tool_specs: &[Value],
    max_tokens: Option<u32>,
    vision_images: &[VisionImage],
    progress: Option<Arc<ThinkingReporter>>,
    reply_ticket: Option<ReplyTicket>,
) -> ModelPayload {
    params_model_with_native_tools_mode(
        messages,
        extra_wire,
        tool_specs,
        max_tokens,
        vision_images,
        progress,
        reply_ticket,
        NativeToolStyle::PlainStyle,
        VisionDelivery::FollowProvider,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn params_model_with_native_tools_mode(
    messages: &mut [BotMemory],
    extra_wire: &[Value],
    tool_specs: &[Value],
    max_tokens: Option<u32>,
    vision_images: &[VisionImage],
    progress: Option<Arc<ThinkingReporter>>,
    reply_ticket: Option<ReplyTicket>,
    style: NativeToolStyle,
    vision_delivery: VisionDelivery,
) -> ModelPayload {
    let payload = params_model_with_native_tools_mode_inner(
        messages,
        extra_wire,
        tool_specs,
        max_tokens,
        vision_images,
        progress,
        reply_ticket,
        style,
        vision_delivery,
    )
    .await;
    if is_model_error_response(&payload.content)
        && let Some(ticket) = reply_ticket
    {
        crate::model::turn_failure::note_model_failure(
            Some(ticket),
            crate::model::turn_failure::ModelFailureStage::Generation,
        );
    }
    payload
}

#[allow(clippy::too_many_arguments)]
async fn params_model_with_native_tools_mode_inner(
    messages: &mut [BotMemory],
    extra_wire: &[Value],
    tool_specs: &[Value],
    max_tokens: Option<u32>,
    vision_images: &[VisionImage],
    progress: Option<Arc<ThinkingReporter>>,
    reply_ticket: Option<ReplyTicket>,
    style: NativeToolStyle,
    vision_delivery: VisionDelivery,
) -> ModelPayload {
    let config = config::get();
    let server_config = config.server_config();
    if !server_config.enabled() {
        return ModelPayload::failure("外部对话模型已禁用");
    }
    if server_config.wire_api() != "chat_completions" {
        return ModelPayload::failure("当前部署的 API 协议不支持原生工具调用");
    }

    let mut request_messages = messages.to_owned();
    match style {
        NativeToolStyle::None => {}
        NativeToolStyle::ReplyGuidance => request_messages.push(BotMemory {
            role: Roles::System,
            content: generate_reply_guidance(&request_messages).await,
        }),
        NativeToolStyle::PlainStyle => request_messages.push(BotMemory {
            role: Roles::System,
            content: generate_plain_style_context(&request_messages).await,
        }),
    }
    if progress.is_some() {
        request_messages.push(BotMemory {
            role: Roles::System,
            content: super::output::THINKING_PROTOCOL.to_string(),
        });
    }

    let vision_disabled = config.vision().disabled();
    let (model_vision_images, run_external_vision) = match vision_delivery {
        VisionDelivery::ChatCompletionOnly => {
            let attached = if server_config.supports_vision() {
                vision_images
            } else {
                &[]
            };
            (attached, false)
        }
        VisionDelivery::FollowProvider => {
            let force_external_vision = !vision_disabled
                && !vision_images.is_empty()
                && !matches!(config.vision().provider(), "auto")
                && server_config.supports_vision();
            let attached = if server_config.supports_vision() && !force_external_vision {
                vision_images
            } else {
                &[]
            };
            // 视觉 Provider 显式禁用时跳过图片分析：正文留空，主模型看不到图片，
            // 而"看不到图"本来就有一条不吭声的出路（照对方文字接，不提图），
            // 不需要任何错误路径。
            let external = !vision_disabled
                && (!server_config.supports_vision() || force_external_vision)
                && !vision_images.is_empty();
            (attached, external)
        }
    };
    if run_external_vision {
        // 先克隆成 owned：降级路径要可变借用 `request_messages` 往最后一条用户消息
        // 上追加说明，借用与追问的问题不能同时活着。
        let question = request_messages
            .iter()
            .rev()
            .find(|message| message.role == Roles::User)
            .map(|message| message.content.clone())
            .unwrap_or_default();
        append_vision_analysis_or_degrade(
            &mut request_messages,
            vision_images,
            &question,
            reply_ticket,
        )
        .await;
    }

    let max_output_tokens = max_tokens
        .unwrap_or_else(|| server_config.max_output_tokens())
        .min(server_config.max_output_tokens());
    let mut wire_messages = build_model_messages(&request_messages, model_vision_images);
    wire_messages.extend_from_slice(extra_wire);
    let bot_conf = ModelConf {
        model: server_config.model_name(),
        messages: &wire_messages,
        stream: true,
        temperature: 0.7,
        max_tokens: max_output_tokens,
        tools: Some(tool_specs),
        tool_choice: Some("auto"),
    };
    let mut request_body = serde_json::to_value(bot_conf).expect("模型请求配置应可序列化");
    apply_thinking_mode(
        &mut request_body,
        server_config.wire_api(),
        server_config.thinking_mode(),
    );
    apply_stream_usage_option(
        &mut request_body,
        server_config.wire_api(),
        server_config.stream_include_usage(),
    );
    let token = if server_config.requires_auth() {
        server_config.resolved_api_key()
    } else {
        None
    };
    // 替身在场时请求不会出网，缺密钥无所谓。这样 seam 测试既能覆盖提示词组装，
    // 又不必在测试进程里塞真密钥。
    #[cfg(test)]
    let tokenless_request_ok = crate::model::llm_mock::is_installed();
    #[cfg(not(test))]
    let tokenless_request_ok = false;
    if server_config.requires_auth() && token.is_none() && !tokenless_request_ok {
        return ModelPayload::failure(&server_config.missing_api_key_message());
    }
    let queue_depth = MODEL_QUEUE_DEPTH.fetch_add(1, Ordering::AcqRel) + 1;
    if queue_depth > config.traffic().max_model_queue() {
        MODEL_QUEUE_DEPTH.fetch_sub(1, Ordering::AcqRel);
        return ModelPayload::failure("模型请求队列已满，请稍后再试");
    }
    let queue_guard = ModelQueueGuard;
    let queue_started = Instant::now();
    let permit = kovi::tokio::time::timeout(
        Duration::from_secs(config.traffic().model_queue_timeout_secs()),
        MODEL_REQUEST_LIMIT.acquire(),
    )
    .await;
    drop(queue_guard);
    let _permit = match permit {
        Ok(Ok(permit)) => permit,
        Ok(Err(error)) => return ModelPayload::failure(&format!("模型请求队列已关闭: {error}")),
        Err(_) => return ModelPayload::failure("等待模型请求配额超时，请稍后再试"),
    };
    let queue_wait_ms = queue_started.elapsed().as_millis();
    match round_trip_model_request(
        &request_body,
        &server_config.endpoint(),
        token.as_deref(),
        server_config.actor_authorization(),
        server_config.request_timeout_secs(),
        server_config.max_retries(),
        config.traffic().max_model_response_bytes(),
        progress
            .as_deref()
            .map(|sink| sink as &dyn crate::host::llm::ProgressSink),
        queue_wait_ms,
    )
    .await
    {
        Ok(payload) => payload,
        Err(failure) => failure.into_payload(),
    }
}
