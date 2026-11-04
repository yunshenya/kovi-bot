// SPDX-License-Identifier: GPL-3.0-only
//! 深记忆蒸馏：把一段聊天窗口交给模型，走原生工具调用取回事实与表达卡。
//!
//! 这一层只负责“调模型 + 解包”；校验、去重、写库都在 `surf::deep_memory`
//! 与 `surf::pg::memory_deep`。模型不返回合法工具调用就放弃这一轮，不做文本
//! 猜测——半解析出来的事实比没有事实更糟。

use kovi::serde_json::{Value, json};
use surf::agent::ProviderUsage;
use surf::deep_memory::{
    DistillOutput, DistillWindow, ValidatedDistill, distill_system_prompt, distill_user_prompt,
    submit_tool_spec, validate,
};
use tracing::warn;

use crate::host::llm::{complete_chat_vision, with_purpose};

const DISTILL_PURPOSE: &str = "surf_memory_distill";
const DISTILL_MAX_TOKENS: u32 = 2048;

/// 一次蒸馏的产物：校验后的事实 + 这次调用自报的用量。
pub(crate) struct DistillExtract {
    pub(crate) validated: ValidatedDistill,
    pub(crate) usage: Option<ProviderUsage>,
    pub(crate) model: String,
}

/// 跑一次蒸馏。返回 `None` 表示模型没有给出可用的工具调用。
pub(crate) async fn extract(window: &DistillWindow) -> Option<DistillExtract> {
    let tool = submit_tool_spec();
    let mut messages = vec![
        json!({"role": "system", "content": distill_system_prompt()}),
        json!({"role": "user", "content": distill_user_prompt(window)}),
    ];
    for attempt in 0..2 {
        let payload = with_purpose(
            DISTILL_PURPOSE,
            complete_chat_vision(
                messages.clone(),
                std::slice::from_ref(&tool),
                Some(DISTILL_MAX_TOKENS),
            ),
        )
        .await;
        if let Some(call) = payload
            .tool_calls
            .iter()
            .find(|call| call.name == "submit_memory" || call.name.ends_with("submit_memory"))
        {
            let value = Value::Object(call.arguments.clone());
            match serde_json::from_value::<DistillOutput>(value) {
                Ok(output) => {
                    let validated = validate(&output, window);
                    if !validated.rejected.is_empty() {
                        warn!(
                            "surf 深记忆蒸馏丢弃 {} 条无效条目（会话 {}）",
                            validated.rejected.len(),
                            window.scope_key
                        );
                    }
                    let usage = payload.usage.map(|usage| ProviderUsage {
                        prompt_tokens: usage.prompt_tokens as f64,
                        completion_tokens: usage.completion_tokens as f64,
                        cached_tokens: usage.cached_tokens.unwrap_or(0) as f64,
                    });
                    return Some(DistillExtract {
                        validated,
                        usage,
                        model: crate::config::get()
                            .server_config()
                            .model_name()
                            .to_string(),
                    });
                }
                Err(error) => {
                    warn!(
                        "surf 深记忆工具参数不是预期结构（第 {} 次）: {error}",
                        attempt + 1
                    );
                }
            }
        } else if !payload.content.trim().is_empty() {
            warn!(
                "surf 深记忆第 {} 次没有调用 submit_memory，改走提醒重试",
                attempt + 1
            );
        }
        messages.push(json!({
            "role": "user",
            "content": "必须调用 submit_memory 工具提交结果；没有新增时 facts 与 styles 传空数组。不要输出自然语言。"
        }));
    }
    warn!(
        "surf 深记忆连续两次没有可用工具调用，跳过本轮（会话 {}）",
        window.scope_key
    );
    None
}
