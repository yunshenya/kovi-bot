//! 对话语料 → 训练集（第 2 步：人格进权重的第一段流水线）。
//!
//! # 语料为什么不直接就是训练集
//!
//! `yunxi_dialogue_samples` 存的是**给人看的样子**：`context` 是
//! `wire_audit::conversation_projection` 渲染出来的一段文本
//! （`user: …` 与 `assistant: …` 用空行隔开），`reply` 是她真正发出去的那一条。
//! 而 LoRA 要的是**结构化的对话轮次**（`messages: [{role, content}, …]`）。
//!
//! 两者之间不是"换个格式"，是**一次可能有损的反向解析**：渲染出来的文本里，
//! 正文本身就可能含空行、甚至含形如 `user: ` 的行。所以这里**不猜**——
//! 解析不出来就如实记一笔，让调用方看得见有多少条没法用。
//!
//! # 三条纪律
//!
//! 1. **不猜**：解析失败的行**不进数据集**，只进统计。宁可少几条，
//!    也不要把一段切错的对话喂进训练集——那种错误在训练里是看不出来的。
//! 2. **训练目标只有她的话**：`reply` 是唯一的目标轮。宿主指令（system）在写语料
//!    时就已被投影丢掉（见 `conversation_projection`），所以导出这一层不需要再筛一次。
//! 3. **格式只认 `messages`**：训练侧（llama.cpp / 各家 LoRA 工具）认的就是这个形状；
//!    多塞自定义字段会在某些工具里直接报错。来源信息留在库里，不塞进样本。

use super::dialogue_store::DialogueSample;
use serde::{Deserialize, Serialize};

/// 一轮对话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatTurn {
    pub(crate) role: String,
    pub(crate) content: String,
}

/// 一条样本的导出结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ChatSample {
    pub(crate) messages: Vec<ChatTurn>,
}

/// 导出的统计。**失败数必须报出来**：它是"语料格式够不够用"的唯一证据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ExportStats {
    /// 读进来的样本条数。
    pub(crate) considered: usize,
    /// 成功变成一条训练样本的条数。
    pub(crate) exported: usize,
    /// 上下文解析不出来而被丢掉的条数。
    pub(crate) unparsable_context: usize,
    /// 回复为空而被丢掉的条数。
    pub(crate) empty_reply: usize,
}

/// 解析渲染出来的上下文。
///
/// 渲染规则（`conversation_projection`）是 `<role>: <content>` 之间用**空行**分隔。
/// 反向解析的两处不确定：
///
/// - 正文里含空行 → 会被切成两段，第二段通常匹配不上 `<role>: `，于是**当场判定失败**
///   （这是我们想要的：宁可丢，不要切错）；
/// - 正文里含形如 `user: ` 的行 → 会**静默多切一轮**。这一种没法从渲染结果里分辨，
///   所以只在这里记明风险，不去猜。
pub(crate) fn parse_context(context: &str) -> Result<Vec<ChatTurn>, ContextParseError> {
    let mut turns = Vec::new();
    for block in context.split("\n\n") {
        let block = block.trim_end();
        if block.is_empty() {
            continue;
        }
        let Some((role, content)) = block.split_once(": ") else {
            return Err(ContextParseError::MissingRolePrefix);
        };
        if !matches!(role, "user" | "assistant" | "data") {
            return Err(ContextParseError::UnknownRole(role.to_owned()));
        }
        turns.push(ChatTurn {
            role: role.to_owned(),
            content: content.to_owned(),
        });
    }
    if turns.is_empty() {
        return Err(ContextParseError::Empty);
    }
    Ok(turns)
}

/// 解析失败的原因。分开是因为**能修的方式不同**：
/// 缺前缀/角色不认识多半是格式漂了；空上下文是采集侧就没内容。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ContextParseError {
    #[error("这一段没有 `role: ` 前缀（正文里含空行会被切成两段）")]
    MissingRolePrefix,
    #[error("角色不认识：{0}")]
    UnknownRole(String),
    #[error("上下文是空的")]
    Empty,
}

/// 把一批样本导出成 JSONL（每行一个 `{"messages":[…]}`）。
///
/// 末尾那个 assistant 轮就是 `reply`——**它是唯一的目标**。
/// 解析不出来的样本被丢掉并计数，不猜、不补。
pub(crate) fn export_jsonl(samples: &[DialogueSample]) -> (String, ExportStats) {
    let mut stats = ExportStats {
        considered: samples.len(),
        ..ExportStats::default()
    };
    let mut lines: Vec<String> = Vec::new();
    for sample in samples {
        if sample.reply.trim().is_empty() {
            stats.empty_reply += 1;
            continue;
        }
        let mut messages = match parse_context(&sample.context) {
            Ok(turns) => turns,
            Err(_) => {
                stats.unparsable_context += 1;
                continue;
            }
        };
        messages.push(ChatTurn {
            role: "assistant".to_owned(),
            content: sample.reply.clone(),
        });
        let json = serde_json::to_string(&ChatSample { messages });
        match json {
            Ok(json) => {
                lines.push(json);
                stats.exported += 1;
            }
            // 序列化失败只可能是内容里有非法字符，按"这条不能用"处理。
            Err(_) => stats.unparsable_context += 1,
        }
    }
    (lines.join("\n"), stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use yunxi_core::ConversationId;

    fn sample(context: &str, reply: &str) -> DialogueSample {
        DialogueSample {
            occurred_at: Utc::now(),
            conversation_id: ConversationId::new(),
            turn_id: "turn-1".to_owned(),
            purpose: "core_turn",
            policy_version: "test".to_owned(),
            context: context.to_owned(),
            reply: reply.to_owned(),
        }
    }

    /// 正常一轮：上下文里的轮次原样保留，**回复变成最后那个 assistant 轮**。
    #[test]
    fn a_normal_turn_exports_with_the_reply_as_the_target() {
        let (jsonl, stats) = export_jsonl(&[sample("user: 在吗", "在的")]);
        assert_eq!(stats.exported, 1);
        assert_eq!(stats.considered, 1);
        let value: serde_json::Value = serde_json::from_str(&jsonl).expect("valid json");
        let messages = value["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "在吗");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(
            messages[1]["content"], "在的",
            "回复必须是最后那个 assistant 轮——它是唯一的目标"
        );
    }

    /// 多轮上下文按空行分开，次序不变。
    #[test]
    fn multi_turn_context_keeps_its_order() {
        let context = "user: 在吗\n\nassistant: 在的\n\nuser: 今天几号";
        let (jsonl, stats) = export_jsonl(&[sample(context, "九月二十")]);
        assert_eq!(stats.exported, 1);
        let value: serde_json::Value = serde_json::from_str(&jsonl).expect("valid json");
        let messages = value["messages"].as_array().expect("messages");
        let contents: Vec<&str> = messages
            .iter()
            .map(|message| message["content"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(contents, vec!["在吗", "在的", "今天几号", "九月二十"]);
    }

    /// **正文里含空行 → 当场判定失败，不切错。**
    ///
    /// 这是这个模块存在的理由：渲染是**可能有损**的，而切错的对话喂进训练集
    /// 在训练里看不出来。宁可丢这一条并计数。
    #[test]
    fn a_context_with_a_blank_line_inside_a_message_is_dropped_not_mis_split() {
        let context = "user: 第一段\n\n第二段（正文里的空行）";
        assert_eq!(
            parse_context(context),
            Err(ContextParseError::MissingRolePrefix),
            "切出来的第二段没有 role 前缀，必须当成解析失败"
        );
        let (jsonl, stats) = export_jsonl(&[sample(context, "嗯")]);
        assert!(jsonl.is_empty(), "解析不出来就不许进数据集");
        assert_eq!(stats.exported, 0);
        assert_eq!(stats.unparsable_context, 1, "但要如实计数");
    }

    /// 空上下文、认识不了的角色、空回复：各自进各自的计数。
    #[test]
    fn each_rejection_reason_is_counted_separately() {
        let (_, stats) = export_jsonl(&[
            sample("", "在的"),
            sample("系统: 你是谁", "在的"),
            sample("user: 在吗", "   "),
            sample("user: 在吗", "在的"),
        ]);
        assert_eq!(stats.considered, 4);
        assert_eq!(stats.exported, 1, "只有第四条能用");
        assert_eq!(stats.unparsable_context, 2, "空上下文 + 角色不认识");
        assert_eq!(stats.empty_reply, 1);
    }

    /// 空输入不 panic，统计全 0。
    #[test]
    fn an_empty_batch_exports_nothing() {
        let (jsonl, stats) = export_jsonl(&[]);
        assert!(jsonl.is_empty());
        assert_eq!(stats, ExportStats::default());
    }

    /// 每条样本一行（JSONL 的定义），且每行都能解析回来。
    #[test]
    fn every_exported_sample_is_one_parsable_line() {
        let samples: Vec<DialogueSample> = (0..5)
            .map(|index| sample("user: 你好", &format!("第 {index} 条")))
            .collect();
        let (jsonl, stats) = export_jsonl(&samples);
        assert_eq!(stats.exported, 5);
        let lines: Vec<&str> = jsonl.lines().collect();
        assert_eq!(lines.len(), 5, "一行一条");
        for line in lines {
            let value: serde_json::Value = serde_json::from_str(line).expect("valid json line");
            assert!(value.get("messages").is_some());
            // 只认 messages：多塞自定义字段会在某些训练工具里直接报错。
            assert_eq!(
                value.as_object().expect("object").len(),
                1,
                "样本里只许有 messages 一个字段：{line}"
            );
        }
    }

    /// 正文里的冒号不该把内容截断（我们只在**第一个** `: ` 处切）。
    #[test]
    fn a_colon_inside_the_content_is_left_alone() {
        let turns = parse_context("user: 他说：明天见").expect("应当解析成功");
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].content, "他说：明天见");
    }
}
