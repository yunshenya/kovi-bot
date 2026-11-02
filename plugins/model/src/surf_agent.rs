// SPDX-License-Identifier: GPL-3.0-only
//! Surf's model client and OneBot read port.
//!
//! The loop calls `params_model_with_native_tools`, the same tool-calling
//! request the legacy path uses, so the configured model (production:
//! deepseek-flash / deepseek-v4-flash) and the existing OneBot connection stay
//! in place. This module never calls a send action.

use std::sync::Arc;

use kovi::RuntimeBot;
use serde_json::{Map, Value};
use surf::agent::{ChatMessage, Completer, Completion, CompletionRequest, ProviderUsage, ToolCall};
use surf::qq_port::{BoxFuture, QqAnswer, QqPort, QqQuery};

use crate::model::llm_trace::with_purpose;
use crate::model::utils::{
    BotMemory, NativeToolCall, Roles, assistant_tool_calls_wire, is_model_error_response,
    params_model_with_native_tools, tool_result_wire,
};
use crate::vision::VisionImage;

pub(crate) struct GatewayCompleter;

impl GatewayCompleter {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl Completer for GatewayCompleter {
    fn complete<'a>(
        &'a mut self,
        request: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, String>> {
        Box::pin(async move {
            let model = crate::config::get()
                .server_config()
                .model_name()
                .to_string();
            let (mut messages, extra) = split_wire(request);
            let specs = request.tools.clone();
            let images: &[VisionImage] = &[];
            let payload = with_purpose(
                "surf_wake",
                params_model_with_native_tools(
                    &mut messages,
                    &extra,
                    &specs,
                    None,
                    images,
                    None,
                    None,
                ),
            )
            .await;
            if is_model_error_response(&payload.content) {
                return Err(payload.content);
            }
            let usage = payload.usage.map(|usage| ProviderUsage {
                prompt_tokens: usage.prompt_tokens as f64,
                completion_tokens: usage.completion_tokens as f64,
                cached_tokens: usage.cached_tokens.unwrap_or(0) as f64,
            });
            Ok(Completion {
                content: payload.content,
                tool_calls: payload
                    .tool_calls
                    .into_iter()
                    .map(|call| ToolCall {
                        id: call.id,
                        name: call.name,
                        arguments: Value::Object(call.arguments),
                    })
                    .collect(),
                finish_reason: payload.finish_reason,
                usage,
                model,
            })
        })
    }
}

fn split_wire(request: &CompletionRequest) -> (Vec<BotMemory>, Vec<Value>) {
    let mut messages = Vec::new();
    let mut extra = Vec::new();
    let mut seen_user = false;
    for message in &request.messages {
        if !seen_user
            && message.tool_calls.is_empty()
            && matches!(message.role.as_str(), "system" | "user")
        {
            messages.push(BotMemory {
                role: if message.role == "system" {
                    Roles::System
                } else {
                    Roles::User
                },
                content: message.content.clone(),
            });
            if message.role == "user" {
                seen_user = true;
            }
            continue;
        }
        extra.push(wire_message(message));
    }
    (messages, extra)
}

fn wire_message(message: &ChatMessage) -> Value {
    if message.role == "tool" {
        return tool_result_wire(&message.tool_call_id, &message.content);
    }
    if !message.tool_calls.is_empty() {
        let calls: Vec<NativeToolCall> = message
            .tool_calls
            .iter()
            .map(|call| NativeToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: Map::new(),
                raw_arguments: call.arguments.to_string(),
            })
            .collect();
        return assistant_tool_calls_wire(&message.content, &calls);
    }
    serde_json::json!({
        "role": message.role,
        "content": message.content,
    })
}

pub(crate) struct KoviPort {
    pub(crate) bot: Arc<RuntimeBot>,
}

impl QqPort for KoviPort {
    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer> {
        let bot = Arc::clone(&self.bot);
        Box::pin(async move { query_onebot(&bot, query).await })
    }
}

async fn query_onebot(bot: &RuntimeBot, query: QqQuery) -> QqAnswer {
    match query {
        QqQuery::GetMsg { message_id } => {
            let Ok(id) = i32::try_from(message_id) else {
                return QqAnswer::Error("message_id 超出 OneBot 的 i32".into());
            };
            match bot.get_msg(id).await {
                Ok(response) if response.status == "ok" => QqAnswer::Json(response.data),
                Ok(response) => QqAnswer::Error(format!("get_msg status={}", response.status)),
                Err(error) => QqAnswer::Error(format!("get_msg retcode={}", error.retcode)),
            }
        }
        QqQuery::GroupMemberCount { group_id } => match bot.get_group_info(group_id, false).await {
            Ok(response) if response.status == "ok" => {
                let count =
                    surf::qq_port::member_count_of(&surf::js::Val::from_json(&response.data));
                match count {
                    Some(n) => QqAnswer::Count(n as u64),
                    None => QqAnswer::Json(response.data),
                }
            }
            Ok(response) => QqAnswer::Error(format!("get_group_info status={}", response.status)),
            Err(error) => QqAnswer::Error(format!("get_group_info retcode={}", error.retcode)),
        },
        QqQuery::GroupMembers { group_id } => match bot.get_group_member_list(group_id).await {
            Ok(response) if response.status == "ok" => member_ids(&response.data),
            Ok(response) => {
                QqAnswer::Error(format!("get_group_member_list status={}", response.status))
            }
            Err(error) => {
                QqAnswer::Error(format!("get_group_member_list retcode={}", error.retcode))
            }
        },
        QqQuery::GroupList => match bot.get_group_list().await {
            Ok(response) if response.status == "ok" => QqAnswer::Json(response.data),
            Ok(response) => QqAnswer::Error(format!("get_group_list status={}", response.status)),
            Err(error) => QqAnswer::Error(format!("get_group_list retcode={}", error.retcode)),
        },
        QqQuery::LoginInfo => match bot.get_login_info().await {
            Ok(response) if response.status == "ok" => QqAnswer::Json(response.data),
            Ok(response) => QqAnswer::Error(format!("get_login_info status={}", response.status)),
            Err(error) => QqAnswer::Error(format!("get_login_info retcode={}", error.retcode)),
        },
        QqQuery::Forward { id } => {
            let _ = id;
            QqAnswer::Error(
                "get_forward_msg 仍走现有 OneBot 连接，但 RuntimeBot 没有对应方法；P6 再接到同一条 API 通道"
                    .into(),
            )
        }
    }
}

fn member_ids(data: &Value) -> QqAnswer {
    let Some(items) = data.as_array() else {
        return QqAnswer::Json(data.clone());
    };
    let ids = items
        .iter()
        .filter_map(|item| {
            item.get("user_id").and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            })
        })
        .collect();
    QqAnswer::MemberIds(ids)
}
