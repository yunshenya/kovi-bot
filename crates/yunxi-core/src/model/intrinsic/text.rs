//! Text-specific helpers for the Intrinsic wrapper.

use super::tokenizer::truncate_to_tokens;

#[must_use]
pub fn bounded_text_prompt(prompt: &str, max_context_tokens: usize) -> String {
    truncate_to_tokens(prompt, max_context_tokens)
}

/// 把**不可信正文**里的 ChatML 特殊标记拆开。
///
/// 自带模型的提示词是手搓的 ChatML，而 `<|im_start|>` / `<|im_end|>` 在随包分词器
/// 里是**真特殊 token**（`MiniMindEngine` 把它们当控制符用）。外部消息里写上这几个
/// 字，就能凭空造出一个 `system` 轮、或者提前关掉 `user` 轮：**分类器与主回复两条
/// 路径都吃这一口**。core 的规矩是"宿主把不可信文本翻译成类型、Core 不替它做信任
/// 判断"——但**拼提示词这件事是 Core 自己做的，中和就是它的责任**。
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
