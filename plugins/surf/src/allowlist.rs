// SPDX-License-Identifier: GPL-3.0-only
//! reserved2 `qq_*` execution allow-list. Names are the 40 tools registered by
//! surfcore `src/mcp-snowluma-safe.js` at 59ec306. The rejection string is the
//! one `plugins/surfcore/qq-tool-restrict.mjs` returns from `tools.guard`.
//!
//! `balanced` (surfcore's default profile) omits five read tools from the
//! schema so they are not re-sent on every request. They stay executable.
//! `qq_set_sticker_remark` defaults off in surfcore's tool table, so it is
//! not offered; a call is `工具未启用`.

/// Exact guard rejection. surfcore `qq-tool-restrict.mjs`.
pub fn reject_tool(name: &str) -> String {
    if name.is_empty() {
        "工具名无效，已拒绝".into()
    } else {
        format!(
            "工具 \"{name}\" 不在 QQ 桥接白名单内，已拒绝（仅允许 QQ MCP 工具与无害模型侧工具）"
        )
    }
}

pub const SURFCORE_QQ_TOOLS: &[&str] = &[
    "qq_status",
    "qq_list_groups",
    "qq_get_group_members",
    "qq_get_group_history",
    "qq_send_group_message",
    "qq_reply",
    "qq_send_private_message",
    "qq_get_prompt",
    "qq_get_context_snapshot",
    "qq_get_unread_messages",
    "qq_get_recent_messages",
    "qq_social_state",
    "qq_mark_read",
    "qq_close_conversation",
    "qq_set_wake_config",
    "qq_send_burst",
    "qq_send_message",
    "qq_send_poke",
    "qq_wait_for_messages",
    "qq_report_feedback",
    "qq_get_my_recent_messages",
    "qq_get_message_detail",
    "qq_get_active_members",
    "qq_memory_append",
    "qq_memory_query",
    "qq_memory_remove",
    "qq_memory_clear",
    "qq_slang_query",
    "qq_slang_submit",
    "qq_get_message_images",
    "qq_list_stickers",
    "qq_get_sticker_image",
    "qq_send_sticker",
    "qq_collect_sticker",
    "qq_send_voice",
    "qq_list_voices",
    "qq_get_self_image",
    "qq_sticker_note",
    "qq_set_sticker_remark",
    "qq_get_forward_msg",
];

/// Hidden from the balanced schema. surfcore `PROFILE_HIDDEN.balanced`.
pub const BALANCED_HIDDEN: &[&str] = &[
    "qq_get_unread_messages",
    "qq_get_recent_messages",
    "qq_social_state",
    "qq_get_active_members",
    "qq_get_my_recent_messages",
];

/// Default-off write. Still in the allow-list so a call is a tool error,
/// not an unknown-tool rejection.
pub const DEFAULT_DISABLED: &[&str] = &["qq_set_sticker_remark"];

/// Harmless model-side tools the restrict guard allows by exact name.
pub const SAFE_EXACT: &[&str] = &[
    crate::search::WEB_SEARCH_TOOL,
    crate::search::WEB_FETCH_TOOL,
    crate::threat_intel::THREAT_LOOKUP_TOOL,
    "ask_user_question",
    "todo_write",
    "workshop_open",
    "workshop_fs",
    "workshop_agent",
    "computer_run",
    "workshop_job",
    "workshop_diff",
    "workshop_deploy",
    crate::plan::PLAN_TOOL,
    "compress",
    "decompress",
    "search_context",
    "acp_status",
    "acp_cache",
    "qq_call_hangup",
    "qq_call_dial",
];

/// Kovi reminder table. surfcore has no reminder tool; this is the one
/// extension so pending reminders survive the port. It is offered and allowed.
pub const REMINDER_TOOL: &str = "qq_set_reminder";

/// Owner-only relay into another group. surfcore has no such tool because its
/// tokens are issued per conversation; this is the one deliberate exception,
/// gated on the owner's private conversation in `tools::relay_group_message`.
pub const RELAY_TOOL: &str = "qq_relay_group_message";

/// 按关键词搜表情。surfcore 没有这个工具；它补的是「提示词里只列最常用的 8 张」这个缺口。
pub const STICKER_SEARCH_TOOL: &str = "qq_search_stickers";

/// 把当前会话里的一条图片消息原样转发出来。surfcore 没有这个工具：上线前
/// 「发图」只能先 qq_collect_sticker 收进表情库再发，原图转发不了。它只发
/// 本会话已有的图片消息，不能凭空给一个 URL。
pub const SEND_IMAGE_TOOL: &str = "qq_send_image";

/// 深记忆检索。surfcore 没有这个工具；它是 kovi 的第二个扩展，走的仍是
/// 同一套会话令牌与作用域隔离。
pub const MEMORY_SEARCH_TOOL: &str = "qq_memory_search";

/// 按 QQ 号查资料（昵称 / 群名片 / 是不是主人）。surfcore 没有这个工具：
/// 它的提示词里只有主人的 QQ 号，「主人」在群里叫什么要等她自己猜。
pub const USER_INFO_TOOL: &str = "qq_get_user_info";

pub fn canonical_name(name: &str) -> &str {
    let name = name.trim();
    name.strip_prefix("mcp__web-search-safe__")
        .or_else(|| name.strip_prefix("mcp__snowluma__"))
        .or_else(|| name.strip_prefix("mcp__snowluma-host__"))
        .unwrap_or(name)
}

pub fn is_qq_tool(name: &str) -> bool {
    SURFCORE_QQ_TOOLS.contains(&canonical_name(name))
}

pub fn is_allowed(name: &str) -> bool {
    let name = canonical_name(name);
    is_qq_tool(name)
        || SAFE_EXACT.contains(&name)
        || name == REMINDER_TOOL
        || name == RELAY_TOOL
        || name == MEMORY_SEARCH_TOOL
        || name == STICKER_SEARCH_TOOL
        || name == SEND_IMAGE_TOOL
        || name == USER_INFO_TOOL
        || name == crate::schedule::SCHEDULE_TOOL
        || name == crate::plan::PLAN_TOOL
        || crate::mc::is_mc_tool(name)
        || crate::spark::is_spark_tool(name)
        || crate::blog::is_authoring_tool(name)
}

pub fn offered_in_schema(name: &str) -> bool {
    let name = canonical_name(name);
    if BALANCED_HIDDEN.contains(&name) || DEFAULT_DISABLED.contains(&name) {
        return false;
    }
    if name == "ask_user_question"
        || name == "todo_write"
        || name == REMINDER_TOOL
        || name == RELAY_TOOL
        || name == MEMORY_SEARCH_TOOL
        || name == STICKER_SEARCH_TOOL
        || name == SEND_IMAGE_TOOL
        || name == USER_INFO_TOOL
        || name == crate::schedule::SCHEDULE_TOOL
        || name == crate::plan::PLAN_TOOL
        || name == crate::search::WEB_SEARCH_TOOL
        || name == crate::search::WEB_FETCH_TOOL
        || name == crate::threat_intel::THREAT_LOOKUP_TOOL
        || crate::blog::is_authoring_tool(name)
        || crate::mc::is_mc_tool(name)
    {
        return true;
    }
    is_qq_tool(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forty_tools_and_fail_closed() {
        assert_eq!(SURFCORE_QQ_TOOLS.len(), 40);
        assert!(is_allowed("qq_send_message"));
        assert!(is_allowed("mcp__snowluma__qq_mark_read"));
        assert!(!is_allowed("bash"));
        assert!(reject_tool("bash").contains("不在 QQ 桥接白名单内"));
        assert!(reject_tool("").contains("工具名无效"));
        assert!(!offered_in_schema("qq_get_unread_messages"));
        assert!(!offered_in_schema("qq_set_sticker_remark"));
        assert!(offered_in_schema("qq_send_message"));
        assert!(offered_in_schema(REMINDER_TOOL));
    }

    #[test]
    fn relay_tool_is_an_extension_not_a_surfcore_tool() {
        // The 40-tool parity claim is about surfcore's table; the relay is a
        // kovi extension and must not change that count.
        assert_eq!(SURFCORE_QQ_TOOLS.len(), 40);
        assert!(!is_qq_tool(RELAY_TOOL));
        assert!(is_allowed(RELAY_TOOL));
        assert!(offered_in_schema(RELAY_TOOL));
        assert!(is_allowed("mcp__snowluma__qq_relay_group_message"));
    }

    #[test]
    fn mc_tools_are_allowed_and_offered() {
        // 漏一个名字，模型就调不到她；漏掉 allowlist 那一行，schema 里
        // 有、执行时被 fail-closed 拒掉，症状更隐蔽。
        for name in crate::mc::MC_TOOLS {
            assert!(is_allowed(name), "{name} 必须在白名单里");
            assert!(offered_in_schema(name), "{name} 必须出现在 schema 里");
        }
    }

    #[test]
    fn memory_search_is_an_extension_not_a_surfcore_tool() {
        assert_eq!(SURFCORE_QQ_TOOLS.len(), 40);
        assert!(!is_qq_tool(MEMORY_SEARCH_TOOL));
        assert!(is_allowed(MEMORY_SEARCH_TOOL));
        assert!(offered_in_schema(MEMORY_SEARCH_TOOL));
    }

    #[test]
    fn user_info_is_an_extension_not_a_surfcore_tool() {
        assert_eq!(SURFCORE_QQ_TOOLS.len(), 40);
        assert!(!is_qq_tool(USER_INFO_TOOL));
        assert!(is_allowed(USER_INFO_TOOL));
        assert!(offered_in_schema(USER_INFO_TOOL));
    }

    #[test]
    fn threat_lookup_is_allowed_and_offered() {
        assert!(!is_qq_tool(crate::threat_intel::THREAT_LOOKUP_TOOL));
        assert!(is_allowed(crate::threat_intel::THREAT_LOOKUP_TOOL));
        assert!(offered_in_schema(crate::threat_intel::THREAT_LOOKUP_TOOL));
    }

    #[test]
    fn authoring_tools_are_allowed_and_offered() {
        // 漏一个名字，模型就调不到；漏 allowlist 那一行则 schema 里有、执行时
        // 被 fail-closed 拒掉，症状更隐蔽。两组名字都盯一遍。
        for name in crate::blog::BLOG_TOOLS
            .iter()
            .chain(crate::blog::QZONE_TOOLS.iter())
        {
            assert!(is_allowed(name), "{name} 必须在白名单里");
            assert!(offered_in_schema(name), "{name} 必须出现在 schema 里");
            assert!(
                !is_qq_tool(name),
                "{name} 是 kovi 扩展，不是 surfcore 的 40 个 qq_*"
            );
        }
    }

    #[test]
    fn web_search_is_allowed_under_both_names() {
        assert_eq!(
            canonical_name("mcp__web-search-safe__web_search"),
            crate::search::WEB_SEARCH_TOOL
        );
        assert!(is_allowed("web_search"));
        assert!(is_allowed("mcp__web-search-safe__web_search"));
        assert!(offered_in_schema("web_search"));
        assert!(offered_in_schema("mcp__web-search-safe__web_search"));
        assert_eq!(
            canonical_name("mcp__web-search-safe__web_fetch"),
            crate::search::WEB_FETCH_TOOL
        );
        assert!(is_allowed("mcp__web-search-safe__web_fetch"));
        assert!(offered_in_schema("web_fetch"));
    }
}
