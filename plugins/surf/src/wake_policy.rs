// SPDX-License-Identifier: GPL-3.0-only
//! M16 hard-direct wake policy. Port of surfcore `src/wake-policy.js` (59ec306).
//!
//! Only a wake that really names the bot may bypass the daily wake quota and the
//! minimum wake gap; `question` is an ordinary wake.

use crate::js::Val;

/// Reasons that count as "hard direct". surfcore `src/wake-policy.js:15`.
pub const HARD_DIRECT_REASONS: [&str; 5] = ["atMention", "nameMention", "poke", "private", "admin"];

/// `isHardDirectWakeReason` — surfcore `src/wake-policy.js:17`.
pub fn is_hard_direct_wake_reason(reason: Option<&str>) -> bool {
    let base = reason.unwrap_or("").split(':').next().unwrap_or("");
    HARD_DIRECT_REASONS.contains(&base)
}

/// 需要按“人”的节奏节流的硬直呼：@、叫名字、拍一拍。
///
/// `admin` 是运维指令、`private` 是私聊，都不该被“10 分钟 3 轮”卡住；
/// 群里的闲聊入口只有前三种。
pub(crate) fn is_paced_direct_wake_reason(reason: Option<&str>) -> bool {
    let base = reason.unwrap_or("").split(':').next().unwrap_or("");
    matches!(base, "atMention" | "nameMention" | "poke")
}

/// `hasStrictDirectUnread` — surfcore `src/wake-policy.js:23`. `unread` is the
/// raw unread list (loosely shaped message records).
pub fn has_strict_direct_unread(unread: &Val, self_nickname: &str, include_owner: bool) -> bool {
    let name = self_nickname.to_lowercase();
    for m in unread.as_array().unwrap_or(&[]) {
        if !m.truthy() || m.get("isSelf").truthy() {
            continue;
        }
        if include_owner && m.get("isOwner").truthy() {
            return true;
        }
        if m.get("quoteTargetIsSelf").truthy() {
            return true;
        }
        let text = m
            .get("plain")
            .or(m.get("text"))
            .to_string_or_empty()
            .to_lowercase();
        if text.is_empty() {
            continue;
        }
        if !name.is_empty() && text.contains(&format!("@{name}")) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_is_not_hard_direct() {
        assert!(is_hard_direct_wake_reason(Some("atMention")));
        assert!(is_hard_direct_wake_reason(Some("private:x")));
        assert!(!is_hard_direct_wake_reason(Some("question")));
        assert!(!is_hard_direct_wake_reason(None));
    }

    /// 群聊节奏只卡 @ / 叫名字 / 拍一拍；`admin` 是运维指令、`private` 是私聊，
    /// 不能被“10 分钟 3 轮”卡住。
    /// 变异：把函数体改回 `is_hard_direct_wake_reason` ⇒ 本条红。
    #[test]
    fn admin_commands_are_not_paced_like_group_chat() {
        assert!(is_paced_direct_wake_reason(Some("atMention")));
        assert!(is_paced_direct_wake_reason(Some("nameMention")));
        assert!(is_paced_direct_wake_reason(Some("poke")));
        assert!(!is_paced_direct_wake_reason(Some("admin")));
        assert!(!is_paced_direct_wake_reason(Some("private:1")));
        assert!(!is_paced_direct_wake_reason(None));
    }

    #[test]
    fn bare_nickname_is_not_strict() {
        let unread: Val = serde_json::from_str(r#"[{"plain":"芸汐在吗"}]"#).unwrap();
        assert!(!has_strict_direct_unread(&unread, "芸汐", false));
        let unread: Val = serde_json::from_str(r#"[{"plain":"@芸汐 在吗"}]"#).unwrap();
        assert!(has_strict_direct_unread(&unread, "芸汐", false));
    }
}
