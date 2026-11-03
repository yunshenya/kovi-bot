// SPDX-License-Identifier: GPL-3.0-only
//! 模型调用面：线路协议类型 + chat-completion 入口。
//!
//! `wire` 已经是真正搬过来的实现（不依赖回合状态机）。剩下的
//! `with_purpose` 与 `params_model_with_native_tools_chat_vision` 仍在
//! `model::utils` 里，因为它们还牵着请求构造、流式解析与用量记账；等那部分
//! 一起搬过来，这里就没有转发了。

pub(crate) mod health;

use std::future::Future;
use std::pin::Pin;

/// 流式生成期间向调用方回报可见输出的口子。
///
/// transport 只关心"这段正文可以报出去了"，不关心调用方拿它做什么（legacy 是
/// 边说边投递的思考播报，surf 目前不播报）。用 trait 而不是具体类型，是为了让
/// `host::llm` 不再依赖 `model::thinking`。
pub(crate) type ProgressFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

pub(crate) trait ProgressSink: Send + Sync {
    /// 报告一段已经可以发送的可见正文。
    fn note_visible_output<'a>(&'a self, visible: &'a str) -> ProgressFuture<'a>;
}

pub(crate) mod gateway;
pub(crate) mod output;
pub(crate) mod payload;
pub(crate) mod queue;
pub(crate) mod request;
pub(crate) mod trace;
pub(crate) mod transport;
pub(crate) mod wire;

pub(crate) use wire::{
    BotMemory, NativeToolCall, Roles, assistant_tool_calls_wire, is_model_error_response,
    tool_result_wire,
};

pub(crate) use gateway::params_model_with_native_tools_chat_vision;
pub(crate) use trace::with_purpose;
