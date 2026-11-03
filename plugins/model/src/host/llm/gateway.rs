// SPDX-License-Identifier: GPL-3.0-only
//! surf 的模型调用入口：消息装配、图片片段、并发闸门与失败信封。
//!
//! 原先这里还有两条 legacy 风格入口（reply guidance / plain style），它们随
//! legacy 回合一起删除；surf 只用 [`complete_chat_vision`]。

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
use crate::host::llm::wire::BotMemory;
use crate::host::vision::VisionImage;

/// surf 的模型调用入口。
///
/// `extra_wire` 是宿主工具循环累积的已序列化消息（带 `tool_calls` 的
/// assistant 消息与 `role: "tool"` 的结果消息），它们必须按顺序接在
/// `messages` 之后发送；工具名与参数校验不再经过任何文本协议。
///
/// 图片只在 `[server_config] supports_vision` 打开时作为 `image_url` 片段搭这次
/// chat completion；纯文本模型不会因此起一个 caption 任务。
pub(crate) async fn complete_chat_vision(
    messages: &mut [BotMemory],
    extra_wire: &[Value],
    tool_specs: &[Value],
    max_tokens: Option<u32>,
    vision_images: &[VisionImage],
) -> ModelPayload {
    let config = config::get();
    let server_config = config.server_config();
    if !server_config.enabled() {
        return ModelPayload::failure("外部对话模型已禁用");
    }
    if server_config.wire_api() != "chat_completions" {
        return ModelPayload::failure("当前部署的 API 协议不支持原生工具调用");
    }

    let request_messages = messages.to_owned();
    let model_vision_images = if server_config.supports_vision() {
        vision_images
    } else {
        &[]
    };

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
        None,
        queue_wait_ms,
    )
    .await
    {
        Ok(payload) => payload,
        Err(failure) => failure.into_payload(),
    }
}
