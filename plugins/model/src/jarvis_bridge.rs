// SPDX-License-Identifier: GPL-3.0-only
//! QQ (OneBot / Kovi) → `yunxi-jarvis` 统一大脑桥接层（方案 A）。
//!
//! 职责单一：把 `kovi-bot` 变成纯收发躯壳，所有群聊/私聊消息原样转发到本机或远端的
//! `yunxi-jarvis`（`/api/jarvis/adapters/onebot/webhook`），统一复用：
//! - Layer 0 反射硬规则 + Layer 1 INTACT-JEPA / 30人线程拆分 / 第三人称过滤 / 碎句等待
//! - Layer 2 零提示词工程深思 + 统一长期海马体记忆
//!
//! 环境变量：
//! - `YUNXI_QQ_BRAIN`：默认 `jarvis`（检测到可用 token 即启用）；显式设为 `surf` 可回退旧 Surf 引擎。
//! - `YUNXI_JARVIS_URL`：默认 `http://127.0.0.1:7098`。
//! - `YUNXI_JARVIS_TOKEN` / `YUNXI_JARVIS_TOKEN_FILE`：Bearer 鉴权令牌（默认自动探测 `runtime/jarvis/jarvis.token`）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use kovi::RuntimeBot;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

const DEFAULT_JARVIS_URL: &str = "http://127.0.0.1:7098";
const ONEBOT_HELPER_TIMEOUT: Duration = Duration::from_secs(2);
const JARVIS_HTTP_TIMEOUT: Duration = Duration::from_secs(45);
const GROUP_META_TTL: Duration = Duration::from_secs(600);

#[derive(Clone, Debug)]
struct BridgeConfig {
    url: String,
    token: String,
}

#[derive(Clone, Debug)]
struct CachedGroupMeta {
    name: Option<String>,
    member_count: u32,
    fetched_at: Instant,
}

static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static GROUP_META_CACHE: OnceLock<Mutex<HashMap<i64, CachedGroupMeta>>> = OnceLock::new();

fn http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(JARVIS_HTTP_TIMEOUT)
            .build()
            .expect("build reqwest client for jarvis bridge")
    })
}

fn group_cache() -> &'static Mutex<HashMap<i64, CachedGroupMeta>> {
    GROUP_META_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 判定是否启用 `yunxi-jarvis` 统一大脑模式。
pub(crate) fn is_enabled() -> bool {
    resolve_config().is_some()
}

/// 启动日志用的可读模式说明（不含密钥）。
pub(crate) fn status_summary() -> String {
    match resolve_config() {
        Some(cfg) => format!("yunxi-jarvis 统一大脑桥接 ({})", cfg.url),
        None => "legacy surf 引擎（未启用 jarvis 桥接）".into(),
    }
}

fn resolve_config() -> Option<BridgeConfig> {
    let mode = std::env::var("YUNXI_QQ_BRAIN").ok();
    let url = std::env::var("YUNXI_JARVIS_URL").ok();
    let token_env = std::env::var("YUNXI_JARVIS_TOKEN").ok();
    let token_file = std::env::var("YUNXI_JARVIS_TOKEN_FILE").ok();
    resolve_config_from(
        mode.as_deref(),
        url.as_deref(),
        token_env.as_deref(),
        token_file.as_deref(),
    )
}

fn resolve_config_from(
    mode: Option<&str>,
    url: Option<&str>,
    token_env: Option<&str>,
    token_file: Option<&str>,
) -> Option<BridgeConfig> {
    if let Some(m) = mode {
        let m = m.trim();
        if m.eq_ignore_ascii_case("surf")
            || m.eq_ignore_ascii_case("legacy")
            || m.eq_ignore_ascii_case("off")
            || m == "0"
        {
            return None;
        }
    }

    let token = token_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| read_token_file(token_file))?;

    let base = url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_JARVIS_URL)
        .trim_end_matches('/')
        .to_string();

    Some(BridgeConfig { url: base, token })
}

fn read_token_file(explicit: Option<&str>) -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(PathBuf::from("runtime/jarvis/jarvis.token"));
    candidates.push(PathBuf::from("../runtime/jarvis/jarvis.token"));
    candidates.push(PathBuf::from(
        "/home/ubuntu/kovi-bot/runtime/jarvis/jarvis.token",
    ));
    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct JarvisWebhookReply {
    #[serde(default)]
    stayed_silent: bool,
    #[serde(default)]
    reply: Option<String>,
    #[serde(default)]
    reaction: Option<String>,
    #[serde(default)]
    brain_decision: Option<Value>,
}

/// 从 Kovi `Message` 中提取 OneBot v11 段数组、是否显式 `@self` 与首个引用消息 ID。
fn extract_message_meta(message: &kovi::Message, self_id: i64) -> (Vec<Value>, bool, Option<i32>) {
    let self_str = self_id.to_string();
    let mut segments = Vec::new();
    let mut at_self = false;
    let mut reply_msg_id = None;

    for seg in message.iter() {
        let kind = seg.type_.as_str();
        if kind == "at" {
            let qq = seg
                .data
                .get("qq")
                .and_then(|v| {
                    v.as_str()
                        .map(ToString::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            if qq == self_str {
                at_self = true;
            }
        } else if kind == "reply" && reply_msg_id.is_none() {
            reply_msg_id = seg.data.get("id").and_then(|v| {
                v.as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i32>().ok()))
            });
        }
        segments.push(json!({
            "type": kind,
            "data": seg.data,
        }));
    }

    (segments, at_self, reply_msg_id)
}

async fn resolve_quoted_self(bot: &RuntimeBot, reply_msg_id: Option<i32>, self_id: i64) -> bool {
    let Some(msg_id) = reply_msg_id else {
        return false;
    };
    match kovi::tokio::time::timeout(ONEBOT_HELPER_TIMEOUT, bot.get_msg(msg_id)).await {
        Ok(Ok(resp)) if resp.status == "ok" => {
            let sender_id = resp
                .data
                .pointer("/sender/user_id")
                .or_else(|| resp.data.get("user_id"))
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                });
            sender_id == Some(self_id)
        }
        _ => false,
    }
}

async fn resolve_group_meta(bot: &RuntimeBot, group_id: i64) -> (Option<String>, u32) {
    if let Ok(cache) = group_cache().lock()
        && let Some(entry) = cache.get(&group_id)
        && entry.fetched_at.elapsed() < GROUP_META_TTL
    {
        return (entry.name.clone(), entry.member_count);
    }

    let fetched = match kovi::tokio::time::timeout(
        ONEBOT_HELPER_TIMEOUT,
        bot.get_group_info(group_id, false),
    )
    .await
    {
        Ok(Ok(info)) if info.status == "ok" => {
            let name = info
                .data
                .get("group_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let mc = info
                .data
                .get("member_count")
                .and_then(Value::as_u64)
                .unwrap_or(30) as u32;
            (name, mc.max(3))
        }
        _ => (None, 30),
    };

    if let Ok(mut cache) = group_cache().lock() {
        cache.insert(
            group_id,
            CachedGroupMeta {
                name: fetched.0.clone(),
                member_count: fetched.1,
                fetched_at: Instant::now(),
            },
        );
    }
    fetched
}

/// 将 `yunxi-jarvis` Layer 1 轻量表情标签映射为 QQ OneBot `set_msg_emoji_like` 的 Unicode 表情 ID。
pub(crate) fn reaction_to_qq_emoji_id(reaction: &str) -> &'static str {
    let r = reaction.trim();
    if r.contains('👏') || r.contains("鼓掌") {
        "128079" // 👏
    } else if r.contains('🎉') || r.contains("庆祝") {
        "127881" // 🎉
    } else if r.contains('👌') || r.contains("点头") {
        "128076" // 👌
    } else if r.contains('❤') || r.contains('♥') || r.contains("心") {
        "10084" // ❤️
    } else if r.contains('😂') || r.contains("笑") {
        "128514" // 😂
    } else {
        "128077" // 👍
    }
}

/// 群聊入站：纯收发转发到 `yunxi-jarvis` 统一大脑，按大脑裁决决定闭嘴、贴表情或自然发言。
pub(crate) async fn on_group_message(bot: &Arc<RuntimeBot>, event: &kovi::event::GroupMsgEvent) {
    let Some(cfg) = resolve_config() else {
        return;
    };
    let display_name = event
        .sender
        .card
        .as_deref()
        .and_then(crate::qq_render::usable_member_name)
        .or_else(|| {
            event
                .sender
                .nickname
                .as_deref()
                .and_then(crate::qq_render::usable_member_name)
        })
        .unwrap_or_else(|| event.user_id.to_string());

    let plain = event.borrow_text().unwrap_or_default().trim().to_string();
    let (segments, at_self, reply_msg_id) = extract_message_meta(&event.message, event.self_id);
    if plain.is_empty() && segments.is_empty() {
        return;
    }

    let quoted_self = resolve_quoted_self(bot, reply_msg_id, event.self_id).await;
    let (group_name, member_count) = resolve_group_meta(bot, event.group_id).await;
    let is_owner = crate::model::utils::is_bot_admin(bot, event.user_id);

    let payload = json!({
        "message_type": "group",
        "self_id": event.self_id,
        "group_id": event.group_id,
        "group_name": group_name,
        "member_count": member_count,
        "user_id": event.user_id,
        "sender_name": display_name,
        "is_owner": is_owner,
        "plain": plain,
        "message": segments,
        "mentioned_self": at_self,
        "quoted_self": quoted_self,
    });

    match forward_to_jarvis(&cfg, &payload).await {
        Ok(decision) => {
            if let Some(react) = decision
                .reaction
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let emoji_id = reaction_to_qq_emoji_id(react);
                let _ = kovi::tokio::time::timeout(
                    ONEBOT_HELPER_TIMEOUT,
                    crate::surf_agent::raw_api(
                        bot,
                        "set_msg_emoji_like",
                        json!({
                            "message_id": event.message_id,
                            "emoji_id": emoji_id,
                        }),
                    ),
                )
                .await;
                info!(
                    "[jarvis-bridge] QQ群={} 轻贴表情 reaction={} (emoji_id={})",
                    event.group_id, react, emoji_id
                );
            }
            if let Some(reply) = decision
                .reply
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Err(err) = crate::surf_agent::raw_api(
                    bot,
                    "send_group_msg",
                    json!({
                        "group_id": event.group_id,
                        "message": [{ "type": "text", "data": { "text": reply } }],
                    }),
                )
                .await
                {
                    warn!(
                        "[jarvis-bridge] QQ群={} 发送回复失败: {}",
                        event.group_id, err
                    );
                }
            } else if decision.stayed_silent {
                let label = decision
                    .brain_decision
                    .as_ref()
                    .and_then(|v| v.get("decision"))
                    .and_then(Value::as_str)
                    .unwrap_or("安静闭嘴");
                info!("[jarvis-bridge] QQ群={} 保持静默（{}）", event.group_id, label);
            }
        }
        Err(err) => {
            warn!(
                "[jarvis-bridge] QQ群={} 转发 yunxi-jarvis 失败: {}",
                event.group_id, err
            );
        }
    }
}

/// 私聊入站：纯收发转发到 `yunxi-jarvis` 统一大脑，保持与 Web / 多平台一致的记忆与语气。
pub(crate) async fn on_private_message(bot: &Arc<RuntimeBot>, event: &kovi::event::PrivateMsgEvent) {
    let Some(cfg) = resolve_config() else {
        return;
    };
    let display_name = event
        .sender
        .nickname
        .as_deref()
        .and_then(crate::qq_render::usable_member_name)
        .unwrap_or_else(|| event.user_id.to_string());

    let plain = event.borrow_text().unwrap_or_default().trim().to_string();
    let (segments, at_self, reply_msg_id) = extract_message_meta(&event.message, event.self_id);
    if plain.is_empty() && segments.is_empty() {
        return;
    }

    let quoted_self = resolve_quoted_self(bot, reply_msg_id, event.self_id).await;
    let is_owner = crate::model::utils::is_bot_admin(bot, event.user_id);

    let payload = json!({
        "message_type": "private",
        "self_id": event.self_id,
        "user_id": event.user_id,
        "sender_name": display_name,
        "is_owner": is_owner,
        "plain": plain,
        "message": segments,
        "mentioned_self": at_self,
        "quoted_self": quoted_self,
    });

    match forward_to_jarvis(&cfg, &payload).await {
        Ok(decision) => {
            if let Some(reply) = decision
                .reply
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Err(err) = crate::surf_agent::raw_api(
                    bot,
                    "send_private_msg",
                    json!({
                        "user_id": event.user_id,
                        "message": [{ "type": "text", "data": { "text": reply } }],
                    }),
                )
                .await
                {
                    warn!(
                        "[jarvis-bridge] QQ私聊={} 发送回复失败: {}",
                        event.user_id, err
                    );
                }
            } else if decision.stayed_silent {
                info!("[jarvis-bridge] QQ私聊={} 碎句等待/静默", event.user_id);
            }
        }
        Err(err) => {
            warn!(
                "[jarvis-bridge] QQ私聊={} 转发 yunxi-jarvis 失败: {}",
                event.user_id, err
            );
        }
    }
}

async fn forward_to_jarvis(
    cfg: &BridgeConfig,
    payload: &Value,
) -> Result<JarvisWebhookReply, String> {
    let endpoint = format!("{}/api/jarvis/adapters/onebot/webhook", cfg.url);
    let resp = http_client()
        .post(&endpoint)
        .bearer_auth(&cfg.token)
        .json(payload)
        .send()
        .await
        .map_err(|e| format!("HTTP 请求失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("HTTP {status}: {}", body.chars().take(160).collect::<String>()));
    }
    resp.json::<JarvisWebhookReply>()
        .await
        .map_err(|e| format!("响应 JSON 解析失败: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_bridge_mode_and_explicit_surf_opt_out() {
        let enabled = resolve_config_from(None, Some("http://127.0.0.1:7098/"), Some("tok123"), None)
            .expect("default mode with token enables jarvis bridge");
        assert_eq!(enabled.url, "http://127.0.0.1:7098");
        assert_eq!(enabled.token, "tok123");

        assert!(resolve_config_from(Some("surf"), None, Some("tok123"), None).is_none());
        assert!(resolve_config_from(Some("legacy"), None, Some("tok123"), None).is_none());
        assert!(resolve_config_from(Some("off"), None, Some("tok123"), None).is_none());
    }

    #[test]
    fn maps_layer1_reactions_to_qq_unicode_emoji_ids() {
        assert_eq!(reaction_to_qq_emoji_id("👏 开心鼓掌"), "128079");
        assert_eq!(reaction_to_qq_emoji_id("🎉"), "127881");
        assert_eq!(reaction_to_qq_emoji_id("👌 轻点头"), "128076");
        assert_eq!(reaction_to_qq_emoji_id("其他"), "128077");
    }
}
