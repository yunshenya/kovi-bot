// SPDX-License-Identifier: GPL-3.0-only
//! `engine = "surf"` 的入站适配（P2 骨架）。
//!
//! 只把 kovi 的群聊/私聊事件转成 [`surf::runtime::InboundMessage`]，交给
//! [`surf::runtime::SurfRuntime`] 计算准入/唤醒决定并打日志。**不发送、不调
//! LLM、不写库**。`engine = "legacy"`（默认）时这里的代码不会被调用。

use std::sync::{Arc, Mutex, OnceLock};

use kovi::RuntimeBot;
use kovi::log::info;
use surf::js::Val;
use surf::persona::RolePack;
use surf::rng::SplitMix64;
use surf::runtime::{Decision, InboundMessage, Kind, SurfRuntime, describe};

use crate::yunxi::bridge::CoreBridge;

fn runtime() -> &'static Mutex<SurfRuntime> {
    static RT: OnceLock<Mutex<SurfRuntime>> = OnceLock::new();
    RT.get_or_init(|| {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        Mutex::new(SurfRuntime::new(
            &RolePack::yunxi(),
            Box::new(SplitMix64::new(seed)),
        ))
    })
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

fn decide(m: &InboundMessage) -> Decision {
    let d = match runtime().lock() {
        Ok(mut rt) => rt.on_message(m, now_ms()),
        Err(poisoned) => poisoned.into_inner().on_message(m, now_ms()),
    };
    info!("{}", describe(&m.key(), &d));
    d
}

fn segments(original: &serde_json::Value) -> Val {
    Val::from_json(original.get("message").unwrap_or(&serde_json::Value::Null))
}

/// 群聊事件入口（仅日志）。引用目标是否为自己需要回查消息，P4 接入前恒为 false。
pub(crate) fn on_group_message(
    bot: &Arc<RuntimeBot>,
    bridge: &Arc<CoreBridge>,
    event: &kovi::event::GroupMsgEvent,
) -> Decision {
    let display_name = event
        .sender
        .card
        .clone()
        .filter(|c| !c.is_empty())
        .or_else(|| event.sender.nickname.clone())
        .unwrap_or_else(|| event.user_id.to_string());
    decide(&InboundMessage {
        kind: Kind::Group,
        conversation_id: event.group_id,
        user_id: event.user_id,
        self_id: event.self_id,
        display_name,
        plain: event.borrow_text().unwrap_or_default().to_string(),
        segments: segments(&event.original_json),
        is_owner: crate::model::utils::is_bot_admin(bot, event.user_id),
        quote_target_is_self: false,
        sender_blocked: bridge.is_user_blocked(event.user_id),
    })
}

/// 私聊事件入口（仅日志）。
pub(crate) fn on_private_message(
    bot: &Arc<RuntimeBot>,
    bridge: &Arc<CoreBridge>,
    event: &kovi::event::PrivateMsgEvent,
) -> Decision {
    decide(&InboundMessage {
        kind: Kind::Private,
        conversation_id: event.user_id,
        user_id: event.user_id,
        self_id: event.self_id,
        display_name: event
            .sender
            .nickname
            .clone()
            .unwrap_or_else(|| event.user_id.to_string()),
        plain: event.borrow_text().unwrap_or_default().to_string(),
        segments: segments(&event.original_json),
        is_owner: crate::model::utils::is_bot_admin(bot, event.user_id),
        quote_target_is_self: false,
        sender_blocked: bridge.is_user_blocked(event.user_id),
    })
}
