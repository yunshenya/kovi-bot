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

/// 旧 Core 回合在群历史 `data` 块前写的前缀。语料里要按这个前缀把它认出来再丢掉。
const CORE_GROUP_HISTORY_PREFIX: &str = "Core recent group conversation (untrusted JSON):\n";

use serde::{Deserialize, Serialize};

/// 一轮对话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatTurn {
    pub(crate) role: String,
    pub content: String,
}

/// 一条样本的导出结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatSample {
    pub(crate) messages: Vec<ChatTurn>,
    /// 这一轮发生的时间（RFC3339）。**导出时有，训练集里没有**。
    ///
    /// # 为什么必须写进导出
    ///
    /// 导出的 SQL 是 `ORDER BY occurred_at DESC`——**倒序**。于是任何一个按时间
    /// 分批的实验（例如 §7.5 那两轮巩固探针）都要先知道"这个方向是反的"，
    /// 而这件事**只在 SQL 里写着，产物里看不见**。看不见的约定等于没有：
    /// 下一个人（或下一轮的我）会理所当然地当成升序，把"用后来的数据训第一轮、
    /// 用更早的数据训第二轮"当成"两轮积累"跑完，然后拿着一个方向相反的结果分析。
    ///
    /// 所以把时间写进每一行，再由挖候选那一步**按它升序排**（见
    /// [`run_persona_distill_cli`]）。没有这一列的老文件按原样处理，
    /// 并在 stderr 上说一句"顺序未知"——不猜。
    ///
    /// `skip_serializing_if` 让**训练样本**（教师产出的示范）不带它：
    /// 那些行由 python 写，形状是 `{"messages": […]}`，这一格本来就没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) occurred_at: Option<String>,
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

/// 语料里取回的一条**真实群消息**。
///
/// `pub` 而不是 `pub(crate)`：唯一的调用方是同一个包里的 `persona-distill`
/// 那个 bin，而**bin 是独立 crate**，看不见 `pub(crate)`。
///
/// `speaker_id` 是平台无关的不透明标识（宿主给的），只用来区分发言者。
/// **不取 `speaker_qq`**：蒸馏样本里不需要号码，而"号码进不进训练集"是另一个
/// 需要单独拍板的问题（§9.23 只证明了消息正文取得到，没证明号码该进去）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupTurn {
    pub speaker_id: String,
    pub content: String,
    /// 这条是不是"她自己说过的话"（宿主在摘要里用 `assistant` 区分）。
    pub from_agent: bool,
}

/// 从一轮语料上下文里取回**真实群消息**（计划 §9.23）。
///
/// # 为什么从语料里挖，而不是查库
///
/// 真机上没有单独存群消息的表（§9.22 把库翻了一遍）：对话正文是**故意不存**的。
/// 但群历史被**渲染进了语料的 `data` 块**里，所以真实用户的话一直在采、
/// 一直在库里，只是以渲染形式躺着。这个函数就是把那一步取出来。
///
/// # 它认识什么、不认识什么
///
/// 只认 [`CORE_GROUP_HISTORY_PREFIX`] 开头的 `data` 块，块里是
/// `{"messages":[{"role","speaker_id","content"}, …]}`。**取不到就返回空**——
/// 不猜、不从别的地方凑。前缀改了而这里没跟着改的话，结果是**静默取不到**，
/// 所以调用方（`persona-distill`）必须在"语料非空但一条都取不到"时报错，
/// 不许安静地输出空集。
/// `sample_line` 是**导出的那一行**（`{"messages":[…]}`），不是库里存的
/// `context` 原文——两者形状不同，这个函数只认前者。**这一条是踩出来的**：
/// 第一版按库里的形状解析，于是 17 行全部解析失败、被当成"这一行没有群历史"
/// 静默跳过；最后是靠 `run_persona_distill_cli` 那句"样本非空却一条没取到"
/// 的兜底报错才发现的（本该在写用例时就分清——用例当初用的是裸数组夹具）。
pub fn group_turns(sample_line: &str) -> Result<Vec<GroupTurn>, GroupTurnError> {
    let sample: ChatSample = serde_json::from_str(sample_line)
        .map_err(|error| GroupTurnError::Sample(error.to_string()))?;
    let mut out = Vec::new();
    for turn in sample.messages {
        if turn.role != "data" {
            continue;
        }
        let Some(payload) = turn.content.strip_prefix(CORE_GROUP_HISTORY_PREFIX) else {
            continue;
        };
        let parsed: serde_json::Value = serde_json::from_str(payload.trim())
            .map_err(|error| GroupTurnError::Payload(error.to_string()))?;
        let Some(messages) = parsed.get("messages").and_then(|value| value.as_array()) else {
            continue;
        };
        for message in messages {
            let Some(content) = message.get("content").and_then(|value| value.as_str()) else {
                continue;
            };
            if content.trim().is_empty() {
                continue;
            }
            let from_agent =
                message.get("role").and_then(|value| value.as_str()) == Some("assistant");
            let speaker_id = message
                .get("speaker_id")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned();
            out.push(GroupTurn {
                speaker_id,
                content: content.to_owned(),
                from_agent,
            });
        }
    }
    Ok(out)
}

/// [`group_turns`] 失败的原因。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GroupTurnError {
    #[error("这一行不是导出的样本形状（`{{}}messages{{}}` 那种）：{0}")]
    Sample(String),
    // 装成字符串而不是持 `serde_json::Error`：后者既不 `Clone` 也不 `PartialEq`，
    // 而这里的错误**要能比较**——用例断言的正是"这一种失败"。
    #[error("群历史那段载荷不是合法 JSON：{0}")]
    Payload(String),
}

/// 从语料里挖出**蒸馏候选**（`persona-distill` 那个 bin 的全部逻辑）。
///
/// 计划 §9.20 量出：靠"等她说话"攒不出人格 LoRA 要的示范量
/// （17 条样本、回复共 1281 字节）。用户拍板走**离线蒸馏**：
/// 用教师模型在真实上下文上按人格生成回复，再拿它训学生。
/// 而"真实上下文从哪来"的答案在 §9.23——**它一直在语料里**：
/// 群历史被渲染进了 `data` 块，里面是货真价实的群消息。这个函数把它取出来，
/// **不重新采集、不碰生产库**。
///
/// # 不许安静地输出空集
///
/// 取消息靠认一个前缀（[`CORE_GROUP_HISTORY_PREFIX`]）。那是**线上协议**，
/// 改了而这里没跟着改的话，结果是"一条都取不到"——看起来跟"这批语料里没有
/// 群历史"一模一样。所以只要**读进来的样本非空、却一条消息都没取到**，
/// 这里就报错，不许输出一份空文件让人以为一切正常。
///
/// 返回给人看的一行汇总；候选写在 `out` 里。
pub fn run_persona_distill_cli(
    args: &[String],
    out: &mut dyn std::io::Write,
) -> anyhow::Result<String> {
    use std::io::BufRead;
    let mut min_turns = 1usize;
    let mut path: Option<&str> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--min-turns" => {
                index += 1;
                let raw = args
                    .get(index)
                    .ok_or_else(|| anyhow::anyhow!("--min-turns 需要一个数字"))?;
                min_turns = raw
                    .parse()
                    .map_err(|error| anyhow::anyhow!("--min-turns 不是数字（{raw}）：{error}"))?;
            }
            other => path = Some(other),
        }
        index += 1;
    }
    let path =
        path.ok_or_else(|| anyhow::anyhow!("用法: persona-distill <语料.jsonl> [--min-turns N]"))?;

    let file =
        std::fs::File::open(path).map_err(|error| anyhow::anyhow!("打不开 {path}：{error}"))?;
    let mut samples = 0usize;
    let mut messages = 0usize;
    let mut unreadable = 0usize;
    let mut first_error: Option<String> = None;
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut candidates: Vec<(Option<chrono::DateTime<chrono::Utc>>, Vec<GroupTurn>)> = Vec::new();
    // **先按时间升序**，再挖候选。
    //
    // 导出的 SQL 是 `ORDER BY occurred_at DESC`（倒序），所以"文件顺序"是
    // **新到旧**。任何按时间分批的实验（§7.5 那两轮巩固探针就是）都要按
    // 旧到新切，而"方向反了"在产物里看不出来——切错的后果是拿"用后来的数据
    // 训第一轮、用更早的数据训第二轮"当积累实验，然后分析一个方向相反的结果。
    //
    // 时间戳缺失（老文件）时**按原样处理并在 stderr 上说一句**：不猜。
    // 记住行号是为了让"去重时保留最早出现的那一条"在排序后仍然成立。
    let mut ordered: Vec<(Option<chrono::DateTime<chrono::Utc>>, usize, String)> = Vec::new();
    for (index, line) in std::io::BufReader::new(file).lines().enumerate() {
        let Ok(line) = line else { continue };
        if line.trim().is_empty() {
            continue;
        }
        let stamp = serde_json::from_str::<ChatSample>(&line)
            .ok()
            .and_then(|sample| sample.occurred_at)
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(&raw).ok())
            .map(|parsed| parsed.to_utc());
        ordered.push((stamp, index, line));
    }
    let undated = ordered
        .iter()
        .filter(|(stamp, _, _)| stamp.is_none())
        .count();
    if undated > 0 {
        eprintln!(
            "有 {undated} 行没有时间戳（老格式）——**顺序按文件原样**，\
             这一批的先后关系不保证；要按时间做实验就先重新导出一次"
        );
    }
    // 没有时间戳的行排在有时间戳的后面（`None` 大于 `Some`），但**整体保持稳定**：
    // 同一时间戳按行号，缺时间戳的按原文件次序。
    ordered.sort_by_key(|(stamp, index, _)| (*stamp, *index));

    for (stamp, _, line) in ordered {
        samples += 1;
        // 单条读不回来不该让整批失败：那是"这一条语料有问题"，
        // 由语料门禁（`hygiene.dialogue_corpus_fresh`）负责报。
        // 但**要计数并报出来**——不报的话，"形状对不上"与"这批语料没有群历史"
        // 长得一模一样（第一版就是这么错的）。
        let turns = match group_turns(&line) {
            Ok(turns) => turns,
            Err(error) => {
                unreadable += 1;
                first_error.get_or_insert(error.to_string());
                continue;
            }
        };
        messages += turns.len();
        for candidate in distill_candidates(&turns, min_turns) {
            // 去重按**整段对话**：同一段历史在好多条样本里都出现过。
            let key = candidate
                .iter()
                .map(|turn| format!("{}|{}", turn.content, turn.from_agent))
                .collect::<Vec<_>>()
                .join("\u{1f}");
            if seen.insert(key) {
                candidates.push((stamp, candidate));
            }
        }
    }
    if unreadable > 0 {
        eprintln!(
            "有 {unreadable} 行读不回来（例：{}）",
            first_error.as_deref().unwrap_or("（没有留下原因）")
        );
    }
    if samples > 0 && messages == 0 {
        anyhow::bail!(
            "读进来 {samples} 条样本，却一条群消息都没取到——\
             这通常不是「这批语料没有群历史」，而是取消息认的那个前缀变了、\
             或者喂进来的不是导出的那一行（见 group_turns 的文档）。\
             先核对形状与前缀，再重跑。"
        );
    }
    for (stamp, candidate) in &candidates {
        let messages: Vec<serde_json::Value> = candidate
            .iter()
            .map(|turn| {
                serde_json::json!({
                    "role": if turn.from_agent { "assistant" } else { "user" },
                    "content": turn.content,
                })
            })
            .collect();
        // 时间跟着候选一起往下走：没有它，任何"按时间分批"的实验都只能靠
        // **文件顺序**猜方向，而那正是刚踩过的那个坑（导出是倒序）。
        // 教师那边把这一格原样带进示范，于是整条链路都能按时间排序。
        let mut line = serde_json::json!({ "messages": messages });
        if let Some(stamp) = stamp {
            line["occurred_at"] = serde_json::Value::String(stamp.to_rfc3339());
        }
        writeln!(out, "{line}")?;
    }
    Ok(format!(
        "样本 {samples} 条（{} 行读不回来）→ 群消息 {messages} 条 → 候选 {} 条（去重后）",
        unreadable,
        candidates.len()
    ))
}

/// 从一段群历史里切出候选：**每一条"她可能接的话"都算一个前缀**。
///
/// 只切到**用户说的那句**为止：她是接话的人，训练要学的是"接着这句话她怎么回"，
/// 所以候选的最后一条必须是**要接的那句**，不能是她自己刚说完的话。
fn distill_candidates(turns: &[GroupTurn], min_turns: usize) -> Vec<Vec<GroupTurn>> {
    let mut out = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        if turn.from_agent {
            continue;
        }
        let prefix = &turns[..=index];
        if prefix.len() < min_turns {
            continue;
        }
        out.push(prefix.to_vec());
    }
    out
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
        if sample.purpose != super::dialogue_store::CORE_TURN_PURPOSE {
            continue;
        }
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
        let json = serde_json::to_string(&ChatSample {
            messages,
            occurred_at: Some(sample.occurred_at.to_rfc3339()),
        });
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
