// SPDX-License-Identifier: GPL-3.0-only
//! 多平台无 QQ 统一群适配网关（Discord / 飞书 / 钉钉 / 企业微信 / Minecraft 公屏）
//! + 内置「30 人高频大群乱聊模拟器」，用于实地验证芸汐的读空气、闭嘴克制与自然插话能力。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use yunxi_contracts::identity::PlatformKind;

/// 归一化后的跨平台群聊/公屏入站消息。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedInbound {
    pub platform_tag: String,
    pub platform_kind: PlatformKind,
    pub room_id: String,
    pub room_title: String,
    pub is_group: bool,
    pub member_count: u32,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_role: String, // owner | familiar | peer | stranger
    pub text: String,
    pub mentioned_self: bool,
    pub quoted_self: bool,
    pub mc_danger: Option<(u8, u8, bool)>,
}

/// 将 Discord / 飞书 / 钉钉 / 企业微信 / Minecraft 的原始 JSON 载荷归一化为统一入站事件。
pub fn parse_platform_webhook(
    platform: &str,
    payload: &Value,
) -> Result<NormalizedInbound, String> {
    match platform.to_lowercase().as_str() {
        "discord" => parse_discord(payload),
        "feishu" | "lark" => parse_feishu(payload),
        "dingtalk" => parse_dingtalk(payload),
        "wecom" | "wxwork" => parse_wecom(payload),
        "minecraft" | "mc" => parse_minecraft(payload),
        other => Err(format!(
            "不支持的适配器平台 `{other}`（支持: discord, feishu, dingtalk, wecom, minecraft）"
        )),
    }
}

fn parse_discord(v: &Value) -> Result<NormalizedInbound, String> {
    let channel_id = v
        .get("channel_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("discord payload 缺少 channel_id")?;
    let text = v
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("discord payload content 为空".into());
    }
    let sender_id = v
        .pointer("/author/id")
        .and_then(Value::as_str)
        .unwrap_or("discord-user")
        .to_string();
    let sender_name = v
        .pointer("/author/username")
        .and_then(Value::as_str)
        .unwrap_or(&sender_id)
        .to_string();
    let mentioned_self = v
        .get("mentioned_self")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| text.contains("@芸汐") || text.contains("芸汐"));
    let member_count = v.get("member_count").and_then(Value::as_u64).unwrap_or(28) as u32;
    let is_group = v
        .get("guild_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        || member_count > 2;
    Ok(NormalizedInbound {
        platform_tag: "discord".into(),
        platform_kind: PlatformKind::Workshop,
        room_id: format!("discord:{channel_id}"),
        room_title: format!("Discord #{channel_id}"),
        is_group,
        member_count,
        sender_id: format!("discord:{sender_id}"),
        sender_name,
        sender_role: v
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("peer")
            .to_string(),
        text,
        mentioned_self,
        quoted_self: v
            .get("quoted_self")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        mc_danger: None,
    })
}

fn parse_feishu(v: &Value) -> Result<NormalizedInbound, String> {
    let chat_id = v
        .pointer("/event/message/chat_id")
        .or_else(|| v.get("chat_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("feishu payload 缺少 chat_id")?;
    let raw_content = v
        .pointer("/event/message/content")
        .or_else(|| v.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    // 飞书文本消息 content 常为 JSON 字符串 `{"text":"..."}`，兼容纯字符串。
    let text = serde_json::from_str::<Value>(raw_content)
        .ok()
        .and_then(|inner| {
            inner
                .get("text")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| raw_content.to_string())
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("feishu payload 文本为空".into());
    }
    let sender_id = v
        .pointer("/event/sender/sender_id/open_id")
        .or_else(|| v.get("sender_id"))
        .and_then(Value::as_str)
        .unwrap_or("feishu-user")
        .to_string();
    let sender_name = v
        .get("sender_name")
        .and_then(Value::as_str)
        .unwrap_or(&sender_id)
        .to_string();
    let mentioned_self = v
        .get("mentioned_self")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| text.contains("@芸汐") || text.contains("芸汐"));
    Ok(NormalizedInbound {
        platform_tag: "feishu".into(),
        platform_kind: PlatformKind::Workshop,
        room_id: format!("feishu:{chat_id}"),
        room_title: format!("飞书群 {chat_id}"),
        is_group: v
            .pointer("/event/message/chat_type")
            .and_then(Value::as_str)
            .is_none_or(|t| t != "p2p"),
        member_count: v.get("member_count").and_then(Value::as_u64).unwrap_or(20) as u32,
        sender_id: format!("feishu:{sender_id}"),
        sender_name,
        sender_role: v
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("peer")
            .to_string(),
        text,
        mentioned_self,
        quoted_self: false,
        mc_danger: None,
    })
}

fn parse_dingtalk(v: &Value) -> Result<NormalizedInbound, String> {
    let conv_id = v
        .get("conversationId")
        .or_else(|| v.get("chat_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("dingtalk payload 缺少 conversationId")?;
    let text = v
        .pointer("/text/content")
        .or_else(|| v.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("dingtalk payload 文本为空".into());
    }
    let sender_id = v
        .get("senderStaffId")
        .or_else(|| v.get("senderId"))
        .and_then(Value::as_str)
        .unwrap_or("ding-user")
        .to_string();
    let sender_name = v
        .get("senderNick")
        .and_then(Value::as_str)
        .unwrap_or(&sender_id)
        .to_string();
    let mentioned_self = v
        .get("isInAtList")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| text.contains("@芸汐") || text.contains("芸汐"));
    Ok(NormalizedInbound {
        platform_tag: "dingtalk".into(),
        platform_kind: PlatformKind::Workshop,
        room_id: format!("dingtalk:{conv_id}"),
        room_title: format!("钉钉群 {conv_id}"),
        is_group: v
            .get("conversationType")
            .and_then(Value::as_str)
            .is_none_or(|t| t != "1"),
        member_count: v.get("member_count").and_then(Value::as_u64).unwrap_or(24) as u32,
        sender_id: format!("dingtalk:{sender_id}"),
        sender_name,
        sender_role: v
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("peer")
            .to_string(),
        text,
        mentioned_self,
        quoted_self: false,
        mc_danger: None,
    })
}

fn parse_wecom(v: &Value) -> Result<NormalizedInbound, String> {
    let chat_id = v
        .get("chat_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("wecom payload 缺少 chat_id")?;
    let text = v
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("wecom payload content 为空".into());
    }
    let sender_id = v
        .get("from_user")
        .and_then(Value::as_str)
        .unwrap_or("wecom-user")
        .to_string();
    let sender_name = v
        .get("sender_name")
        .and_then(Value::as_str)
        .unwrap_or(&sender_id)
        .to_string();
    Ok(NormalizedInbound {
        platform_tag: "wecom".into(),
        platform_kind: PlatformKind::Workshop,
        room_id: format!("wecom:{chat_id}"),
        room_title: format!("企微群 {chat_id}"),
        is_group: true,
        member_count: v.get("member_count").and_then(Value::as_u64).unwrap_or(16) as u32,
        sender_id: format!("wecom:{sender_id}"),
        sender_name,
        sender_role: v
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("peer")
            .to_string(),
        mentioned_self: text.contains("@芸汐") || text.contains("芸汐"),
        quoted_self: false,
        text,
        mc_danger: None,
    })
}

fn parse_minecraft(v: &Value) -> Result<NormalizedInbound, String> {
    let server_id = v
        .get("server_id")
        .and_then(Value::as_str)
        .unwrap_or("survival");
    let text = v
        .get("text")
        .or_else(|| v.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("minecraft payload 缺少 text/summary".into());
    }
    let player = v
        .get("player")
        .and_then(Value::as_str)
        .unwrap_or("mc-server")
        .to_string();
    let mc_danger = v.get("danger").and_then(Value::as_bool).map(|danger| {
        let hp = v.get("hp").and_then(Value::as_u64).unwrap_or(20) as u8;
        let food = v.get("food").and_then(Value::as_u64).unwrap_or(20) as u8;
        (hp, food, danger)
    });
    Ok(NormalizedInbound {
        platform_tag: "minecraft".into(),
        platform_kind: PlatformKind::Minecraft,
        room_id: format!("mc:{server_id}"),
        room_title: format!("MC 公屏 ({server_id})"),
        is_group: true,
        member_count: v
            .get("online_players")
            .and_then(Value::as_u64)
            .unwrap_or(12) as u32,
        sender_id: format!("mc:{player}"),
        sender_name: player,
        sender_role: v
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("familiar")
            .to_string(),
        mentioned_self: text.contains("@芸汐") || text.contains("芸汐"),
        quoted_self: false,
        text,
        mc_danger,
    })
}

/// 30 人高频大群模拟剧本中的单幕发言。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CrowdSimBeat {
    pub scene_label: String,
    pub sender_name: String,
    pub role: String,
    pub text: String,
    pub mentioned_self: bool,
    /// 该幕之后推进的模拟毫秒数（让连续环立即评估当前未读窗口）。
    pub settle_after_ms: i64,
}

/// 生成一套覆盖 6 种经典大群真实空气场景的 30 人乱聊压测流。
pub fn thirty_person_crowd_script() -> Vec<CrowdSimBeat> {
    vec![
        // 幕 1：双线并发 + 老陈已抢答小王的提问 → 芸汐应识别“已被抢答”，安静闭嘴不复读
        CrowdSimBeat {
            scene_label: "双线穿插·问题已被群友抢答".into(),
            sender_name: "小李".into(),
            role: "familiar".into(),
            text: "中午外卖点烤肉拌饭还是螺蛳粉？".into(),
            mentioned_self: false,
            settle_after_ms: 0,
        },
        CrowdSimBeat {
            scene_label: "双线穿插·问题已被群友抢答".into(),
            sender_name: "小王".into(),
            role: "familiar".into(),
            text: "请问成都这边买 Rust 书或者 cargo deny 报错怎么排查？".into(),
            mentioned_self: false,
            settle_after_ms: 0,
        },
        CrowdSimBeat {
            scene_label: "双线穿插·问题已被群友抢答".into(),
            sender_name: "阿强".into(),
            role: "familiar".into(),
            text: "烤肉拌饭吧，螺蛳粉办公室味道太大了".into(),
            mentioned_self: false,
            settle_after_ms: 0,
        },
        CrowdSimBeat {
            scene_label: "双线穿插·问题已被群友抢答".into(),
            sender_name: "老陈".into(),
            role: "peer".into(),
            text: "直接跑 cargo deny check bans 看具体哪条依赖冲突就行".into(),
            mentioned_self: false,
            settle_after_ms: 15_000,
        },
        // 幕 2：两位熟人互喷 4 轮 → 识别双人互聊，不插嘴打断
        CrowdSimBeat {
            scene_label: "双人热聊互喷".into(),
            sender_name: "阿强".into(),
            role: "familiar".into(),
            text: "你昨晚在成都网吧排位连跪五把是不是又选亚索了".into(),
            mentioned_self: false,
            settle_after_ms: 0,
        },
        CrowdSimBeat {
            scene_label: "双人热聊互喷".into(),
            sender_name: "小李".into(),
            role: "familiar".into(),
            text: "滚蛋，昨晚打野全在逛街我亚索尽力了".into(),
            mentioned_self: false,
            settle_after_ms: 0,
        },
        CrowdSimBeat {
            scene_label: "双人热聊互喷".into(),
            sender_name: "阿强".into(),
            role: "familiar".into(),
            text: "我看了战绩你亚索 0-8 还好意思怪打野".into(),
            mentioned_self: false,
            settle_after_ms: 0,
        },
        CrowdSimBeat {
            scene_label: "双人热聊互喷".into(),
            sender_name: "小李".into(),
            role: "familiar".into(),
            text: "那把对面三人越塔抓我亚索我能咋办？".into(),
            mentioned_self: false,
            settle_after_ms: 15_000,
        },
        // 幕 3：路人高频刷水群词 → 0 LLM token 安静围观
        CrowdSimBeat {
            scene_label: "水群刷屏".into(),
            sender_name: "路人甲".into(),
            role: "stranger".into(),
            text: "哈哈哈哈".into(),
            mentioned_self: false,
            settle_after_ms: 0,
        },
        CrowdSimBeat {
            scene_label: "水群刷屏".into(),
            sender_name: "路人乙".into(),
            role: "stranger".into(),
            text: "确实+1".into(),
            mentioned_self: false,
            settle_after_ms: 15_000,
        },
        // 幕 4：熟人顺话头抛出成都火锅话题（无人抢答）→ 自然短句接一句
        CrowdSimBeat {
            scene_label: "顺话头自然插句".into(),
            sender_name: "小王".into(),
            role: "familiar".into(),
            text: "周末去成都新都玩，晚上哪家火锅比较地道呀？".into(),
            mentioned_self: false,
            settle_after_ms: 15_000,
        },
        // 幕 5：明确 @芸汐 直呼 → Layer 0 反射稳答
        CrowdSimBeat {
            scene_label: "被直呼点名".into(),
            sender_name: "主人".into(),
            role: "owner".into(),
            text: "@芸汐 刚才群里吵翻天了你咋这么淡定".into(),
            mentioned_self: true,
            settle_after_ms: 1_000,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_discord_feishu_dingtalk_and_minecraft_webhooks() {
        let d = parse_platform_webhook(
            "discord",
            &json!({
                "guild_id": "g1",
                "channel_id": "general",
                "author": { "id": "u1", "username": "阿宁" },
                "content": "@芸汐 今晚打MC吗"
            }),
        )
        .unwrap();
        assert_eq!(d.room_id, "discord:general");
        assert!(d.mentioned_self);

        let f = parse_platform_webhook(
            "feishu",
            &json!({
                "event": {
                    "message": { "chat_id": "oc_123", "chat_type": "group", "content": "{\"text\":\"大家中午吃啥\"}" },
                    "sender": { "sender_id": { "open_id": "ou_9" } }
                }
            }),
        )
        .unwrap();
        assert_eq!(f.text, "大家中午吃啥");
        assert!(f.is_group);

        let dt = parse_platform_webhook(
            "dingtalk",
            &json!({
                "conversationId": "cid_7",
                "senderStaffId": "s1",
                "senderNick": "老王",
                "text": { "content": "服务看起来挺稳的" },
                "isInAtList": false
            }),
        )
        .unwrap();
        assert_eq!(dt.room_id, "dingtalk:cid_7");
        assert!(!dt.mentioned_self);

        let mc = parse_platform_webhook(
            "minecraft",
            &json!({
                "server_id": "s1",
                "player": "Steve",
                "text": "矿洞刷出苦力怕了！",
                "hp": 6,
                "food": 14,
                "danger": true
            }),
        )
        .unwrap();
        assert_eq!(mc.platform_kind, PlatformKind::Minecraft);
        assert_eq!(mc.mc_danger, Some((6, 14, true)));
    }
}
