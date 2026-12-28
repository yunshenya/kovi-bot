// SPDX-License-Identifier: GPL-3.0-only
//! QQ (OneBot / Kovi) ↔ `yunxi-jarvis` 全双工异步桥接层。
//!
//! 彻底告别「一问一答」同步模式：
//! - **上行（异步入队）**：收到 QQ 群聊/私聊消息后以 `settle: false` 毫秒级投递给
//!   `yunxi-jarvis` 连续环，由大脑在真实时间轴上自动攒窗合并连发碎句、等待未说完语句；
//! - 下行只消费持久发件箱，SSE 唤醒、轮询补漏，平台回执与动作 ID 绑定。
//!   大脑何时决定开口、分条短气泡、轻贴表情，或定时提醒到期/宿主机异常主动汇报，均由下行
//!   分发器异步推回对应 QQ 群或主人私聊。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use kovi::RuntimeBot;
mod delivery;
pub(crate) use delivery::spawn_dispatcher;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;

const DEFAULT_JARVIS_URL: &str = "http://127.0.0.1:7098";
const ONEBOT_HELPER_TIMEOUT: Duration = Duration::from_secs(2);
const JARVIS_INGEST_TIMEOUT: Duration = Duration::from_secs(10);
const GROUP_META_TTL: Duration = Duration::from_secs(600);
const CONSOLE_SPACE_ID: &str = "space:jarvis:console";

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
static SSE_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static GROUP_META_CACHE: OnceLock<Mutex<HashMap<i64, CachedGroupMeta>>> = OnceLock::new();
type Lane = tokio::sync::Mutex<()>;
type Lanes = HashMap<(i64, bool, i64), std::sync::Weak<Lane>>;
static INBOUND: OnceLock<Mutex<Lanes>> = OnceLock::new();

fn http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(JARVIS_INGEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build reqwest client for jarvis ingest")
    })
}

fn sse_client() -> &'static reqwest::Client {
    SSE_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build reqwest client for jarvis sse")
    })
}

fn group_cache() -> &'static Mutex<HashMap<i64, CachedGroupMeta>> {
    GROUP_META_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

// 在解析引用、群信息或媒体前先进入同房 FIFO。其他群和私聊都可并发。
async fn enter_room(account: i64, group: bool, id: i64) -> tokio::sync::OwnedMutexGuard<()> {
    let lane = {
        let mut lanes = INBOUND
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        lanes.retain(|_, v| v.strong_count() > 0);
        let entry = lanes.entry((account, group, id)).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let lane = Arc::new(Lane::new(()));
            *entry = Arc::downgrade(&lane);
            lane
        })
    };
    lane.lock_owned().await
}

/// 启动日志用的可读桥接目标说明（不含密钥）。
pub(crate) fn status_summary() -> String {
    match resolve_config() {
        Some(cfg) => format!("yunxi-jarvis 全双工异步桥接 ({})", cfg.url),
        None => "未发现 jarvis.token（等待配置 YUNXI_JARVIS_TOKEN 或 runtime/jarvis/jarvis.token）"
            .into(),
    }
}

fn resolve_config() -> Option<BridgeConfig> {
    let url = std::env::var("YUNXI_JARVIS_URL").ok();
    let token_env = std::env::var("YUNXI_JARVIS_TOKEN")
        .or_else(|_| std::env::var("JARVIS_TOKEN"))
        .ok();
    let token_file = std::env::var("YUNXI_JARVIS_TOKEN_FILE").ok();
    resolve_config_from(url.as_deref(), token_env.as_deref(), token_file.as_deref())
}

fn resolve_config_from(
    url: Option<&str>,
    token_env: Option<&str>,
    token_file: Option<&str>,
) -> Option<BridgeConfig> {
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

    let parsed = reqwest::Url::parse(&base).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(BridgeConfig { url: base, token })
}

fn read_token_file(explicit: Option<&str>) -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        candidates.push(PathBuf::from(p));
    }
    if candidates.is_empty() {
        candidates.push(PathBuf::from("../shared/runtime/jarvis/jarvis.token"));
        candidates.push(PathBuf::from("runtime/jarvis/jarvis.token"));
        candidates.push(PathBuf::from("../runtime/jarvis/jarvis.token"));
        candidates.push(PathBuf::from(
            "/home/ubuntu/kovi-bot/shared/runtime/jarvis/jarvis.token",
        ));
    }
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

/// 过滤 QQ 损坏群名片（控制字符或 JSON 碎片），保留人类可读昵称。
pub(crate) fn usable_member_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{2066}'..='\u{2069}' | '\u{202A}'..='\u{202E}')
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed.starts_with('{') || trimmed.chars().count() > 36 {
        return None;
    }
    Some(trimmed.to_string())
}

fn is_bot_admin(bot: &RuntimeBot, user_id: i64) -> bool {
    if bot.get_main_admin().ok() == Some(user_id) {
        return true;
    }
    bot.get_deputy_admins()
        .ok()
        .is_some_and(|admins| admins.contains(&user_id))
}

// NapCat 也会给非好友的普通私信标记 friend。只信当前账号的好友列表，
// 查询失败时不把陌生人的消息交给大脑，管理员的原有私聊通道不依赖这次查询。
async fn is_qq_friend(bot: &RuntimeBot, user_id: i64) -> bool {
    let response = kovi::tokio::time::timeout(ONEBOT_HELPER_TIMEOUT, bot.get_friend_list()).await;
    if let Ok(Ok(reply)) = response
        && reply.status.eq_ignore_ascii_case("ok")
        && reply.retcode == 0
        && let Some(friends) = reply.data.as_array()
    {
        return friends.iter().any(|friend| {
            let id = &friend["user_id"];
            id.as_i64().or_else(|| id.as_str()?.parse().ok()) == Some(user_id)
        });
    }
    warn!("[jarvis-bridge] 无法核实 QQ 好友关系，跳过本条私聊");
    false
}

/// Kovi 的 borrow_text 已合并所有 text 段。与 parse_onebot 对齐，只有图片可以没有正文。
/// 纯图保留空串和原始段，交给大脑处理图片。不要用含链接的 raw_message 补正文。
fn inbound_plain<'a>(text: Option<&'a str>, message: &kovi::Message) -> Option<&'a str> {
    let plain = text.unwrap_or_default().trim();
    (!plain.is_empty() || message.iter().any(|seg| seg.type_ == "image")).then_some(plain)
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
        Ok(Ok(resp)) if resp.status.eq_ignore_ascii_case("ok") && resp.retcode == 0 => {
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
        Ok(Ok(info)) if info.status.eq_ignore_ascii_case("ok") && info.retcode == 0 => {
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

/// 群聊上行：以 `settle: false` 异步投递至 `yunxi-jarvis` 真实时钟连续环，不阻塞等回复。
pub(crate) async fn on_group_message(bot: &Arc<RuntimeBot>, event: &kovi::event::GroupMsgEvent) {
    // Kovi 按 group_id 分流，NapCat 的群临时私信也带群号。不能把私信送入群上下文。
    if event.post_type != kovi::event::PostType::Message
        || event.message_type != "group"
        || event.user_id == event.self_id
    {
        return;
    }
    let Some(plain) = inbound_plain(event.borrow_text(), &event.message) else {
        return;
    };
    let _lane = enter_room(event.self_id, true, event.group_id).await;
    let Some(cfg) = resolve_config() else {
        warn!("[jarvis-bridge] 未找到 jarvis.token，跳过群消息");
        return;
    };
    let display_name = event
        .sender
        .card
        .as_deref()
        .and_then(usable_member_name)
        .or_else(|| {
            event
                .sender
                .nickname
                .as_deref()
                .and_then(usable_member_name)
        })
        .unwrap_or_else(|| event.user_id.to_string());

    let (segments, at_self, reply_msg_id) = extract_message_meta(&event.message, event.self_id);
    let quoted_self = resolve_quoted_self(bot, reply_msg_id, event.self_id).await;
    let (group_name, member_count) = resolve_group_meta(bot, event.group_id).await;
    let is_owner = is_bot_admin(bot, event.user_id);

    let payload = json!({
        "message_type": "group",
        "self_id": event.self_id,
        "message_id": event.message_id,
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
        "settle": false,
    });

    if let Err(err) = enqueue_to_jarvis(&cfg, &payload).await {
        warn!(
            "[jarvis-bridge] QQ群={} 异步入队 yunxi-jarvis 失败: {}",
            event.group_id, err
        );
    }
}

/// 私聊上行：以 `settle: false` 异步投递至 `yunxi-jarvis` 真实时钟连续环（支持连发合并与碎句等待）。
pub(crate) async fn on_private_message(
    bot: &Arc<RuntimeBot>,
    event: &kovi::event::PrivateMsgEvent,
) {
    if event.post_type != kovi::event::PostType::Message
        || event.message_type != "private"
        || event.sub_type != "friend"
        || event.user_id == event.self_id
    {
        return;
    }
    let Some(plain) = inbound_plain(event.borrow_text(), &event.message) else {
        return;
    };
    let _lane = enter_room(event.self_id, false, event.user_id).await;
    let Some(cfg) = resolve_config() else {
        warn!("[jarvis-bridge] 未找到 jarvis.token，跳过私聊消息");
        return;
    };
    let display_name = event
        .sender
        .nickname
        .as_deref()
        .and_then(usable_member_name)
        .unwrap_or_else(|| event.user_id.to_string());

    let is_owner = is_bot_admin(bot, event.user_id);
    if !is_owner && !is_qq_friend(bot, event.user_id).await {
        return;
    }
    let (segments, at_self, reply_msg_id) = extract_message_meta(&event.message, event.self_id);
    let quoted_self = resolve_quoted_self(bot, reply_msg_id, event.self_id).await;

    let payload = json!({
        "message_type": "private",
        "self_id": event.self_id,
        "message_id": event.message_id,
        "user_id": event.user_id,
        "sender_name": display_name,
        "is_owner": is_owner,
        "plain": plain,
        "message": segments,
        "mentioned_self": at_self,
        "quoted_self": quoted_self,
        "settle": false,
    });

    if let Err(err) = enqueue_to_jarvis(&cfg, &payload).await {
        warn!(
            "[jarvis-bridge] QQ私聊={} 异步入队 yunxi-jarvis 失败: {}",
            event.user_id, err
        );
    }
}

// 撤回与原图共用同房 FIFO。通知不能变成聊天输入，也不向大脑转发原始通知里的其他字段。
pub(crate) async fn on_private_recall(event: &kovi::NoticeEvent) {
    if event.notice_type != "friend_recall" {
        return;
    }
    let Some(user) = event.original_json["user_id"].as_i64().filter(|n| *n > 0) else {
        return;
    };
    let Some(message) = event.original_json["message_id"].as_i64() else {
        return;
    };
    let _lane = enter_room(event.self_id, false, user).await;
    let Some(cfg) = resolve_config() else {
        warn!("[jarvis-bridge] 未配置鉴权，无法转交私聊撤回");
        return;
    };
    let payload = json!({
        "post_type":"notice", "notice_type":"friend_recall",
        "self_id":event.self_id, "user_id":user, "message_id":message
    });
    if let Err(err) = enqueue_to_jarvis(&cfg, &payload).await {
        warn!("[jarvis-bridge] 转交私聊撤回失败: {err}");
    }
}

async fn enqueue_to_jarvis(cfg: &BridgeConfig, payload: &Value) -> Result<(), String> {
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
        return Err(format!(
            "HTTP {status}: {}",
            body.chars().take(160).collect::<String>()
        ));
    }
    Ok(())
}

// ============================================================================
// 下行 SSE 实时分发器：异步接收回复、分条短气泡、贴表情与主动提醒/告警
// ============================================================================

#[derive(Debug, Deserialize)]
struct JarvisSseEvent {
    kind: String,
    room_id: String,
    #[serde(default)]
    signal_kind: String,
    #[serde(default)]
    text: String,
}

#[derive(Debug, PartialEq, Eq)]
enum OutboundAction {
    GroupText {
        group_id: i64,
        text: String,
    },
    PrivateText {
        user_id: i64,
        text: String,
    },
    OwnerProactive {
        text: String,
    },
    GroupEmoji {
        group_id: i64,
        emoji_id: &'static str,
    },
    Ignore,
}

fn classify_outbound_event(ev: &JarvisSseEvent) -> OutboundAction {
    let text = ev.text.trim();
    match ev.kind.as_str() {
        "reply" => {
            if ev.room_id == CONSOLE_SPACE_ID && ev.signal_kind == "reminder" && !text.is_empty() {
                return OutboundAction::OwnerProactive {
                    text: ev.text.clone(),
                };
            }
            let text = crate::qq_text::render(text);
            if text.is_empty() {
                return OutboundAction::Ignore;
            }
            if let Some(gid) = ev
                .room_id
                .strip_prefix("qq:group:")
                .and_then(|s| s.parse::<i64>().ok())
            {
                OutboundAction::GroupText {
                    group_id: gid,
                    text,
                }
            } else if let Some(uid) = ev
                .room_id
                .strip_prefix("qq:private:")
                .and_then(|s| s.parse::<i64>().ok())
            {
                OutboundAction::PrivateText { user_id: uid, text }
            } else if ev.room_id == CONSOLE_SPACE_ID && ev.signal_kind == "proactive" {
                OutboundAction::OwnerProactive { text }
            } else {
                OutboundAction::Ignore
            }
        }
        "react" => {
            if let Some(user_id) = ev
                .room_id
                .strip_prefix("qq:private:")
                .and_then(|v| v.parse().ok())
            {
                let code = reaction_to_qq_emoji_id(&ev.signal_kind);
                let text = code
                    .parse()
                    .ok()
                    .and_then(char::from_u32)
                    .unwrap_or('👍')
                    .to_string();
                return OutboundAction::PrivateText { user_id, text };
            }
            if let Some(gid) = ev
                .room_id
                .strip_prefix("qq:group:")
                .and_then(|s| s.parse::<i64>().ok())
            {
                let cue = if ev.signal_kind.trim().is_empty() {
                    text
                } else {
                    ev.signal_kind.trim()
                };
                OutboundAction::GroupEmoji {
                    group_id: gid,
                    emoji_id: reaction_to_qq_emoji_id(cue),
                }
            } else {
                OutboundAction::Ignore
            }
        }
        _ => OutboundAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbound_plain_requires_text_or_an_image() {
        let metadata = kovi::Message::from_value(json!([
            {"type": "reply", "data": {"id": "17"}},
            {"type": "at", "data": {"qq": "905"}},
            {"type": "face", "data": {"id": "14"}},
            {"type": "json", "data": {"data": "card"}},
        ]))
        .unwrap();
        assert_eq!(inbound_plain(None, &kovi::Message::new()), None);
        assert_eq!(inbound_plain(None, &metadata), None);
        assert_eq!(inbound_plain(Some(" \n　"), &metadata), None);
        assert_eq!(inbound_plain(Some("  哈哈😊 "), &metadata), Some("哈哈😊"));

        let photo = kovi::Message::from_value(json!([
            {"type": "face", "data": {"id": "14"}},
            {"type": "image", "data": {"file": "example.jpg"}},
        ]))
        .unwrap();
        assert_eq!(inbound_plain(None, &photo), Some(""));
        assert_eq!(inbound_plain(Some(" 看这个 "), &photo), Some("看这个"));
    }

    #[test]
    fn resolves_bridge_config_and_cleans_member_names() {
        let cfg = resolve_config_from(Some("http://127.0.0.1:7098/"), Some("tok123"), None)
            .expect("token enables bridge");
        assert_eq!(cfg.url, "http://127.0.0.1:7098");
        assert_eq!(cfg.token, "tok123");

        assert_eq!(usable_member_name(" 老王 "), Some("老王".into()));
        assert_eq!(usable_member_name("{\"msg\":\"broken"), None);
        assert_eq!(usable_member_name("   "), None);
    }

    #[test]
    fn maps_layer1_reactions_to_qq_unicode_emoji_ids() {
        assert_eq!(reaction_to_qq_emoji_id("👏 开心鼓掌"), "128079");
        assert_eq!(reaction_to_qq_emoji_id("🎉"), "127881");
        assert_eq!(reaction_to_qq_emoji_id("👌 轻点头"), "128076");
        assert_eq!(reaction_to_qq_emoji_id("其他"), "128077");
    }

    #[test]
    fn qq_outbound_renders_markdown_in_each_bubble() {
        let reply = |room: &str, signal: &str, text: &str| {
            classify_outbound_event(&JarvisSseEvent {
                kind: "reply".into(),
                room_id: room.into(),
                signal_kind: signal.into(),
                text: text.into(),
            })
        };
        assert_eq!(
            reply("qq:private:42", "bubble", "1. **红色圆形**"),
            OutboundAction::PrivateText {
                user_id: 42,
                text: "红色圆形".into(),
            }
        );
        assert_eq!(
            reply("qq:private:42", "bubble", "3. **绿色三角形**\n挺简单的～"),
            OutboundAction::PrivateText {
                user_id: 42,
                text: "绿色三角形\n挺简单的～".into(),
            }
        );
        assert_eq!(
            reply(
                "qq:group:43",
                "",
                "## 状态 ##\n- *正常*\n- [文档](https://example.com/a_(b))"
            ),
            OutboundAction::GroupText {
                group_id: 43,
                text: "状态\n正常\n文档（https://example.com/a_(b)）".into(),
            }
        );
        assert_eq!(
            reply(
                CONSOLE_SPACE_ID,
                "proactive",
                "已运行：`systemctl status a_b`\n```text\n  2 ** 3 = 8\n```"
            ),
            OutboundAction::OwnerProactive {
                text: "已运行：systemctl status a_b\n  2 ** 3 = 8".into(),
            }
        );
        assert_eq!(
            reply("qq:private:42", "bubble", "***"),
            OutboundAction::Ignore
        );
        assert_eq!(
            reply("qq:private:42", "", "访问 #话题，foo_bar，2 * 3，10.5 元"),
            OutboundAction::PrivateText {
                user_id: 42,
                text: "访问 #话题，foo_bar，2 * 3，10.5 元".into(),
            }
        );
    }

    #[test]
    fn classifies_sse_outbound_events_for_qq_groups_dms_reactions_and_proactive_alerts() {
        assert_eq!(
            classify_outbound_event(&JarvisSseEvent {
                kind: "reply".into(),
                room_id: "qq:group:751966140".into(),
                signal_kind: "bubble".into(),
                text: "刚帮你看了一眼，挺稳的".into(),
            }),
            OutboundAction::GroupText {
                group_id: 751966140,
                text: "刚帮你看了一眼，挺稳的".into(),
            }
        );
        assert_eq!(
            classify_outbound_event(&JarvisSseEvent {
                kind: "reply".into(),
                room_id: "qq:private:123456".into(),
                signal_kind: String::new(),
                text: "在呢".into(),
            }),
            OutboundAction::PrivateText {
                user_id: 123456,
                text: "在呢".into(),
            }
        );
        assert_eq!(
            classify_outbound_event(&JarvisSseEvent {
                kind: "reply".into(),
                room_id: CONSOLE_SPACE_ID.into(),
                signal_kind: "proactive".into(),
                text: "提醒到点啦：十分钟后看末班车".into(),
            }),
            OutboundAction::OwnerProactive {
                text: "提醒到点啦：十分钟后看末班车".into(),
            }
        );
        assert_eq!(
            classify_outbound_event(&JarvisSseEvent {
                kind: "react".into(),
                room_id: "qq:group:751966140".into(),
                signal_kind: "👏 开心鼓掌".into(),
                text: "[轻点表情 👏 开心鼓掌]".into(),
            }),
            OutboundAction::GroupEmoji {
                group_id: 751966140,
                emoji_id: "128079",
            }
        );
        assert_eq!(
            classify_outbound_event(&JarvisSseEvent {
                kind: "reply".into(),
                room_id: "room:crowd-lobby".into(),
                signal_kind: String::new(),
                text: "web only".into(),
            }),
            OutboundAction::Ignore
        );
    }
}
