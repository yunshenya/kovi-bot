// SPDX-License-Identifier: GPL-3.0-only
//! `engine = "surf"` inbound path (P4).
//!
//! Group and private messages are decided by the surfcore reserved2 gates,
//! persisted in the `surf_*` Postgres tables, and — when a wake is due —
//! turned into the assembled wake prompt. Nothing is sent and the model is
//! not called (`engine = "legacy"` never enters this module).

use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::Duration;

use kovi::RuntimeBot;
use kovi::log::{info, warn};
use surf::inbound::describe_report;
use surf::js::Val;
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::rng::SplitMix64;
use surf::runtime::{Decision, InboundMessage, Kind, SurfRuntime, describe};

use crate::yunxi::bridge::CoreBridge;

fn fallback_runtime() -> &'static StdMutex<SurfRuntime> {
    static RT: OnceLock<StdMutex<SurfRuntime>> = OnceLock::new();
    RT.get_or_init(|| {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        StdMutex::new(SurfRuntime::new(
            &RolePack::yunxi(),
            Box::new(SplitMix64::new(seed)),
        ))
    })
}

fn session_slot() -> &'static kovi::tokio::sync::Mutex<Option<Session>> {
    static SLOT: OnceLock<kovi::tokio::sync::Mutex<Option<Session>>> = OnceLock::new();
    SLOT.get_or_init(|| kovi::tokio::sync::Mutex::new(None))
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

fn segments(original: &serde_json::Value) -> Val {
    Val::from_json(original.get("message").unwrap_or(&serde_json::Value::Null))
}

fn quote_targets_self(segments: &Val, self_id: i64) -> bool {
    let sid = self_id.to_string();
    segments.as_array().is_some_and(|segs| {
        segs.iter().any(|seg| {
            seg.get("type").as_str() == Some("reply")
                && (seg.get("data").get("user_id").to_js_string() == sid
                    || seg.get("data").get("qq").to_js_string() == sid)
        })
    })
}

fn fallback_decide(m: &InboundMessage) {
    let d = match fallback_runtime().lock() {
        Ok(mut rt) => rt.on_message(m, now_ms()),
        Err(poisoned) => poisoned.into_inner().on_message(m, now_ms()),
    };
    info!("{}", describe(&m.key(), &d));
}

async fn dispatch(bot: &std::sync::Arc<RuntimeBot>, msg: &InboundMessage) {
    let Some(pool) = crate::yunxi::database::pool() else {
        warn!("surf: DATABASE_URL 未就绪，本条只在内存里做决定");
        fallback_decide(msg);
        return;
    };
    let mut slot = session_slot().lock().await;
    if slot.is_none() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        match Session::open(pool, RolePack::yunxi(), Box::new(SplitMix64::new(seed))).await {
            Ok(session) => *slot = Some(session),
            Err(error) => {
                warn!("surf: 打开 Postgres 会话失败，本条只在内存里做决定: {error}");
                fallback_decide(msg);
                return;
            }
        }
    }
    let session = slot.as_mut().expect("session");
    session.host.cfg.self_user_id = msg.self_id.to_string();
    session.host.cfg.self_display_name = RolePack::yunxi().name;
    if let Ok(owner) = bot.get_main_admin() {
        let owner = owner.to_string();
        if session.host.cfg.owner_qq.is_empty() {
            session.host.cfg.owner_qq = owner.clone();
        }
        if session
            .host
            .cfg
            .admin
            .get("qq")
            .to_string_or_empty()
            .is_empty()
        {
            session.host.cfg.admin = Val::obj().with("qq", owner).with("gentle", true);
        }
    }
    let now = now_ms();
    let report = match session.handle(msg, now).await {
        Ok(report) => report,
        Err(error) => {
            warn!("surf: 写入失败，本条改走内存决定: {error}");
            fallback_decide(msg);
            return;
        }
    };
    info!("{}", describe_report(&report));
    if let Decision::Wake { .. } = &report.decision
        && let Some(prompt) = &report.prompt
    {
        info!(
            "[surf] {} prompt persisted ({} chars)",
            report.key,
            prompt.chars().count()
        );
    }
    let Some(wait) = report.batch_wait_ms else {
        return;
    };
    let wait_ms = wait.max(0.0) as u64;
    drop(slot);
    kovi::tokio::spawn(async move {
        kovi::tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            return;
        };
        match session.pump(now_ms()).await {
            Ok(reports) => {
                for report in reports {
                    info!("{}", describe_report(&report));
                    if let Some(prompt) = &report.prompt {
                        info!(
                            "[surf] {} wake prompt ready ({} chars), not sent",
                            report.key,
                            prompt.chars().count()
                        );
                    }
                }
            }
            Err(error) => warn!("surf: 批窗口收尾失败: {error}"),
        }
    });
}

/// 群聊事件。引用段里如果带了自己的 QQ 号就当成在叫自己；只有 message id、
/// 需要再向 OneBot 拉原文的情况留到 P5（这里保持 false）。
pub(crate) async fn on_group_message(
    bot: &std::sync::Arc<RuntimeBot>,
    bridge: &std::sync::Arc<CoreBridge>,
    event: &kovi::event::GroupMsgEvent,
) {
    let segs = segments(&event.original_json);
    let display_name = event
        .sender
        .card
        .clone()
        .filter(|c| !c.is_empty())
        .or_else(|| event.sender.nickname.clone())
        .unwrap_or_else(|| event.user_id.to_string());
    let msg = InboundMessage {
        kind: Kind::Group,
        conversation_id: event.group_id,
        user_id: event.user_id,
        self_id: event.self_id,
        display_name,
        plain: event.borrow_text().unwrap_or_default().to_string(),
        segments: segs.clone(),
        is_owner: crate::model::utils::is_bot_admin(bot, event.user_id),
        quote_target_is_self: quote_targets_self(&segs, event.self_id),
        sender_blocked: bridge.is_user_blocked(event.user_id),
    };
    dispatch(bot, &msg).await;
}

/// 私聊事件。
pub(crate) async fn on_private_message(
    bot: &std::sync::Arc<RuntimeBot>,
    bridge: &std::sync::Arc<CoreBridge>,
    event: &kovi::event::PrivateMsgEvent,
) {
    let segs = segments(&event.original_json);
    let msg = InboundMessage {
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
        segments: segs.clone(),
        is_owner: crate::model::utils::is_bot_admin(bot, event.user_id),
        quote_target_is_self: quote_targets_self(&segs, event.self_id),
        sender_blocked: bridge.is_user_blocked(event.user_id),
    };
    dispatch(bot, &msg).await;
}
