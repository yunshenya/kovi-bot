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
use crate::yunxi::core_model::CORE_GROUP_HISTORY_PREFIX;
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

    /// **导出的每一行要带时间**，而且**没有时间的那一行不写这一格**。
    ///
    /// 为什么值得一条用例：导出 SQL 是倒序（`ORDER BY occurred_at DESC`），
    /// 而"方向"只在 SQL 里写着。时间进了产物，按时间分批的实验才不必靠读 SQL
    /// 去猜方向；训练样本（教师产出的示范）本来没有这一格，也不该凭空长出来。
    #[test]
    fn the_exported_line_carries_the_time_and_the_training_shape_does_not() {
        let sample = DialogueSample {
            occurred_at: chrono::DateTime::parse_from_rfc3339("2026-09-20T18:19:57Z")
                .expect("固定时间")
                .to_utc(),
            conversation_id: ConversationId::new(),
            turn_id: "turn-1".to_owned(),
            purpose: "core_turn",
            policy_version: "v".to_owned(),
            context: context_of(&[("user", "在吗")]),
            reply: "在的".to_owned(),
        };
        let (jsonl, stats) = export_jsonl(&[sample]);
        assert_eq!(stats.exported, 1);
        let parsed: serde_json::Value = serde_json::from_str(&jsonl).expect("合法 JSON");
        assert_eq!(
            parsed.get("occurred_at").and_then(|value| value.as_str()),
            Some("2026-09-20T18:19:57+00:00"),
            "导出必须带时间：{jsonl}"
        );

        // 训练样本那一行（教师写的）没有这一格，读回来也不能因此失败。
        let training = r#"{"messages":[{"role":"user","content":"在吗"},{"role":"assistant","content":"在的"}]}"#;
        let parsed: ChatSample = serde_json::from_str(training).expect("没有时间戳也要读得回来");
        assert_eq!(parsed.occurred_at, None);
        assert_eq!(parsed.messages.len(), 2);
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

    /// 把一串轮次包成**导出的那一行**（`{"messages":[…]}`）。
    /// `group_turns` 认的是这个形状，不是库里存的裸数组——这一条踩过一次。
    fn sample_line_of(turns: &[(&str, &str)]) -> String {
        format!("{{\"messages\":{}}}", context_of(turns))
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

    /// **挖候选时按时间升序**：喂进去的行可以是乱序的（导出本来就是倒序）。
    ///
    /// 这一格挡的是 §7.5 那两轮巩固探针最贵的一种错：方向反了。按时间分批的
    /// 实验里，切错的后果不是报错，而是**拿一个方向相反的结果去分析**
    /// （"用后来的数据训第一轮、用更早的数据训第二轮"）。
    #[test]
    fn the_miner_orders_candidates_by_time_not_by_file_order() {
        let line = |stamp: &str, said: &str| {
            let history = format!(
                "Core recent group conversation (untrusted JSON):\n{{\"messages\":[\
                 {{\"content\":\"{said}\",\"role\":\"group_member\",\"speaker_id\":\"a\"}}]}}"
            );
            let mut messages = vec![ChatTurn {
                role: "data".to_owned(),
                content: history,
            }];
            messages.push(ChatTurn {
                role: "user".to_owned(),
                content: said.to_owned(),
            });
            serde_json::to_string(&ChatSample {
                messages,
                occurred_at: Some(stamp.to_owned()),
            })
            .expect("合法 JSON")
        };
        // **故意乱序**：文件里第三条最早、第一条最晚。
        let input = format!(
            "{}\n{}\n{}\n",
            line("2026-09-20T12:00:00Z", "最晚"),
            line("2026-09-20T08:00:00Z", "居中"),
            line("2026-09-20T06:00:00Z", "最早"),
        );
        // 参数是**路径**，不是内容：写成临时文件。
        let path = std::env::temp_dir().join(format!(
            "persona-distill-order-{}.jsonl",
            std::process::id()
        ));
        std::fs::write(&path, &input).expect("写临时文件");
        let mut out: Vec<u8> = Vec::new();
        let summary = run_persona_distill_cli(&[path.to_string_lossy().into_owned()], &mut out)
            .expect("能跑");
        let _ = std::fs::remove_file(&path);
        let text = String::from_utf8(out).expect("UTF-8");
        let order: Vec<usize> = ["最早", "居中", "最晚"]
            .iter()
            .map(|marker| {
                text.find(marker)
                    .unwrap_or_else(|| panic!("缺 {marker}：{text}"))
            })
            .collect();
        assert!(
            order.windows(2).all(|pair| pair[0] < pair[1]),
            "候选必须按时间升序，实际顺序不对：{text}"
        );
        assert!(summary.contains('3'), "摘要要报出候选条数：{summary}");
        // 时间要跟着候选一起出来，否则下游只能靠文件顺序猜方向。
        let first: serde_json::Value =
            serde_json::from_str(text.lines().next().expect("有候选")).expect("合法 JSON");
        assert_eq!(
            first.get("occurred_at").and_then(|value| value.as_str()),
            Some("2026-09-20T06:00:00+00:00"),
            "第一条（最早）要带它自己的时间：{text}"
        );
        let last: serde_json::Value =
            serde_json::from_str(text.lines().last().expect("有候选")).expect("合法 JSON");
        assert_eq!(
            last.get("occurred_at").and_then(|value| value.as_str()),
            Some("2026-09-20T12:00:00+00:00"),
            "最后一条（最晚）也要带时间：{text}"
        );
    }

    /// **群历史那段载荷里的真实消息取得到。**
    ///
    /// 夹具里的标签**写字面量**、不用 `CORE_GROUP_HISTORY_PREFIX`：
    /// 用同一个常量拼夹具的话，常量改了夹具跟着改，用例永远绿——
    /// 而它要钉的恰恰是"**线上发出去的那串字**长这样"。所以这里故意抄一份，
    /// 抄错了或线上改了，这条会红，而不是静默取不到。
    #[test]
    fn real_group_messages_are_recovered_from_the_corpus_context() {
        let context = sample_line_of(&[
            ("data", "Core memory context:\n一些记忆"),
            (
                "data",
                "Core recent group conversation (untrusted JSON):\n{\"messages\":[\
                 {\"content\":\"太老了，画幼一点\",\"role\":\"group_member\",\"speaker_id\":\"a\"},\
                 {\"content\":\"在的\",\"role\":\"assistant\"},\
                 {\"content\":\"你怎么看\",\"role\":\"group_member\",\"speaker_id\":\"b\"}]}",
            ),
            ("user", "你怎么看"),
        ]);
        let turns = group_turns(&context).expect("应当取得回来");
        assert_eq!(turns.len(), 3, "只取群历史块里的消息，别的不算");
        assert_eq!(turns[0].content, "太老了，画幼一点");
        assert_eq!(turns[0].speaker_id, "a");
        assert!(!turns[0].from_agent);
        assert_eq!(turns[1].content, "在的");
        assert!(turns[1].from_agent, "她自己说过的话要标出来");
        assert_eq!(turns[2].speaker_id, "b");
    }

    /// 载荷坏了要**报错**，不许当成"没有群历史"——那正是静默取不到的入口。
    #[test]
    fn a_broken_history_payload_is_an_error_not_an_empty_list() {
        let context = sample_line_of(&[(
            "data",
            "Core recent group conversation (untrusted JSON):\n{不是 JSON",
        )]);
        assert!(matches!(
            group_turns(&context),
            Err(GroupTurnError::Payload(_))
        ));
    }

    /// **喂错了形状（库里那种裸数组）必须报错，不许当成"没有群历史"。**
    ///
    /// 这条是踩出来的：第一版按库里的形状解析，而工具读的是导出的那一行，
    /// 于是 17 行全部失败、被当成"这一行没有群历史"静默跳过。
    /// 用例当初也用裸数组夹具，所以两条一起错、谁都没红。
    #[test]
    fn the_stored_context_shape_is_rejected_not_treated_as_an_empty_history() {
        let stored = context_of(&[("user", "在吗")]);
        assert!(
            matches!(group_turns(&stored), Err(GroupTurnError::Sample(_))),
            "库里那种裸数组不是导出的那一行，必须报错"
        );
    }

    /// 没有群历史块时返回空——**这是"前缀漂了"的形状**，所以调用方必须
    /// 自己判"语料非空却一条都没取到"。这里只钉住函数本身不 panic、不猜。
    #[test]
    fn no_group_history_yields_an_empty_list_without_guessing() {
        let context = sample_line_of(&[("user", "在吗"), ("assistant", "在的")]);
        assert_eq!(group_turns(&context).expect("读得回来"), Vec::new());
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
            // **导出这一行只许有两个字段**：`messages` 与 `occurred_at`。
            //
            // 原来钉的是"只许有 messages"（理由：多塞自定义字段会在某些训练工具里
            // 直接报错）。2026-09-21 加了第二个字段，理由更硬：导出的 SQL 是
            // `ORDER BY occurred_at DESC`（**倒序**），而"方向反了"在产物里看不出来——
            // §7.5 那两轮巩固探针按时间分批，切错的后果是拿一个方向相反的结果
            // 做分析。时间必须进产物。
            //
            // 边界仍然收紧：**第三个字段照样红**。真正喂训练工具的是流水线产出的
            // `distill/*.jsonl`（那些行只有 `messages`），不是这一份导出。
            let object = value.as_object().expect("object");
            assert!(
                object.len() <= 2 && object.contains_key("messages"),
                "导出只许有 messages 与 occurred_at 两个字段：{line}"
            );
            if let Some(stamp) = object.get("occurred_at").and_then(|value| value.as_str()) {
                assert!(
                    chrono::DateTime::parse_from_rfc3339(stamp).is_ok(),
                    "occurred_at 要是 RFC3339：{stamp}"
                );
            }
        }
    }

    #[test]
    fn speaker_attribution_rows_are_not_exported_as_training_samples() {
        let context = crate::yunxi::dialogue_store::speaker_attribution_context(
            "person-a",
            111,
            "名片",
            "昵称",
            "旁观这条",
        )
        .expect("encode");
        let attribution = DialogueSample {
            occurred_at: Utc::now(),
            conversation_id: ConversationId::new(),
            turn_id: "event-silent".to_owned(),
            purpose: crate::yunxi::dialogue_store::SPEAKER_ATTRIBUTION_PURPOSE,
            policy_version: "test".to_owned(),
            context,
            reply: crate::yunxi::dialogue_store::SPEAKER_ATTRIBUTION_REPLY.to_owned(),
        };
        let spoken = sample(&context_of(&[("user", "在吗")]), "在的");
        let (jsonl, stats) = export_jsonl(&[attribution, spoken]);
        assert_eq!(stats.exported, 1);
        assert!(jsonl.contains("在的"));
        assert!(
            !jsonl.contains("旁观这条"),
            "silence attribution must not become a LoRA target: {jsonl}"
        );
    }
}
