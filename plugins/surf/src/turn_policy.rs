// SPDX-License-Identifier: GPL-3.0-only
//! 权限和发言依据来自宿主传入的回合来源与刚展示的消息。提示、记忆和工具参数不能授权。
use crate::{
    blog, chat_turns::WakeChat, inbound::Host, js::Val, mc, pacing, plan, tools::TurnMode,
};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Speech {
    Direct,
    #[default]
    Aside,
    EmptyCheck,
}

impl Speech {
    pub(crate) fn from_chat(host: &Host, key: &str, chat: &WakeChat) -> Self {
        let Some(st) = host.conversations.get(key) else {
            return Self::Aside;
        };
        let reason = st
            .get("lastWakeReason")
            .as_str()
            .unwrap_or("")
            .split(':')
            .next();
        if !chat.has_current() {
            return if reason == Some("replyCheck") {
                Self::EmptyCheck
            } else {
                Self::Aside
            };
        }
        let direct = st
            .get("unread")
            .as_array()
            .unwrap_or_default()
            .iter()
            .rev()
            .take(chat.unread_shown)
            .any(|msg| {
                !msg.get("history").is_true()
                    && !msg.get("isSelf").is_true()
                    && (key.starts_with("private:")
                        || pacing::stored_addresses(
                            msg,
                            &host.matcher,
                            &host.cfg.self_user_id,
                            &host.pack.name,
                        ))
            });
        if direct { Self::Direct } else { Self::Aside }
    }
}

/// 只把本轮最新的主人私聊指令当成一次授权。未指定平台时不猜测。
pub(crate) fn publication(host: &Host, key: &str) -> Option<&'static str> {
    if !host.owner_private(key) {
        return None;
    }
    let msg = host
        .conversations
        .get(key)?
        .get("unread")
        .as_array()?
        .last()?;
    if msg.get("history").is_true()
        || msg.get("isSelf").is_true()
        || !msg.get("isOwner").is_true()
        || msg.get("userId").to_string_or_empty() != host.cfg.owner_qq.trim()
    {
        return None;
    }
    let mut line = msg.get("plain").as_str()?.trim();
    for prefix in ["芸汐", "请", "帮我", "给我", "现在"] {
        if let Some(rest) = line.strip_prefix(prefix) {
            line = rest.trim_start_matches([' ', '，', ',']);
        }
    }
    if [
        "不要", "先别", "别发", "别删", "不发", "不删", "取消", "暂缓", "等我", "草稿", "？", "?",
    ]
    .iter()
    .any(|w| line.contains(w))
    {
        return None;
    }
    if (line.starts_with("去") || line.starts_with("在") || line.starts_with("往"))
        && ["群发", "群里发", "群说", "群里说"]
            .iter()
            .any(|v| line.contains(v))
    {
        return Some(crate::allowlist::RELAY_TOOL);
    }
    for (name, commands) in [
        (
            blog::QZONE_POST_TOOL,
            &[
                "发空间",
                "发到空间",
                "发到QQ空间",
                "发QQ空间",
                "发条空间说说",
                "发条说说",
                "发一条说说",
                "发布空间说说",
            ][..],
        ),
        (
            blog::POST_MOMENT_TOOL,
            &[
                "发博客",
                "发到博客",
                "发布博客动态",
                "发条博客说说",
                "发布到博客",
            ],
        ),
        (
            blog::QZONE_DELETE_TOOL,
            &[
                "删除空间说说",
                "删掉空间说说",
                "删掉这条说说",
                "删除这条说说",
            ],
        ),
    ] {
        // 只接受独立指令及带分隔符的正文，防止把“发空间是什么意思”误判成授权。
        if commands.iter().any(|c| {
            line.strip_prefix(c).is_some_and(|rest| {
                rest.is_empty()
                    || rest
                        .starts_with(['：', ':', ' ', '，', ',', '。', '！', '!', '「', '“', '\n'])
            })
        }) {
            return Some(name);
        }
    }
    None
}

#[derive(Clone, Copy)]
pub(crate) enum Access<'a> {
    Chat,
    Background,
    Game { owner: bool },
    Checkin,
    Activity(&'a Val),
    Delegated,
    Expired,
}

impl<'a> Access<'a> {
    pub(crate) fn of(host: &'a Host, mode: TurnMode) -> Self {
        match mode {
            TurnMode::Chat | TurnMode::Tick | TurnMode::Call => Self::Chat,
            TurnMode::Background => Self::Background,
            TurnMode::Game { owner } => Self::Game { owner },
            TurnMode::Plan(run) => {
                match host.plans.iter().find(|row| plan::run_id(row) == Some(run)) {
                    None => Self::Expired,
                    Some(row) if plan::status_of(row) != plan::STATUS_RUNNING => Self::Expired,
                    Some(row) if plan::is_checkin(row) => Self::Checkin,
                    Some(row) if plan::is_autonomous(row) => Self::Activity(row),
                    Some(_) => Self::Delegated,
                }
            }
        }
    }

    pub(crate) fn autonomous(self) -> bool {
        matches!(self, Self::Checkin | Self::Activity(_) | Self::Background)
    }

    /// 同一份判定既过滤工具清单，也在 dispatch 真正执行前重查。
    pub(crate) fn allows(self, name: &str) -> bool {
        match self {
            Self::Expired => false,
            Self::Chat => true,
            Self::Delegated => {
                !blog::is_authoring_tool(name) && name != crate::allowlist::RELAY_TOOL
            }
            Self::Game { owner } => {
                matches!(name, mc::MC_STATUS_TOOL | mc::MC_CHAT_TOOL)
                    || (owner && crate::tools::tick_allows(name))
            }
            Self::Checkin => name == plan::PLAN_TOOL,
            Self::Activity(row) => {
                let payload = row.get("payload");
                name == plan::PLAN_TOOL
                    || (!payload.has("activityAt")
                        && (name == mc::MC_STATUS_TOOL
                            || (plan::ACTIVITY_TOOLS.contains(&name)
                                && payload.get("activityTool").as_str() == Some(name))))
            }
            Self::Background => {
                matches!(
                    name,
                    plan::PLAN_TOOL
                        | mc::MC_STATUS_TOOL
                        | "qq_send_message"
                        | "qq_send_private_message"
                        | "qq_send_voice"
                        | "qq_send_sticker"
                        | "qq_send_image"
                        | "qq_search_stickers"
                        | "qq_list_stickers"
                        | "qq_get_prompt"
                        | "qq_get_context_snapshot"
                        | "qq_memory_query"
                        | "qq_slang_query"
                        | "qq_get_message_images"
                        | "qq_list_voices"
                        | "qq_get_message_detail"
                        | "qq_get_recent_messages"
                ) || plan::ACTIVITY_TOOLS.contains(&name)
            }
        }
    }

    pub(crate) fn plan_action(self, action: &str) -> bool {
        match self {
            Self::Checkin | Self::Background => matches!(action, "list" | "add"),
            Self::Activity(_) => matches!(action, "done" | "fail"),
            Self::Expired | Self::Game { .. } => false,
            Self::Chat | Self::Delegated => true,
        }
    }
}
