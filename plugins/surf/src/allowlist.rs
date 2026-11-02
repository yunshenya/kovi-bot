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
    "ask_user_question",
    "todo_write",
    "compress",
    "decompress",
    "search_context",
    "acp_status",
    "acp_cache",
];

/// Kovi reminder table. surfcore has no reminder tool; this is the one
/// extension so pending reminders survive the port. It is offered and allowed.
pub const REMINDER_TOOL: &str = "qq_set_reminder";

pub fn canonical_name(name: &str) -> &str {
    name.trim()
        .strip_prefix("mcp__snowluma__")
        .or_else(|| name.trim().strip_prefix("mcp__snowluma-host__"))
        .unwrap_or(name.trim())
}

pub fn is_qq_tool(name: &str) -> bool {
    SURFCORE_QQ_TOOLS.contains(&canonical_name(name))
}

pub fn is_allowed(name: &str) -> bool {
    let name = canonical_name(name);
    is_qq_tool(name) || SAFE_EXACT.contains(&name) || name == REMINDER_TOOL
}

pub fn offered_in_schema(name: &str) -> bool {
    let name = canonical_name(name);
    if BALANCED_HIDDEN.contains(&name) || DEFAULT_DISABLED.contains(&name) {
        return false;
    }
    if name == "ask_user_question" || name == "todo_write" || name == REMINDER_TOOL {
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
}
