// SPDX-License-Identifier: GPL-3.0-only
//! 模型调用面：线路协议类型 + chat-completion 入口。
//!
//! `gateway` 负责请求入口，`transport` 负责收发、流式解析与用量提取，
//! `trace` 负责调用目的和用量归属。

pub(crate) mod health;

pub(crate) mod failover;
pub(crate) mod gateway;
pub(crate) mod output;
pub(crate) mod payload;
pub(crate) mod queue;
pub(crate) mod request;
pub(crate) mod trace;
pub(crate) mod transport;
pub(crate) mod wire;

pub(crate) use wire::{
    NativeToolCall, assistant_tool_calls_wire, is_model_error_response, tool_result_wire,
};

pub(crate) use gateway::{complete_chat_strict, complete_chat_vision};
pub(crate) use payload::ModelPayload;
pub(crate) use trace::with_purpose;
