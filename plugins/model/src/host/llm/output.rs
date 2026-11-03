// SPDX-License-Identifier: GPL-3.0-only
//! 模型输出的清洗：思考标记与提示词回显。
//!
//! 这两个函数只做纯文本处理，不碰回合状态，所以从 `model::thinking` 搬出来。
//! 协议常量与实现同处一个文件，避免字面量在两边各写一份。

use std::sync::LazyLock;

pub(crate) const THINKING_NOTICE_START: &str = "[[THINKING_NOTICE]]";
pub(crate) const THINKING_NOTICE_END: &str = "[[/THINKING_NOTICE]]";

pub(crate) static THINKING_PROTOCOL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "如果这次任务确实需要较长时间，先输出一句像聊天里随口说的短状态，再输出最终回答。状态提示必须放在 {start} 和 {end} 之间；简单问题不要输出状态提示。不要承诺精确秒数，不要解释技术机制，不要像客服或系统进度提示，也不要把状态提示写进最终回答。",
        start = THINKING_NOTICE_START,
        end = THINKING_NOTICE_END,
    )
});

/// 上游可能把思考混进 content，甚至只给结束标记；只保留最后一个结束标记后的正文。
/// 未闭合的思考、没有答案的思考或残留的提示词边界不可发送。
pub(crate) fn strip_prompt_echo(content: &str) -> Option<&str> {
    let normalized = content.to_ascii_lowercase();
    let start = ["</think>", "</analysis>"]
        .iter()
        .filter_map(|end| normalized.rfind(end).map(|index| index + end.len()))
        .max()
        .unwrap_or(0);
    let tail = &normalized[start..];
    if (start > 0 && tail.trim().is_empty())
        || [
            "<think",
            "</think",
            "<analysis",
            "</analysis",
            "<参考上下文",
            "</参考上下文",
            "<消息正文",
            "</消息正文",
        ]
        .iter()
        .any(|marker| tail.contains(marker))
    {
        return None;
    }
    Some(content[start..].trim())
}

pub(crate) fn strip_thinking_notices(content: &str) -> String {
    let mut clean = content.to_string();
    let mut cursor = 0;
    while let Some(relative_start) = clean[cursor..].find(THINKING_NOTICE_START) {
        let start = cursor + relative_start;
        let body_start = start + THINKING_NOTICE_START.len();
        let Some(relative_end) = clean[body_start..].find(THINKING_NOTICE_END) else {
            clean.replace_range(start.., "");
            break;
        };
        let end = body_start + relative_end;
        clean.replace_range(start..end + THINKING_NOTICE_END.len(), "");
        cursor = start;
    }
    clean.trim().to_string()
}
