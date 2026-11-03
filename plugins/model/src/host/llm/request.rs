// SPDX-License-Identifier: GPL-3.0-only
//! 出网请求体的构造：消息数组、tools、视图片段与两个线路开关。
//!
//! 这一块不碰任何回合状态机，所以能整块搬进 `host`；`model::utils` 仍在
//! 转出它们，legacy 的调用点一行没改。

use kovi::serde_json::{Value, json};
use serde::Serialize;

use crate::host::llm::wire::{BotMemory, Roles};
use crate::host::vision::VisionImage;

/// 模型配置结构体
///
/// 用于向AI模型发送请求时的配置参数
///
/// # 报文里键的顺序是有意义的——但它**不**由这里的字段顺序决定
///
/// 上游按**前缀**打折：与上一次请求逐字节相同的那段开头才算命中，所以报文里
/// **在 `messages` 之前**的每个键都必须逐轮不变，否则整段消息（也就是整段历史）
/// 每一轮都对缓存失效。
///
/// 而这条性质**不是**"把 `messages` 写在前面"能保证的：`serde_json::Map` 默认是
/// BTreeMap（本仓库没开 `preserve_order`），`to_value` 出来的键是**按字母序**排的
/// ——`max_tokens < messages < model < stream < stream_options < temperature <
/// thinking < tool_choice < tools`。也就是说"`tools` 在 `messages` 之后"靠的是
/// **字母序的巧合**（`m` 打头、`t` 在后），改字段顺序动不了它。
///
/// 真正会踩的坑是**加一个排在 `messages` 前面的逐轮字段**（比如 `aaa_debug`、
/// `current_time`、`frequency_penalty`）：它会插到消息前面，而**没有任何东西会报错**，
/// 只会看到账单变贵。目前排在 `messages` 前面的只有 `max_tokens`（逐轮不变，
/// 见 `the_wire_body_keeps_messages_before_the_tool_list` 这条门禁）。
#[derive(Debug, Serialize)]
pub(crate) struct ModelConf<'a> {
    pub(crate) model: &'a str,
    pub(crate) messages: &'a [Value],
    pub(crate) stream: bool,
    pub(crate) temperature: f32,
    pub(crate) max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tools: Option<&'a [Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tool_choice: Option<&'a str>,
}

pub(crate) fn build_model_messages(
    messages: &[BotMemory],
    vision_images: &[VisionImage],
) -> Vec<Value> {
    let latest_user = messages
        .iter()
        .rposition(|message| message.role == Roles::User);

    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let role = match message.role {
                Roles::System => "system",
                Roles::User | Roles::Data => "user",
                Roles::Assistant => "assistant",
            };
            let content = if Some(index) == latest_user && !vision_images.is_empty() {
                let mut parts = vec![json!({
                    "type": "text",
                    "text": message.content,
                })];
                parts.extend(vision_images.iter().map(|image| {
                    json!({
                        "type": "image_url",
                        "image_url": {"url": image.url, "detail": "high"},
                    })
                }));
                Value::Array(parts)
            } else {
                Value::String(message.content.clone())
            };
            json!({"role": role, "content": content})
        })
        .collect()
}

/// Apply the provider-native switch for hidden reasoning without involving
/// the visible reply contract. DeepSeek's Chat Completions API calls this
/// `thinking`; its Responses API uses `reasoning.effort`.
pub(crate) fn apply_thinking_mode(request: &mut Value, wire_api: &str, thinking_mode: &str) {
    if thinking_mode != "disabled" {
        return;
    }
    let Value::Object(object) = request else {
        return;
    };
    if wire_api == "responses" {
        object.insert("reasoning".to_string(), json!({"effort": "none"}));
    } else {
        object.insert("thinking".to_string(), json!({"type": "disabled"}));
    }
}

/// 按配置要让上游在流式响应里报用量（`stream_options.include_usage`）。
///
/// 只对 Chat Completions 生效：Responses API 本来就在 `response.completed` 里带用量，
/// 多塞一个字段反而是给不认识的端点添麻烦。
///
/// 这是**唯一**一处会改动出网请求体的读数开关——`stream_options` 是 OpenAI 兼容协议
/// 里的可选字段，个别端点对未知字段是硬拒（400）而不是忽略，所以默认关，由运维确认
/// 端点接受后再打开（配置项 `server_config.stream_include_usage`）。
pub(crate) fn apply_stream_usage_option(request: &mut Value, wire_api: &str, enabled: bool) {
    if !enabled || wire_api == "responses" {
        return;
    }
    let Value::Object(object) = request else {
        return;
    };
    object.insert(
        "stream_options".to_string(),
        json!({ "include_usage": true }),
    );
}
