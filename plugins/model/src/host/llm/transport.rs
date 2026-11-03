// SPDX-License-Identifier: GPL-3.0-only
//! 一次模型请求的收发：重试、熔断、SSE 解析与用量提取。
//!
//! 整段从 `model::utils` 搬来，行为不变。仍引用的宿主件：
//! `host::llm::health`（供应商健康）、`model::llm_trace::current_purpose`
//! （用量归属）、`model::llm_mock`（测试替身，仅 `cfg(test)`），以及
//! `model::utils` 里尚未搬走的几个小件（截断、事故文本、HTTP 客户端与四个常量）。
//! 后两组是下一轮要拆掉的最后一层。

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use kovi::serde_json::{Map, Value};
use reqwest::Client;
use tracing::warn;

use crate::host::llm::payload::{ModelCallFailure, ModelPayload, ModelUsage, extract_usage};
use crate::host::llm::wire::NativeToolCall;
use crate::model::thinking::{ThinkingReporter, strip_prompt_echo, strip_thinking_notices};
use crate::model::utils::{
    called_tool_names, complete_truncated_json_object, offered_memory_search,
};
use crate::vision::extract_response_content;

/// 发送一次模型请求并读取结构化响应（正文 + 原生工具调用），按重试
/// 策略与日志约定处理失败。所有走网关的模型调用（普通对话与原生
/// tool-calling 轮次）共用这条管线，保证超时、计费与审计口径一致。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn round_trip_model_request(
    request_body: &Value,
    endpoint: &str,
    token: Option<&str>,
    actor_authorization: &str,
    request_timeout_secs: u64,
    configured_retries: u8,
    max_response_bytes: usize,
    progress: Option<&ThinkingReporter>,
    queue_wait_ms: u128,
) -> Result<ModelPayload, ModelCallFailure> {
    // 测试替身：装了就用它，不走网络。放在最前面，连重试逻辑一起跳过——
    // seam 测试要的是"管道跑通没有"，不是重试策略。
    #[cfg(test)]
    if let Some(mock) = crate::model::llm_mock::take_payload_response(request_body) {
        return Ok(ModelPayload {
            content: mock.content,
            tool_calls: mock.tool_calls,
            finish_reason: Some("stop".to_string()),
            usage: None,
        });
    }
    #[cfg(test)]
    if let Some(content) = crate::model::llm_mock::take_response(request_body) {
        return Ok(ModelPayload {
            content,
            tool_calls: Vec::new(),
            finish_reason: Some("stop".to_string()),
            usage: None,
        });
    }

    // **供应商级熔断闸**：上游已经明确拒收（鉴权/计费类终态错误）时不再出网。
    //
    // 放在这个位置而不是调用方：这里是**唯一**的出网入口（两个调用方都走到这里），
    // 放一处就等于全覆盖。代价是仍会先占一次队列配额再立刻归还——那点开销换的是
    // 「不会有人漏加一处闸」。
    if let Some(error) = crate::host::llm::health::breaker_error() {
        // **照样进轨迹**：它没出网，所以不计入用量与 token，但"调用被本地闸挡下了"
        // 必须看得见——否则事故期间 `#llm-trace` 会读成"这段时间她没调用过模型"，
        // 而真相是"调用被挡下了 N 次"，两者的下一步动作完全不同。
        crate::model::llm_trace::record_suppressed(request_body, &error);
        // 已经报过：进入不可用那一刻喊过一次，之后每 `SUPPRESSED_LOG_WINDOW` 汇总一次。
        return Err(ModelCallFailure::already_reported(error));
    }

    let mut last_error = String::new();
    let mut payload_response = None;
    // 本次调用里"重试也不会变"的那个状态码（HTTP 401/402/403…）。
    // 它是 [`crate::host::llm::health`] 的唯一输入：只有终态拒绝才说明供应商不可用，
    // 5xx/429/超时会自己变好，接进去就是误报。
    let mut terminal_status: Option<u16> = None;
    let attempt_started_total = Instant::now();
    let max_attempts = model_attempt_count(configured_retries);
    for attempt in 0..max_attempts {
        let attempt_started = Instant::now();
        let mut request = MODEL_CLIENT
            .post(endpoint)
            .timeout(Duration::from_secs(request_timeout_secs))
            .json(request_body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if !actor_authorization.trim().is_empty() {
            request = request.header("x-openai-actor-authorization", actor_authorization);
        }
        let result = request.send().await;

        match result {
            Ok(response) if response.status().is_success() => {
                let status = response.status();
                match read_model_payload(
                    response,
                    progress,
                    max_response_bytes,
                    stream_idle_timeout(Duration::from_secs(request_timeout_secs)),
                )
                .await
                {
                    Ok(payload) => {
                        crate::model::llm_trace::record_success(
                            request_body,
                            &payload,
                            attempt_started.elapsed(),
                            (attempt + 1) as u32,
                            max_attempts as u32,
                        );
                        crate::host::llm::health::record_call_success();
                        kovi::log::info!(
                            "Model gateway attempt: purpose={} attempt={}/{} queue_wait_ms={} elapsed_ms={} status={} terminal=success response_chars={} tool_calls={} finish_reason={} memory_tool={} called={}",
                            crate::model::llm_trace::current_purpose(),
                            attempt + 1,
                            max_attempts,
                            queue_wait_ms,
                            attempt_started.elapsed().as_millis(),
                            status.as_u16(),
                            payload.content.chars().count(),
                            payload.tool_calls.len(),
                            payload.finish_reason.as_deref().unwrap_or("none"),
                            // **"主动回忆率"的两格**（第 4 步的验收数）：分母 = 这次请求
                            // 声明了哪些工具（含不含 `memory.search`）；分子 = 这次响应真的
                            // 调了哪些。此前只有 `tool_calls=N`，两件事都数不出来。
                            offered_memory_search(request_body),
                            called_tool_names(&payload.tool_calls),
                        );
                        payload_response = Some(payload);
                        break;
                    }
                    Err(error) => {
                        kovi::log::warn!(
                            "Model gateway attempt: purpose={} attempt={}/{} queue_wait_ms={} elapsed_ms={} status={} terminal=parse_error",
                            crate::model::llm_trace::current_purpose(),
                            attempt + 1,
                            max_attempts,
                            queue_wait_ms,
                            attempt_started.elapsed().as_millis(),
                            status.as_u16(),
                        );
                        last_error = format!("模型响应解析失败: {error}");
                    }
                }
            }
            Ok(response) => {
                let status = response.status();
                let detail = kovi::tokio::time::timeout(
                    MODEL_ERROR_BODY_TIMEOUT,
                    model_error_response_detail(response),
                )
                .await
                .ok()
                .flatten();
                last_error = match detail {
                    Some(detail) => format!("模型请求返回 HTTP {status}: {detail}"),
                    None => format!("模型请求返回 HTTP {status}"),
                };
                // 判据只写一处：日志里那个 `retryable=` 与下面这个分支必须同源，
                // 否则会出现"日志说可重试、代码却 break 了"这种自相矛盾的读数。
                let retryable = status.is_server_error()
                    || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                    || status == reqwest::StatusCode::REQUEST_TIMEOUT;
                kovi::log::warn!(
                    "Model gateway attempt: purpose={} attempt={}/{} queue_wait_ms={} elapsed_ms={} status={} terminal=http_error retryable={}",
                    crate::model::llm_trace::current_purpose(),
                    attempt + 1,
                    max_attempts,
                    queue_wait_ms,
                    attempt_started.elapsed().as_millis(),
                    status.as_u16(),
                    retryable,
                );
                if !retryable {
                    // **只有鉴权/计费类才代表「供应商不可用」**：400 / 404 / 413 / 422
                    // 说的是「这一次的请求有问题」（超上下文、endpoint 配错、图片撑爆
                    // 请求体），供应商本身好得很。把它们也计进去，连续三次请求体错误
                    // 就会把整条链路熔断掉，健康检查也跟着报假警。
                    if crate::host::llm::health::is_provider_rejection(status.as_u16()) {
                        terminal_status = Some(status.as_u16());
                    }
                    break;
                }
            }
            Err(error) => {
                let retryable = error.is_timeout() || error.is_connect() || error.is_request();
                let category = if error.is_timeout() {
                    "超时"
                } else if error.is_connect() {
                    "连接"
                } else if error.is_request() {
                    "请求"
                } else {
                    "网络"
                };
                kovi::log::warn!(
                    "Model gateway attempt: purpose={} attempt={}/{} queue_wait_ms={} elapsed_ms={} status=none terminal=request_error category={} retryable={}",
                    crate::model::llm_trace::current_purpose(),
                    attempt + 1,
                    max_attempts,
                    queue_wait_ms,
                    attempt_started.elapsed().as_millis(),
                    category,
                    retryable,
                );
                last_error = format!("模型请求失败（{category}）: {error}");
                if !retryable {
                    break;
                }
            }
        }

        if attempt + 1 < max_attempts {
            println!(
                "[WARN] 模型请求失败，第 {}/{} 次后重试: {}",
                attempt + 1,
                max_attempts,
                last_error
            );
            let delay_ms = 350_u64.saturating_mul(1_u64 << attempt.min(4));
            kovi::tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    match payload_response {
        Some(payload) => Ok(payload),
        None => {
            // 整次调用彻底失败（重试耗尽）也进轨迹：否则 `#llm-trace` 里
            // 只看得到成功的调用，"她为什么不回话"就还是没有线索。
            crate::model::llm_trace::record_failure(
                request_body,
                attempt_started_total.elapsed(),
                max_attempts as u32,
                max_attempts as u32,
                &last_error,
            );
            // 终态拒绝（上游明确不收，重试也不会变）进供应商可用性那一层。
            // 这是它**唯一**的写入点，所以写在最后、且只在真的发生过终态拒绝时：
            // 可重试失败（5xx/429/超时）不进——它们会自己变好，接进去就是误报。
            //
            // 返回值 = "这个失败已经由供应商层报过"。进入不可用那一刻报一次、
            // 之后按窗口汇总；调用方据此不再为每一次注定失败的调用各打一行
            // `[ERROR]`（那正是把这条结论自己淹掉的方式）。
            let already_reported = match terminal_status {
                Some(status) => crate::host::llm::health::record_terminal_failure(
                    status,
                    &truncate_chars(&last_error, 160),
                ),
                None => false,
            };
            if already_reported {
                Err(ModelCallFailure::already_reported(last_error))
            } else {
                Err(ModelCallFailure::reported(last_error))
            }
        }
    }
}

pub(crate) fn model_attempt_count(configured_retries: u8) -> usize {
    usize::from(configured_retries.saturating_add(1))
}

/// SSE 流的空闲判据：不超过整请求超时——配置比它还短时以配置为准，两条闸不会互相矛盾。
pub(crate) fn stream_idle_timeout(request_timeout: Duration) -> Duration {
    MODEL_STREAM_IDLE_TIMEOUT.min(request_timeout)
}

pub(crate) async fn model_error_response_detail(mut response: reqwest::Response) -> Option<String> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MODEL_ERROR_BODY_BYTES as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len().saturating_add(chunk.len()) > MAX_MODEL_ERROR_BODY_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    let value = serde_json::from_slice::<Value>(&body).ok()?;
    let error = value.get("error");
    let kind = error
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .or_else(|| value.get("type").and_then(Value::as_str));
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| value.get("message").and_then(Value::as_str));
    match (kind, message) {
        (Some(kind), Some(message)) => Some(format!(
            "{}: {}",
            compact_incident_text(kind, 80, "upstream_error"),
            compact_incident_text(message, 240, "上游未提供错误详情")
        )),
        (Some(kind), None) => Some(compact_incident_text(kind, 80, "upstream_error")),
        (None, Some(message)) => Some(compact_incident_text(message, 240, "上游未提供错误详情")),
        (None, None) => None,
    }
}

/// 流式 tool_calls 分片聚合器：按 API 分配的 index 归并同一个调用的
/// id/name/arguments 增量。
#[derive(Default, Clone)]
pub(crate) struct NativeToolCallDelta {
    pub(crate) index: usize,
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
    pub(crate) saw_delta: bool,
}

pub(crate) const MAX_NATIVE_TOOL_ARGUMENTS_BYTES: usize = 64 * 1024;

pub(crate) fn finalize_native_tool_calls(deltas: &[NativeToolCallDelta]) -> Vec<NativeToolCall> {
    let mut present = deltas
        .iter()
        .filter(|delta| delta.saw_delta)
        .collect::<Vec<_>>();
    present.sort_by_key(|delta| delta.index);
    present
        .into_iter()
        .map(|delta| {
            let mut raw = delta.arguments.trim().to_string();
            if raw.len() > MAX_NATIVE_TOOL_ARGUMENTS_BYTES {
                // 按字节封顶，但要落在字符边界上：`String::truncate` 在非边界处直接
                // panic，而这里的入参是模型逐块吐出来的 JSON 片段，中文参数完全正常
                // （64 KiB 处正好切在一个三字节汉字中间就够触发）。切到边界以内只是
                // 少几个字节，后面的 `complete_truncated_json_object` 仍能修复残断对象。
                raw.truncate(raw.floor_char_boundary(MAX_NATIVE_TOOL_ARGUMENTS_BYTES));
            }
            let mut arguments = Map::new();
            if !raw.is_empty() {
                if let Ok(value) = serde_json::from_str::<Map<String, Value>>(&raw) {
                    arguments = value;
                }
                // A stream cut off at a closing delimiter is unambiguous for
                // object-shaped schemas; reuse the existing repair for the
                // common unterminated case instead of silently dropping a call.
                else if let Some(completed) =
                    complete_truncated_json_object(&raw, MAX_NATIVE_TOOL_ARGUMENTS_BYTES)
                    && let Ok(value) = serde_json::from_str::<Map<String, Value>>(&completed)
                {
                    arguments = value;
                }
            }
            NativeToolCall {
                id: delta.id.clone(),
                name: delta.name.clone(),
                arguments,
                raw_arguments: raw,
            }
        })
        .collect()
}

pub(crate) async fn read_model_payload(
    mut response: reqwest::Response,
    reporter: Option<&ThinkingReporter>,
    max_response_bytes: usize,
    stream_idle_timeout: Duration,
) -> Result<ModelPayload, String> {
    let is_event_stream = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(';').next().is_some_and(|media_type| {
                media_type.trim().eq_ignore_ascii_case("text/event-stream")
            })
        });
    let body_limit = if is_event_stream {
        max_response_bytes
            .saturating_mul(8)
            .min(MAX_STREAM_ENVELOPE_BYTES)
            .max(max_response_bytes)
    } else {
        max_response_bytes
    };
    if response
        .content_length()
        .is_some_and(|length| length > body_limit as u64)
    {
        return Err(format!("模型响应超过 {} 字节上限", body_limit));
    }
    let mut raw_body = Vec::new();
    let mut pending = Vec::new();
    let mut streamed_content = String::new();
    let mut tool_deltas: Vec<NativeToolCallDelta> = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut stream_completed = false;
    // 流式用量通常只在最后一个 chunk 里（`stream_options.include_usage`），
    // 所以整条流只保留最后一次报的值。
    let mut stream_usage: Option<ModelUsage> = None;

    'stream: loop {
        // 上游中途静默：SSE 流按空闲判据尽快失败（上层会立刻重试），非流式响应不套它
        // ——那种响应的正文是生成结束时一次性到达的，中间本来就一个字节都没有。
        let chunk = if is_event_stream {
            match kovi::tokio::time::timeout(stream_idle_timeout, response.chunk()).await {
                Ok(chunk) => chunk.map_err(|error| format!("模型响应读取失败: {error}"))?,
                Err(_) => {
                    return Err(format!(
                        "模型流式响应空闲超过 {} 秒（上游在响应中途停止发送数据）",
                        stream_idle_timeout.as_secs()
                    ));
                }
            }
        } else {
            response
                .chunk()
                .await
                .map_err(|error| format!("模型响应读取失败: {error}"))?
        };
        let Some(chunk) = chunk else {
            break;
        };
        if raw_body.len().saturating_add(chunk.len()) > body_limit {
            return Err(format!("模型响应超过 {} 字节上限", body_limit));
        }
        raw_body.extend_from_slice(&chunk);
        pending.extend_from_slice(&chunk);
        while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
            let line = pending.drain(..=newline).collect::<Vec<_>>();
            if parse_stream_line(
                &line,
                &mut streamed_content,
                &mut tool_deltas,
                &mut finish_reason,
                &mut stream_usage,
            )? {
                stream_completed = true;
                break 'stream;
            }
        }
    }
    if !stream_completed && !pending.is_empty() {
        stream_completed = parse_stream_line(
            &pending,
            &mut streamed_content,
            &mut tool_deltas,
            &mut finish_reason,
            &mut stream_usage,
        )?;
    }

    if !streamed_content.trim().is_empty() || tool_deltas.iter().any(|delta| delta.saw_delta) {
        if streamed_content.len() > max_response_bytes {
            return Err(format!("模型正文超过 {} 字节上限", max_response_bytes));
        }
        if is_event_stream && !stream_completed {
            warn!("模型流式响应在终态事件前结束，使用已接收的完整正文");
        }
        return finalize_model_payload(
            ModelPayload {
                content: streamed_content,
                tool_calls: finalize_native_tool_calls(&tool_deltas),
                finish_reason,
                usage: stream_usage,
            },
            reporter,
        )
        .await;
    }

    if is_event_stream {
        return Err("模型流式响应中缺少可读内容".to_string());
    }

    let body =
        String::from_utf8(raw_body).map_err(|error| format!("模型响应不是有效 UTF-8: {error}"))?;
    let value: Value =
        serde_json::from_str(&body).map_err(|error| format!("模型响应解析失败: {error}"))?;
    let content = extract_response_content(&value).unwrap_or_default();
    let tool_calls = extract_message_tool_calls(&value);
    if content.trim().is_empty() && tool_calls.is_empty() {
        return Err("模型响应中缺少可读内容".to_string());
    }
    let finish_reason = value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    let usage = extract_usage(&value);
    finalize_model_payload(
        ModelPayload {
            content,
            tool_calls,
            finish_reason,
            usage,
        },
        reporter,
    )
    .await
}

pub(crate) async fn finalize_model_payload(
    mut payload: ModelPayload,
    reporter: Option<&ThinkingReporter>,
) -> Result<ModelPayload, String> {
    let visible = strip_prompt_echo(&payload.content).unwrap_or_default();
    if visible != payload.content.trim() {
        kovi::log::warn!(
            "Model gateway removed internal output: raw_chars={} visible_chars={}",
            payload.content.chars().count(),
            visible.chars().count(),
        );
    }
    let content = strip_thinking_notices(visible);
    if content.is_empty() && payload.tool_calls.is_empty() {
        return Err("模型响应剥离思考或内部标记后缺少可读内容".to_string());
    }
    // 结束标记可能在后续 SSE 事件中才到达，完整响应到齐前不能把思考里的状态提示发出去。
    if let Some(reporter) = reporter {
        reporter.observe_model_output(visible).await;
    }
    payload.content = content;
    Ok(payload)
}

/// Extract the `tool_calls` array from a non-streamed chat completion
/// response (`choices[0].message.tool_calls`).
pub(crate) fn extract_message_tool_calls(value: &Value) -> Vec<NativeToolCall> {
    let Some(calls) = value
        .pointer("/choices/0/message/tool_calls")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    calls
        .iter()
        .filter_map(|call| {
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .map(str::to_string)?;
            if name.is_empty() {
                return None;
            }
            let raw_arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut arguments = Map::new();
            if !raw_arguments.is_empty()
                && let Ok(value) = serde_json::from_str::<Map<String, Value>>(&raw_arguments)
            {
                arguments = value;
            }
            Some(NativeToolCall {
                id: call
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name,
                arguments,
                raw_arguments,
            })
        })
        .collect()
}

pub(crate) fn parse_stream_line(
    line: &[u8],
    streamed_content: &mut String,
    tool_deltas: &mut Vec<NativeToolCallDelta>,
    finish_reason: &mut Option<String>,
    usage: &mut Option<ModelUsage>,
) -> Result<bool, String> {
    let line = String::from_utf8_lossy(line);
    let line = line.trim().trim_end_matches('\r');
    let Some(data) = line.strip_prefix("data:").map(str::trim) else {
        return Ok(false);
    };
    if data.is_empty() {
        return Ok(false);
    }
    if data == "[DONE]" {
        return Ok(true);
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return Ok(false);
    };

    // 用量上报与正文无关：Chat Completions 把 `usage` 放在最后一个 chunk，
    // Responses 把它嵌在 `response.completed` 的响应体里。两处都收，
    // 且只在真的报了值时才覆盖（有些实现会先发一个空 usage 的占位块）。
    if let Some(reported) =
        extract_usage(&value).or_else(|| value.get("response").and_then(extract_usage))
    {
        *usage = Some(reported);
    }

    // Native tool-call deltas are emitted independently of content. Capture
    // them for both Chat Completions (`delta.tool_calls`) and Responses
    // (`response.output_item.added` + `response.function_call_arguments.delta`).
    accumulate_stream_tool_calls(&value, tool_deltas);
    if let Some(reason) = value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
    {
        *finish_reason = Some(reason.to_string());
    }

    match value.get("type").and_then(Value::as_str) {
        Some("response.output_text.done") => {
            if let Some(text) = value.get("text").and_then(Value::as_str) {
                append_stream_delta(streamed_content, text);
            }
        }
        Some("response.completed") => {
            if let Some(content) = value
                .get("response")
                .and_then(extract_response_content)
                .or_else(|| extract_response_content(&value))
            {
                streamed_content.clear();
                streamed_content.push_str(&content);
            }
            return Ok(true);
        }
        Some("response.failed" | "response.incomplete" | "error") => {
            return Err(stream_terminal_error(&value));
        }
        _ => {
            if let Some(delta) = extract_stream_delta(&value) {
                streamed_content.push_str(delta);
            }
        }
    }
    Ok(false)
}

/// Accumulate provider-native tool-call deltas from a streamed event.
pub(crate) fn accumulate_stream_tool_calls(
    value: &Value,
    tool_deltas: &mut Vec<NativeToolCallDelta>,
) {
    // Chat Completions format: choices[0].delta.tool_calls[index].
    if let Some(calls) = value
        .pointer("/choices/0/delta/tool_calls")
        .and_then(Value::as_array)
    {
        for call in calls {
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(calls.len() as u64 - 1) as usize;
            if !tool_deltas.iter().any(|delta| delta.index == index) {
                tool_deltas.push(NativeToolCallDelta {
                    index,
                    ..Default::default()
                });
            }
            let Some(delta) = tool_deltas.iter_mut().find(|delta| delta.index == index) else {
                continue;
            };
            delta.saw_delta = true;
            if delta.id.is_empty()
                && let Some(id) = call.get("id").and_then(Value::as_str)
            {
                delta.id = id.to_string();
            }
            if delta.name.is_empty()
                && let Some(name) = call.pointer("/function/name").and_then(Value::as_str)
            {
                delta.name = name.to_string();
            }
            if let Some(arguments) = call.pointer("/function/arguments").and_then(Value::as_str) {
                append_stream_delta(&mut delta.arguments, arguments);
            }
        }
    }
    // Responses format: a function_call output item followed by argument deltas.
    if let Some(item) = value.get("item").and_then(Value::as_object)
        && item.get("type").and_then(Value::as_str) == Some("function_call")
    {
        let index = tool_deltas.len();
        tool_deltas.push(NativeToolCallDelta {
            index,
            ..Default::default()
        });
        let delta = tool_deltas.last_mut().expect("just pushed");
        delta.saw_delta = true;
        if let Some(id) = item.get("call_id").and_then(Value::as_str) {
            delta.id = id.to_string();
        }
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            delta.name = name.to_string();
        }
    }
    if let Some(arguments) = value.pointer("/delta").and_then(Value::as_str).filter(|_| {
        value.get("type").and_then(Value::as_str) == Some("response.function_call_arguments.delta")
    }) && let Some(id) = value.get("item_id").and_then(Value::as_str)
    {
        if !tool_deltas
            .iter()
            .any(|delta| delta.id == id || delta.id.is_empty())
        {
            tool_deltas.push(NativeToolCallDelta {
                index: tool_deltas.len(),
                id: id.to_string(),
                ..Default::default()
            });
        }
        let delta = tool_deltas
            .iter_mut()
            .find(|delta| delta.id == id || delta.id.is_empty())
            .expect("matched above");
        delta.saw_delta = true;
        delta.id = id.to_string();
        append_stream_delta(&mut delta.arguments, arguments);
    }
}

pub(crate) fn stream_terminal_error(value: &Value) -> String {
    let event_type = value.get("type").and_then(Value::as_str).unwrap_or("error");
    let detail = value
        .pointer("/response/error/message")
        .or_else(|| value.pointer("/error/message"))
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .map(|message| truncate_chars(message.trim(), 240))
        .filter(|message| !message.is_empty());
    detail.map_or_else(
        || format!("模型流式响应异常终止: {event_type}"),
        |detail| format!("模型流式响应异常终止: {event_type}: {detail}"),
    )
}

/// Accept both standard incremental SSE deltas and gateways that incorrectly
/// send the full text accumulated so far in each event. The latter would
/// otherwise duplicate tool markers and make an otherwise valid call fail
/// protocol parsing.
pub(crate) fn append_stream_delta(streamed_content: &mut String, delta: &str) {
    if delta.is_empty() {
        return;
    }
    if streamed_content.is_empty() {
        streamed_content.push_str(delta);
    } else if delta == streamed_content {
        // Duplicate cumulative snapshot; keep the assembled response.
    } else if delta.starts_with(streamed_content.as_str()) {
        streamed_content.clear();
        streamed_content.push_str(delta);
    } else if streamed_content.starts_with(delta) {
        // A shorter cumulative snapshot arrived out of order; retain the
        // longer prefix instead of regressing the assembled response.
    } else {
        streamed_content.push_str(delta);
    }
}

pub(crate) fn extract_stream_delta(value: &Value) -> Option<&str> {
    if value.get("type").and_then(Value::as_str) == Some("response.output_text.delta") {
        return value.get("delta").and_then(Value::as_str);
    }
    value
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("delta"))
        .and_then(|delta| delta.get("content"))
        .and_then(Value::as_str)
}

pub(crate) const MAX_STREAM_ENVELOPE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) const MAX_MODEL_ERROR_BODY_BYTES: usize = 16 * 1024;

pub(crate) const MODEL_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) const MODEL_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) static MODEL_CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("模型 HTTP 客户端应可创建")
});

pub(crate) fn compact_incident_text(value: &str, max_chars: usize, empty: &str) -> String {
    let compact = value.replace(['\r', '\n'], " ");
    if compact.trim().is_empty() {
        empty.to_string()
    } else {
        truncate_chars(compact.trim(), max_chars)
    }
}

pub(crate) fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut truncated = value
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    truncated.push('…');
    truncated
}
