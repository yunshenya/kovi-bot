//! 对话语料 → 训练集（第 2 步：人格进权重的第一段流水线）。
//!
//! # 语料存的是**结构**，不是渲染出来的文本
//!
//! 第一版把一轮上下文渲染成 `user: …` / `assistant: …` 用空行拼起来的一段文本存进
//! `context` 列，导出时再反向解析回轮次。**这条路在真机上一次都没走通**：
//! 2026-09-20 第一次拿到真实语料（2 条）时，导出结果是 `exported = 0`、
//! `unparsable_context = 2`。
//!
//! 原因不是解析器写得不好，是**这个往返本身不可逆**——正文里本来就有空行
//! （宿主的状态投影是多行的），也有形如 `[16:07:31] 群成员 QQ=…: 太老了` 的行，
//! 按空行切、再按 `role: ` 认角色，必然切错或认不出。当时的取舍写的是
//! "宁可丢，不要切错"，而真实结果是**全丢**：一条都没剩下。
//!
//! 现在 `context` 列存的是 [`ChatTurn`] 的 JSON 数组：**写进去什么样，读出来就是
//! 什么样**，没有可猜的余地。库里仍然是能直接读的一行 JSON。于是
//! `unparsable_context` 的含义也跟着变了——它不再是"格式漂了、按设计丢掉"，
//! 而是**写读不一致，是一个缺陷**（见 `hygiene.dialogue_corpus_fresh`）。
//!
//! # 三条纪律
//!
//! 1. **不猜**：读不回来的行**不进数据集**，只进统计。宁可少几条，
//!    也不要把一段切错的对话喂进训练集——那种错误在训练里是看不出来的。
//! 2. **训练目标只有她的话**：`reply` 是唯一的目标轮。宿主指令在写语料时就已被
//!    投影丢掉（见 [`context_turns`]），所以导出这一层不需要再筛一次。
//! 3. **格式只认 `messages`**：训练侧（llama.cpp / 各家 LoRA 工具）认的就是这个形状；
//!    多塞自定义字段会在某些工具里直接报错。来源信息留在库里，不塞进样本。

use super::dialogue_store::DialogueSample;
// 角色的拼写**只有一份**（`wire_audit` 那份还给指纹用）：同一段文字在两个地方
// 各拼一次，迟早会漂成两个值，而历史指纹靠的就是它不变。
use super::wire_audit::role_label;
use crate::model::{BotMemory, Roles};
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

/// 宿主**贴在非 system 消息正文里**的散文。
///
/// # 为什么需要单独一份
///
/// 语料投影整类丢 `system`，而这段散文不在 system 里：
/// [`crate::yunxi::core_model::group_target_note`] 把它接在群消息那条 `data`
/// 正文的后面（本来是给模型读的说明）。**"丢 system"挡不住它**——
/// 2026-09-20 就是在真机语料里读到了它。
///
/// # 这是一份清单，不是一条规则
///
/// 以后再有散文贴进非 system 正文，必须也加到这里。加漏了的话，运行时的门禁
/// `hygiene.corpus_free_of_host_prose` 不会知道有它——它只认识这份清单。
/// 把边界写在这里，比让下一个人以为"投影会把所有散文都清掉"要好：
/// 前者是一个待办，后者是一个错误的前提。
pub(crate) fn host_prose_in_message_bodies() -> &'static [&'static str] {
    &[crate::yunxi::core_model::GROUP_TARGET_NOTE]
}

/// 把宿主散文从正文里剥掉。**只剥清单里的那些**（见上）。
fn strip_host_prose(content: &str) -> String {
    let mut stripped = content.to_owned();
    for prose in host_prose_in_message_bodies() {
        stripped = stripped.replace(prose, "");
    }
    stripped
}

/// 把一轮报文投影成**语料上下文**，返回**存储形态**（JSON 数组）。
///
/// # 投影规则
///
/// - 人格与**整类 `system`** 丢掉：那一段正是要被退役的宿主指令，写进语料等于把旧
///   提示词焊进训练集。整类丢而不是逐条比对账本——否则"漏登记的 system 正文"
///   会从这里漏进语料，而它恰恰是这套审计唯一想抓的东西。
/// - 其余角色（user / assistant / data）按原样留下。`data` 是宿主写的**类型化状态
///   投影**与用户可见的事实，属于计划 §6 允许清单的第 ③ 类，退役之后仍在。
/// - 但**贴在正文里的宿主散文要剥掉**：它和 system 一样是"要被退役的宿主指令"，
///   只是搭了 `data` 的车。清单见 [`host_prose_in_message_bodies`]。
/// - 超长时先丢**最旧的整轮**（不切正文）：从右边截会把"这一轮该回什么"切掉，
///   剩下的历史对训练毫无用处。
///
/// # 为什么返回编码后的字符串而不是轮次
///
/// 存进库的就是这个字符串。让它在这里一次成型，调用方就没有"再拼一次"的机会——
/// 上一版正是靠"渲染一次、再解析一次"把语料全丢光的。
pub(crate) fn context_turns(
    messages: &[BotMemory],
    limit_bytes: usize,
) -> Result<String, serde_json::Error> {
    let mut turns: Vec<ChatTurn> = messages
        .iter()
        .filter(|message| message.role != Roles::System)
        .map(|message| ChatTurn {
            role: role_label(&message.role).to_owned(),
            content: strip_host_prose(&message.content),
        })
        .collect();
    // 先丢最旧的整轮，直到放得下。只剩一轮还放不下时，才退化成截这一轮的正文。
    while turns.len() > 1 {
        let encoded = serde_json::to_string(&turns)?;
        if encoded.len() <= limit_bytes {
            return Ok(encoded);
        }
        turns.remove(0);
    }
    if turns.is_empty() {
        return Ok("[]".to_owned());
    }
    let mut encoded = serde_json::to_string(&turns)?;
    if encoded.len() <= limit_bytes {
        return Ok(encoded);
    }
    // 只剩一轮还放不下：退化成截这一轮的正文。保留尾部（最新的话在后面）
    // 并留截断标记；标记本身也算进预算，否则结果会比上限长。
    const MARK: &str = "[…截断]";
    let content = std::mem::take(&mut turns[0].content);
    let total = content.chars().count();
    let mut keep = total;
    loop {
        let tail: String = content.chars().skip(total - keep).collect();
        turns[0].content = format!("{MARK}{tail}");
        encoded = serde_json::to_string(&turns)?;
        if encoded.len() <= limit_bytes || keep == 0 {
            break;
        }
        // 按比例收缩而不是一次减一个字：上限是 64 KiB、正文也是几十 KiB 量级，
        // 一个字一个字试会变成平方级。收敛到 0 时上面那条分支兜底。
        keep = keep.saturating_sub((keep / 8).max(1));
    }
    if encoded.len() > limit_bytes {
        // 连"截断标记 + 空正文"都放不下（上限小于约 41 字节）：退到**能表示的
        // 最小形态**——一轮空正文。上限再小就连 JSON 骨架都装不下，那时没有
        // 更好的选择。生产上限是 64 KiB，这条分支不会走到。
        turns[0].content.clear();
        encoded = serde_json::to_string(&turns)?;
    }
    Ok(encoded)
}

/// 读回存储形态。**这是唯一的读法**——上一版那条启发式解析已经删掉：
/// 它按空行切、再按 `role: ` 认角色，而真实正文两样都含，于是 2/2 全丢。
///
/// 失败在这里是**缺陷信号**（写读不一致），不是"格式漂了、按设计丢掉"。
pub(crate) fn decode_turns(context: &str) -> Result<Vec<ChatTurn>, ContextParseError> {
    let turns: Vec<ChatTurn> = serde_json::from_str(context)
        .map_err(|error| ContextParseError::NotJson(error.to_string()))?;
    if turns.is_empty() {
        return Err(ContextParseError::Empty);
    }
    Ok(turns)
}

/// 读不回来的原因。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ContextParseError {
    #[error("context 不是 ChatTurn 数组的 JSON：{0}")]
    NotJson(String),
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
        let mut messages = match decode_turns(&sample.context) {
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
    use crate::model::{BotMemory, Roles};
    use chrono::Utc;
    use yunxi_core::ConversationId;

    fn message(role: Roles, content: &str) -> BotMemory {
        BotMemory {
            role,
            content: content.to_owned(),
        }
    }

    /// 用**编码器自己**造夹具：夹具与实现共用一条编码路径，
    /// 于是"库里到底长什么样"不可能被夹具写成另一个样子。
    fn context_of(turns: &[(&str, &str)]) -> String {
        turns
            .iter()
            .map(|(role, content)| ChatTurn {
                role: (*role).to_owned(),
                content: (*content).to_owned(),
            })
            .collect::<Vec<_>>()
            .pipe_encode()
    }

    /// 小工具：把轮次编成存储形态。只在测试里用，避免测试还要拼 JSON。
    trait PipeEncode {
        fn pipe_encode(self) -> String;
    }
    impl PipeEncode for Vec<ChatTurn> {
        fn pipe_encode(self) -> String {
            serde_json::to_string(&self).expect("ChatTurn 只有两个字符串字段，编码不会失败")
        }
    }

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

    /// **写进去什么样，读出来就是什么样。**
    ///
    /// 这条是这一版存在的全部理由。上一版把轮次渲染成文本再解析回来，
    /// 真机上 2/2 全丢——正文里的空行与形如 `群成员 QQ=…: 太老了` 的行，
    /// 在渲染结果里和"分隔符 / 角色前缀"长得一模一样。
    #[test]
    fn whatever_the_projection_writes_decodes_back_identically() {
        // 真实事故的形状：data 正文里含空行、含冒号、含像角色前缀的行。
        let messages = vec![
            message(Roles::System, "你叫芸汐。"),
            message(
                Roles::Data,
                "Core expression proposal:\nCore 候选：开口。\n\n约束级别：必须处理",
            ),
            message(
                Roles::Data,
                "{\"addressed_to_agent\":true,\"content\":\"你好\"}",
            ),
            message(
                Roles::User,
                "[16:07:31] 群成员 QQ=915789627 群昵称=\"灵\": 太老了",
            ),
            message(Roles::Assistant, "在的"),
        ];
        let encoded = context_turns(&messages, 65_536).expect("编码不会失败");
        let turns = decode_turns(&encoded).expect("自己写进去的必须读得回来");
        let contents: Vec<&str> = turns.iter().map(|turn| turn.content.as_str()).collect();
        assert_eq!(
            contents,
            vec![
                "Core expression proposal:\nCore 候选：开口。\n\n约束级别：必须处理",
                "{\"addressed_to_agent\":true,\"content\":\"你好\"}",
                "[16:07:31] 群成员 QQ=915789627 群昵称=\"灵\": 太老了",
                "在的",
            ],
            "顺序与正文都必须一字不差：{encoded}"
        );
        assert_eq!(
            turns
                .iter()
                .map(|turn| turn.role.as_str())
                .collect::<Vec<_>>(),
            vec!["data", "data", "user", "assistant"]
        );
    }

    /// **人格与整类 system 不进语料。**
    ///
    /// 这是投影存在的理由：system 那一段正是要被退役的宿主指令，
    /// 把它写进训练集等于把旧提示词焊进语料。整类丢而不是逐条比对账本——
    /// 否则"漏登记的 system 正文"会从这里漏进去。
    #[test]
    fn the_projection_drops_the_persona_and_every_system_message() {
        let messages = vec![
            message(Roles::System, "你叫芸汐。"),
            message(Roles::System, "规则如下：一二三"),
            message(Roles::System, "一段没人登记的系统指令"),
            message(Roles::User, "在吗"),
            message(Roles::Data, "类型化状态"),
            message(Roles::Assistant, "在的"),
        ];
        let encoded = context_turns(&messages, 65_536).expect("编码不会失败");
        for leaked in ["你叫芸汐", "规则如下", "没人登记", "system"] {
            assert!(
                !encoded.contains(leaked),
                "宿主指令漏进语料了（{leaked}）：{encoded}"
            );
        }
        let turns = decode_turns(&encoded).expect("读得回来");
        assert_eq!(turns.len(), 3, "user / data / assistant 各一条");
    }

    /// **贴在正文里的宿主散文要剥掉，类型化状态投影要留下。**
    ///
    /// 真机读到的那条 `data` 正文长这样：群消息的 JSON 后面直接续了一段
    /// "addressed_to_agent / replies_to_agent 为 true 表示…"的说明。
    /// 只按角色丢 system 是挡不住它的——它不在 system 里。
    #[test]
    fn host_prose_glued_into_a_data_body_is_stripped_but_the_state_is_kept() {
        let payload = "{\"addressed_to_agent\":true,\"content\":\"你好\"}";
        let glued = format!("{payload}{}", crate::yunxi::core_model::GROUP_TARGET_NOTE);
        let encoded = context_turns(
            &[message(Roles::Data, &glued), message(Roles::User, "你好")],
            65_536,
        )
        .expect("编码不会失败");
        // 结构化那一半必须在：它是 §6 允许清单的第 ③ 类，退役之后仍在。
        assert!(
            encoded.contains("addressed_to_agent"),
            "类型化状态投影要留下：{encoded}"
        );
        // 散文那一半必须不在。
        assert!(
            !encoded.contains("就是在对她说"),
            "宿主散文漏进语料了：{encoded}"
        );
        let turns = decode_turns(&encoded).expect("读得回来");
        assert_eq!(
            turns[0].content, payload,
            "剥完之后只剩结构化那一半，且一字不差"
        );
    }

    /// **超长时保最新那一轮**：丢最旧的**整轮**，不切正文。
    #[test]
    fn truncation_drops_the_oldest_whole_turns() {
        let newest = "最新这一句";
        let messages = vec![
            message(Roles::User, &"很".repeat(200)),
            message(Roles::User, newest),
        ];
        let encoded = context_turns(&messages, 64).expect("编码不会失败");
        assert!(encoded.len() <= 64, "不许超上限：{}", encoded.len());
        let turns = decode_turns(&encoded).expect("截断之后仍然必须是合法 JSON");
        assert_eq!(turns.len(), 1, "旧的那一整轮被丢掉，不是被切成半句");
        assert_eq!(turns[0].content, newest);
    }

    /// 上限是**硬**的：一轮正文本身超长时，截完也必须放得下，
    /// 且截断不许在 UTF-8 中间切断（中文一个字三字节，按字节切最容易出事）。
    #[test]
    fn an_oversized_single_turn_is_bounded_and_never_splits_a_character() {
        for limit in 32..200usize {
            let messages = vec![message(Roles::User, &"中文字符".repeat(40))];
            let encoded = context_turns(&messages, limit).expect("编码不会失败");
            assert!(
                encoded.len() <= limit,
                "limit={limit} 时超了：{} 字节",
                encoded.len()
            );
            assert!(
                std::str::from_utf8(encoded.as_bytes()).is_ok(),
                "在字符中间切开了"
            );
            let turns = decode_turns(&encoded).expect("截断之后仍然是合法 JSON");
            assert_eq!(turns.len(), 1);
        }
        // **光断言"没超上限"是不够的**：退化成"空正文"也满足它，而那样
        // 截断就等于把这一轮的内容全丢了。上限变大时必须真的留下更多正文。
        // （这一条是补出来的：第一版只断言了上限，把截断循环去掉照样绿。）
        let mut kept = Vec::new();
        for limit in [64usize, 128, 256, 512] {
            let encoded = context_turns(&[message(Roles::User, &"中文字符".repeat(40))], limit)
                .expect("编码不会失败");
            let turns = decode_turns(&encoded).expect("合法 JSON");
            kept.push(turns[0].content.chars().count());
        }
        assert!(
            kept.windows(2).all(|pair| pair[0] < pair[1]),
            "上限变大时留下的正文必须更多，实际是 {kept:?}"
        );
        assert!(
            kept[0] > 10,
            "上限 64 字节时也该留下十几二十个字，而不是退化成空正文：{kept:?}"
        );
    }

    /// 上限小到装不下"截断标记 + 空正文"时，退到能表示的最小形态，
    /// 而不是返回一条比上限还长的样本让写库去撞检查约束。
    #[test]
    fn below_the_minimum_encoding_it_returns_the_smallest_possible_form() {
        let smallest = serde_json::to_string(&vec![ChatTurn {
            role: "user".to_owned(),
            content: String::new(),
        }])
        .expect("编码不会失败");
        for limit in 1..32usize {
            let encoded = context_turns(&[message(Roles::User, &"中".repeat(50))], limit)
                .expect("编码不会失败");
            assert_eq!(encoded, smallest, "limit={limit} 时应当退到最小形态");
        }
    }

    /// 一条消息都没有时给出合法空数组，而不是 panic。
    #[test]
    fn an_all_system_window_encodes_to_an_empty_array() {
        let encoded = context_turns(&[message(Roles::System, "只有指令")], 65_536).expect("编码");
        assert_eq!(encoded, "[]");
        assert_eq!(decode_turns(&encoded), Err(ContextParseError::Empty));
    }

    /// 正常一轮：上下文里的轮次原样保留，**回复变成最后那个 assistant 轮**。
    #[test]
    fn a_normal_turn_exports_with_the_reply_as_the_target() {
        let (jsonl, stats) = export_jsonl(&[sample(&context_of(&[("user", "在吗")]), "在的")]);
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

    /// 多轮上下文次序不变。
    #[test]
    fn multi_turn_context_keeps_its_order() {
        let context = context_of(&[
            ("user", "在吗"),
            ("assistant", "在的"),
            ("user", "今天几号"),
        ]);
        let (jsonl, stats) = export_jsonl(&[sample(&context, "九月二十")]);
        assert_eq!(stats.exported, 1);
        let value: serde_json::Value = serde_json::from_str(&jsonl).expect("valid json");
        let messages = value["messages"].as_array().expect("messages");
        let contents: Vec<&str> = messages
            .iter()
            .map(|message| message["content"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(contents, vec!["在吗", "在的", "今天几号", "九月二十"]);
    }

    /// 正文里的冒号、空行都只是正文，不该被当成结构。
    #[test]
    fn a_colon_or_blank_line_inside_the_content_is_left_alone() {
        let context = context_of(&[("user", "他说：明天见\n\n后一句")]);
        let turns = decode_turns(&context).expect("应当解析成功");
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].content, "他说：明天见\n\n后一句");
    }

    /// 读不回来的、空回复、空上下文：各自进各自的计数。
    #[test]
    fn each_rejection_reason_is_counted_separately() {
        let (_, stats) = export_jsonl(&[
            sample("", "在的"),
            sample("系统: 你是谁", "在的"),
            sample("[]", "在的"),
            sample(&context_of(&[("user", "在吗")]), "   "),
            sample(&context_of(&[("user", "在吗")]), "在的"),
        ]);
        assert_eq!(stats.considered, 5);
        assert_eq!(stats.exported, 1, "只有最后一条能用");
        assert_eq!(
            stats.unparsable_context, 3,
            "空 context、不是 JSON、空数组各算一条"
        );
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
        let context = context_of(&[("user", "你好")]);
        let samples: Vec<DialogueSample> = (0..5)
            .map(|index| sample(&context, &format!("第 {index} 条")))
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
}
