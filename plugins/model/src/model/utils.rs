//! 模型调用与管理员判定共用的小工具。
//!
//! 这里只剩 surf 与 admin 仍在用的函数；legacy 回合的提示词 / 历史 / 群聊装配
//! 随那个回合一起删除了。

use crate::host::llm::NativeToolCall;
use kovi::RuntimeBot;
use kovi::serde_json::Value;

pub(crate) fn is_bot_admin(bot: &RuntimeBot, user_id: i64) -> bool {
    if crate::yunxi::canonical_owner_matches(user_id) == Some(true) {
        return true;
    }
    match bot.get_all_admin() {
        Ok(admins) => admins.contains(&user_id),
        Err(error) => {
            eprintln!(
                "[ERROR] 获取 Kovi 管理员列表失败 (用户: {}): {}",
                user_id, error
            );
            bot.get_main_admin()
                .map(|main_admin| main_admin == user_id)
                .unwrap_or(false)
        }
    }
}

#[must_use]
pub(crate) fn offered_memory_search(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool.pointer("/function/name").and_then(Value::as_str)
                    == Some(surf::allowlist::MEMORY_SEARCH_TOOL)
            })
        })
}

/// **这次响应真的调了哪些工具**——按 API 顺序，`+` 连接。
#[must_use]
pub(crate) fn called_tool_names(calls: &[NativeToolCall]) -> String {
    if calls.is_empty() {
        return "-".to_owned();
    }
    calls
        .iter()
        .map(|call| call.name.as_str())
        .collect::<Vec<_>>()
        .join("+")
}

/// Complete a JSON object that was cut off only at one or more closing
/// delimiters. The caller must still parse the returned text with its strict
/// schema; this helper only handles the unambiguous end-of-stream case.
pub(crate) fn complete_truncated_json_object(raw: &str, max_chars: usize) -> Option<String> {
    let raw = raw.trim();
    if raw.chars().count() > max_chars || !raw.starts_with('{') {
        return None;
    }

    let mut stack = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for character in raw.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }

        match character {
            '"' => in_string = true,
            '{' | '[' => stack.push(character),
            '}' => {
                if stack.pop() != Some('{') {
                    return None;
                }
            }
            ']' if stack.pop() != Some('[') => return None,
            _ => {}
        }
    }

    if in_string || stack.is_empty() {
        return None;
    }

    let mut completed = raw.to_string();
    while let Some(opening) = stack.pop() {
        completed.push(match opening {
            '{' => '}',
            '[' => ']',
            _ => return None,
        });
    }
    (completed.chars().count() <= max_chars).then_some(completed)
}

#[cfg(test)]
mod tests {
    use super::offered_memory_search;
    use serde_json::json;

    #[test]
    fn memory_tool_metric_matches_surf_tool_specs() {
        let chat = json!({"tools": surf::tools::tool_specs()});
        let call = json!({"tools": surf::tools::call_tool_specs()});
        assert!(offered_memory_search(&chat));
        assert!(!offered_memory_search(&call));
    }
}
