// SPDX-License-Identifier: GPL-3.0-only
//! 视觉输入类型与响应正文提取（surf 的唤醒报文带图时构造它）。

use kovi::serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VisionImage {
    pub(crate) url: String,
}

/// 从一次模型响应里取出正文。
///
/// 兼容三类形状：Responses API 的 `output_text` / `output[].content[].text`，
/// 以及 chat completions 的 `choices[0].message.content`（字符串或多段）。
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
