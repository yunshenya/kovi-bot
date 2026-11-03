// SPDX-License-Identifier: GPL-3.0-only
//! 一次模型调用的结果与失败信封。
//!
//! `ModelPayload` / `ModelUsage` / `ModelCallFailure` 只描述"这次调用得到了什么、
//! 失败属于哪一类"，不参与任何回合决策；`model_error` 把失败渲染成上游认识的
//! 失败信封。它们与 `provider_health` 一起构成 LLM 通路里可搬的部分。

use kovi::serde_json::Value;
use tracing::error;

use crate::host::llm::wire::{BotMemory, MODEL_FAILURE_RESPONSE_PREFIX, NativeToolCall, Roles};

pub(crate) struct ModelPayload {
    /// 助手正文（工具轮次通常为空串）。
    pub(crate) content: String,
    /// 模型发起的原生工具调用（按 API 顺序）。
    pub(crate) tool_calls: Vec<NativeToolCall>,
    /// 流式结束原因（finish_reason）。
    pub(crate) finish_reason: Option<String>,
    /// provider 自报的用量。缺席是常态而非异常：本地模型、测试替身、以及没开
    /// `stream_options.include_usage` 的流式调用都不会给——所以它只用来**加读数**，
    /// 任何判定都不许依赖它（估算口径 `metrics::approx_tokens` 仍是兜底）。
    pub(crate) usage: Option<ModelUsage>,
}

/// 一次调用的 provider 自报用量（OpenAI 兼容的 `usage` 对象）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModelUsage {
    /// 输入 token（`usage.prompt_tokens`）。
    pub(crate) prompt_tokens: u64,
    /// 输出 token（`usage.completion_tokens`）。
    pub(crate) completion_tokens: u64,
    /// 命中前缀缓存的输入 token；provider 不报就是 `None`（而不是 0——
    /// "没报"和"报了 0"在排查缓存为什么没生效时是两件事）。
    pub(crate) cached_tokens: Option<u64>,
}

/// 解析 OpenAI 兼容响应里的 `usage`。
///
/// 缓存字段有两种叫法，都要认：DeepSeek 的 `prompt_cache_hit_tokens`，
/// 以及 OpenAI 的 `prompt_tokens_details.cached_tokens`。
/// 两个 token 计数都缺席时返回 `None`——宁可回落估算，也不要记一笔假装精确的 0。
pub(crate) fn extract_usage(value: &Value) -> Option<ModelUsage> {
    let usage = value.get("usage")?;
    let prompt = usage.get("prompt_tokens").and_then(Value::as_u64);
    let completion = usage.get("completion_tokens").and_then(Value::as_u64);
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    let cached = usage
        .get("prompt_cache_hit_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        });
    Some(ModelUsage {
        prompt_tokens: prompt.unwrap_or(0),
        completion_tokens: completion.unwrap_or(0),
        cached_tokens: cached,
    })
}

impl ModelPayload {
    /// 上游失败时的统一结构化错误载荷，内容沿用现有 model-error 标记，
    /// 调用方按现有 `is_model_error_response` 规则识别为静默/可重试失败。
    pub(crate) fn failure(error: &str) -> Self {
        Self {
            content: model_error(error).content,
            tool_calls: Vec::new(),
            finish_reason: None,
            usage: None,
        }
    }

    /// 把正文转换为历史文本消息（工具调用被剥离后仍可作为 assistant 正文）。
    pub(crate) fn as_bot_memory(&self) -> BotMemory {
        BotMemory {
            role: Roles::Assistant,
            content: self.content.clone(),
        }
    }
}

/// 网关一次调用失败的两种形态。
///
/// **为什么非分不可**：`[ERROR]` 那行是构造错误载荷时顺手打出来的
/// （[`model_error`]），而"上游明确拒绝"这件事**已经由供应商层统一报过**
/// ——[`super::provider_health`] 进入不可用时报一次、之后按窗口汇总。若每个调用点
/// 再各打一行，那条结论就被重新淹掉：2026-09-23 起那三天 1,219 行 `[ERROR]`，
/// 大头正是"同一句话被每个调用点各说一遍"。
///
/// 所以终态、可重试、传输错误与"被熔断挡下"在这里被区分开，打不打日志由
/// [`Self::into_model_error`] 一处决定，调用方不再各自判断。
pub(crate) struct ModelCallFailure {
    message: String,
    /// `true` = 供应商层已经报过，调用方只该构造载荷，不该再打日志。
    already_reported: bool,
}

impl ModelCallFailure {
    /// 供应商层还没报过的失败（传输错误、可重试耗尽、解析失败）：照常打 `[ERROR]`。
    pub(crate) fn reported(message: String) -> Self {
        Self {
            message,
            already_reported: false,
        }
    }

    /// 供应商层已经报过的失败（终态拒绝 / 熔断挡下）：只构造载荷。
    pub(crate) fn already_reported(message: String) -> Self {
        Self {
            message,
            already_reported: true,
        }
    }

    /// 失败原文。调用方若需要判断内容，用这一处而不是自己去拼。
    ///
    /// 只给用例：生产侧不解析这段文本（那正是「结构化失败」要避免的事），
    /// 而用例需要断言文案里带没带状态码、有没有写清「未发出」。
    #[cfg(test)]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    /// 变成回复链路认得的错误信封（`[[MODEL_FAILURE]]…`），并决定打不打那行 `[ERROR]`。
    /// 供应商层是否已经就这次失败报过结论。
    ///
    /// 调用方据此决定要不要再打一行 `[ERROR]`——同一个失败被每个调用点各说一遍，
    /// 会把供应商层那条真正有用的结论淹掉。
    #[cfg(test)]
    pub(crate) fn was_already_reported(&self) -> bool {
        self.already_reported
    }

    pub(crate) fn into_model_error(self) -> BotMemory {
        if self.already_reported {
            model_error_content(&self.message)
        } else {
            model_error(&self.message)
        }
    }

    /// 变成原生工具那条路认得的载荷。
    pub(crate) fn into_payload(self) -> ModelPayload {
        ModelPayload {
            content: self.into_model_error().content,
            tool_calls: Vec::new(),
            finish_reason: None,
            usage: None,
        }
    }
}

pub(crate) fn model_error(error: &str) -> BotMemory {
    error!("{}", error);
    model_error_content(error)
}

/// 错误信封本身，**不打日志**。
///
/// 与 [`model_error`] 分开是因为"载荷"与"上报"是两件事：同一个失败可能已经被上游
/// 那一层报过（见 [`ModelCallFailure`]），再报一遍就是把它自己淹掉。
fn model_error_content(error: &str) -> BotMemory {
    BotMemory {
        role: Roles::Assistant,
        // This value is an internal transport status. It is deliberately not
        // phrased as user-facing assistant prose; callers must handle it as a
        // silent/retryable failure before constructing a visible plan.
        content: format!("{MODEL_FAILURE_RESPONSE_PREFIX}{}", error),
    }
}
