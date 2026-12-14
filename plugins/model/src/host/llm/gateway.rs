// SPDX-License-Identifier: GPL-3.0-only
//! surf 的模型调用入口：消息装配、图片片段、并发闸门与失败信封。
//!
//! 普通会话和深记忆共用请求管线，后者只接受完整的模型响应。

use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use kovi::serde_json::Value;

use crate::config;
use crate::host::llm::payload::ModelPayload;
use crate::host::llm::queue::{MODEL_QUEUE_DEPTH, MODEL_REQUEST_LIMIT, ModelQueueGuard};
use crate::host::llm::request::{ModelConf, apply_stream_usage_option, apply_thinking_mode};
use crate::host::llm::transport::{ResponseMode, round_trip_model_request};

/// 后台体检也用这份报文，避免只测到了非流式、无工具的文本端点。
pub(crate) fn chat_request_body(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    wire_api: &str,
    thinking_mode: &str,
    stream_include_usage: bool,
) -> Value {
    let conf = ModelConf {
        model,
        messages,
        stream: true,
        temperature: 0.7,
        max_tokens,
        tools: Some(tools),
        tool_choice: Some("auto"),
    };
    let mut body = serde_json::to_value(conf).expect("模型请求配置应可序列化");
    apply_thinking_mode(&mut body, wire_api, thinking_mode);
    apply_stream_usage_option(&mut body, wire_api, stream_include_usage);
    body
}

/// surf 的模型调用入口。
///
/// `wire_messages` 是调用方已装好的完整消息数组：固定 system、运行时 system、
/// 多轮对话历史（assistant / user），最后是当前轮或工具交换。顺序原样发出——
/// 这里不再拆分「前缀 + 工具尾巴」，也不再自己挑图片挂在哪条消息上（图片片段
/// 由调用方挂到最后一条 user 消息）。工具名与参数校验不经过任何文本协议。
pub(crate) async fn complete_chat_vision(
    wire_messages: Vec<Value>,
    tool_specs: &[Value],
    max_tokens: Option<u32>,
) -> ModelPayload {
    complete_chat(wire_messages, tool_specs, max_tokens, ResponseMode::Chat).await
}

/// 用于成功后要推进持久化检查点的调用，禁止用截断或修补得到的参数提交。
pub(crate) async fn complete_chat_strict(
    wire_messages: Vec<Value>,
    tool_specs: &[Value],
    max_tokens: Option<u32>,
) -> ModelPayload {
    complete_chat(wire_messages, tool_specs, max_tokens, ResponseMode::Strict).await
}

async fn complete_chat(
    wire_messages: Vec<Value>,
    tool_specs: &[Value],
    max_tokens: Option<u32>,
    mode: ResponseMode,
) -> ModelPayload {
    let config = config::get();
    let server_config = config.server_config();
    if !server_config.enabled() {
        return ModelPayload::failure("外部对话模型已禁用");
    }
    if let Err(error) = config::ServerConfig::validate_chat_protocol(server_config.wire_api()) {
        return ModelPayload::failure(error);
    }

    let max_output_tokens = max_tokens
        .unwrap_or_else(|| server_config.max_output_tokens())
        .min(server_config.max_output_tokens());
    let request_body = chat_request_body(
        server_config.model_name(),
        &wire_messages,
        tool_specs,
        max_output_tokens,
        server_config.wire_api(),
        server_config.thinking_mode(),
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
        queue_wait_ms,
        mode,
    )
    .await
    {
        Ok(payload) => payload,
        Err(failure) => failure.into_payload(),
    }
}
