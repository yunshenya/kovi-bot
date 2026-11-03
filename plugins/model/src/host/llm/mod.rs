// SPDX-License-Identifier: GPL-3.0-only
//! 模型调用面：线路协议类型 + chat-completion 入口。
//!
//! `wire` 已经是真正搬过来的实现（不依赖回合状态机）。剩下的
//! `with_purpose` 与 `params_model_with_native_tools_chat_vision` 仍在
//! `model::utils` 里，因为它们还牵着请求构造、流式解析与用量记账；等那部分
//! 一起搬过来，这里就没有转发了。

pub(crate) mod health;
pub(crate) mod payload;
pub(crate) mod request;
pub(crate) mod trace;
pub(crate) mod transport;
pub(crate) mod wire;

pub(crate) use wire::{
    BotMemory, NativeToolCall, Roles, assistant_tool_calls_wire, is_model_error_response,
    tool_result_wire,
};

pub(crate) use crate::model::utils::params_model_with_native_tools_chat_vision;
pub(crate) use trace::with_purpose;
