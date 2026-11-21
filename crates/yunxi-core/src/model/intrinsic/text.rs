//! Text-specific helpers for the Intrinsic wrapper.

use super::tokenizer::truncate_to_tokens;

#[must_use]
pub fn bounded_text_prompt(prompt: &str, max_context_tokens: usize) -> String {
    truncate_to_tokens(prompt, max_context_tokens)
}

/// 把**不可信正文**里的 ChatML 特殊标记拆开。
///
/// Intrinsic 的分类器与回复构造共用这条文本边界。对于采用 ChatML 的引擎，
/// `<|im_start|>` / `<|im_end|>` 可能成为轮次控制符。Core 在拼接不可信正文前
/// 中和这些标记，避免正文伪造 `system` 轮或提前关闭 `user` 轮。
///
/// 拆法只插入一个空格（`<|` → `< |`，`|>` → `| >`）：对人、对模型都还读得懂原话，
/// 而分词器不再把它认成特殊 token。刻意**不做删除**——删掉会让这条消息读起来像是
/// 另一个人说的，那是在篡改证据而不是在防护。
///
/// 它只管"别让正文变成控制符"。真正的定界（把正文放进引号或标签里）是提示词结构的
/// 事，两者互补而不是二选一。
#[must_use]
pub fn neutralize_chatml_markers(text: &str) -> String {
    text.replace("<|", "< |").replace("|>", "| >")
}
