// SPDX-License-Identifier: GPL-3.0-only
//! surf 与宿主之间唯一的接缝。
//!
//! surf 只允许从这里取宿主的 LLM 客户端、发送通道、视觉类型和黑名单判定。
//! 这条规则的意义是让"删掉 legacy 引擎"变成机械操作：surf 不再直接
//! `use crate::model::…` / `use crate::yunxi::…`，删 `model/` 与 `yunxi/`
//! 时只需要改这一个文件的转发实现，不必再翻遍 surf 的调用点。
//!
//! 现在是转发，不是搬家：等 legacy 删完，这里的每个条目会被真正的实现替换，
//! 转发路径随之消失。

/// 模型调用：报文类型、工具调用封装与 chat-completion 入口。
pub(crate) mod llm {
    pub(crate) use crate::model::llm_trace::with_purpose;
    pub(crate) use crate::model::utils::{
        BotMemory, NativeToolCall, Roles, assistant_tool_calls_wire, is_model_error_response,
        params_model_with_native_tools_chat_vision, tool_result_wire,
    };
}

/// 向 QQ 发送一条消息的通道抽象。
pub(crate) mod transport {
    pub(crate) use crate::model::{MessageDestination, MessageTransport, MessageTransportError};
}

/// 视觉输入（surf 的唤醒报文要带图时会构造它）。
pub(crate) mod vision {
    pub(crate) use crate::vision::VisionImage;
}

/// 黑名单查询。surf 目前只需要这一个判定，不需要整个 CoreBridge。
pub(crate) mod blocklist {
    pub(crate) use crate::yunxi::bridge::CoreBridge;

    /// 这个 QQ 是否被主人拉黑。
    pub(crate) fn is_blocked(bridge: &CoreBridge, user_id: i64) -> bool {
        bridge.is_user_blocked(user_id)
    }
}
