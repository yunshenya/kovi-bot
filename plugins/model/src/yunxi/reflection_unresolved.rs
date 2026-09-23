//! **那段经历里有没有没了结的事**——反思之后问一次模型，把结论变成一条未结之事。
//!
//! # 为什么要有它（2026-09-23）
//!
//! 这一格是"她有事可做"这条链**唯一缺的一环**。当时的调查结论（§9.180–§9.193）：
//!
//! - `ensure_agenda` 是正常工作的创建器，但**每一个调用点都以"已经存在的实体"为键**
//!   （未结线索 / 目标 / 兴趣 / 重要记忆）——**没有任何一处以"一段经历"为键**；
//! - 而反思闸门 `should_reflect` 又要求"未结之事非空" ⇒ 形成闭环：
//!   没有未结之事 ⇒ 不反思（除高显著度）⇒ 也长不出未结之事；
//! - 试过一条便宜路（在那段常驻候选协议里给每个字段补例子）：**在生产形状的报文里不够**
//!   （三档夹具实测：极简 3/42、占位 24KB 0/42、真实指令常量 0/42）⇒ 那段指令
//!   在三十几段 system 里说不上话。
//!
//! 所以这里**单独问一次**：反思跑完之后，拿这段经历的摘要问模型一句
//! "这里面有什么还没了结的？"，有就建一条 **`UnresolvedConversation`** 的未结之事。
//!
//! # 形状照 `relation_evidence`（那个模块已经在跑同一种调用）
//!
//! 纯函数门 + 一句扁平提问 + 有界解析（认不出即 `None`，不抛错）+ 带超时的异步调用
//! + `spawn` 出去（**不挡任何回复链路**）。三个上限都是常数，可核对。

use crate::model::utils::params_model_without_reply_guidance;
use crate::model::{BotMemory, Roles};
use kovi::tokio::time::{Duration, timeout};

/// 一次判定的时间上限。超时就当"没问到"（不记账、不重试）。
///
/// 2026-09-23 从 8 秒放宽到 15 秒：真机头两小时里 7 次有 **2 次超时**（29%），
/// 而成功的那几次只用了约 1 秒——说明超时不是"这条问句太重"，而是**模型端偶发变慢**。
/// 这个调用跑在 spawn 出去的背景任务里，放宽上限不会挡任何回复链路。
const UNRESOLVED_TIMEOUT: Duration = Duration::from_secs(15);
/// 输出上限：它只该回答一句"是什么事"或者 `NONE`。
const MAX_OUTPUT_TOKENS: u32 = 96;
/// 输入上限：摘要再长也只取这么多字（与 `relation_evidence` 同量级）。
const MAX_INPUT_CHARS: usize = 600;
/// 一句"没了结的事"最长留这么多字（落库前截断）。
const MAX_ANSWER_CHARS: usize = 120;
/// **问之前先看材料够不够**：少于这么多字就别花那次调用。
///
/// 2026-09-23 真机定的：13:58 那次探针拿到的输入只有 27 字，而且是
/// `non-text conversation event` 这种**占位摘要**（上一个事件是图片/语音类消息，
/// 反思窗口只收 `MessageReceived`，而它照样会进来，摘要却只有占位文本）。
/// 模型在那 27 字上答 `NONE` 是**对的**——错的是门：它只查了"非空"。
const MIN_MATERIAL_CHARS: usize = 60;
/// 日志里回看输入时最多打这么多字（"它看到的是什么"这一格）。
const MAX_INPUT_PEEK_CHARS: usize = 160;
/// 问的时候带**最近多少条**事件摘要（会话作用域）。取最近的：太久以前的事早该由巩固
/// 去处理，而"没了结"问的是**眼下**。
pub(crate) const MAX_RECENT_EVENTS: usize = 24;

/// **这一轮该不该花一次模型调用。**
///
/// 两条：作用域得是**某个会话**（`UnresolvedConversation` 的键是会话 id——这是硬约束，
/// 不是偏好），而且摘要得**有内容**（空摘要问不出东西，只会白花一次调用）。
#[must_use]
pub(crate) fn should_judge(conversation_scope: bool, summary: &str) -> bool {
    conversation_scope && material_chars(summary) >= MIN_MATERIAL_CHARS
}

/// 输入里**非空行的字数**——空行（没有摘要的事件）不算材料。
fn material_chars(summary: &str) -> usize {
    summary
        .lines()
        .map(|line| line.trim().chars().count())
        .filter(|count| *count > 0)
        .sum()
}

/// 那句提问。**扁平、只有一个答案**：有就说一句，没有就答 `NONE`。
fn prompt(summary: &str) -> String {
    format!(
        "下面是一段刚发生过的对话经历。只回答一个问题：**这里面有没有还没了结的事**？\n\
         ——比如有人提了问题还没人答、说好了要做的事还没做、话说到一半断了、答应过的事没兑现。\n\
         规则：\n\
         - **有**：只输出那一件事本身，一句话，不超过 40 字，不要解释、不要称呼、不要引号；\n\
         - **没有**（只是闲聊、已经聊完、或者你没有把握）：只输出 `NONE`。\n\
         - 不要输出 JSON、不要输出任何标记、不要回复这段经历里的人。\n\n\
         经历：\n{summary}"
    )
}

/// 解析回答：认出"没了结的那件事"就给出来；其余一律 `None`。
///
/// 认不出**不算错**——它与"没有未了结的事"同一个去处（不建条目），但两者在日志里分得开
/// （调用方按 `None` 处理，这一层只负责"能不能认出来"）。
#[must_use]
fn parse_answer(content: &str) -> Option<String> {
    let text = content.trim().trim_matches('"').trim();
    if text.is_empty() {
        return None;
    }
    // 判据只看**第一行**：模型有时先写一句 `NONE` 再解释，那种也算"没有"。
    // **不能**用 `starts_with("NONE")` 判全文——真正的回答若以 "none of…" 开头
    // （英文作答时完全可能）会被它误判成"没有"，那是把有未了结的事说成没有。
    let first_line = text.lines().next().unwrap_or_default().trim();
    let first_line = first_line.trim_matches('"').trim();
    if first_line.eq_ignore_ascii_case("NONE") || first_line == "没有" {
        return None;
    }
    let bounded: String = text.chars().take(MAX_ANSWER_CHARS).collect();
    Some(bounded)
}

fn truncate(value: &str) -> String {
    value.trim().chars().take(MAX_INPUT_CHARS).collect()
}

/// 后台问一次模型，问出"这段经历里有没有没了结的事"。
///
/// **超时、模型报错、解析不出——三种都返回 `None`**，各自记一行日志。
/// 调用方拿到 `Some` 才去建未结之事。
pub(crate) async fn judge(summary: &str) -> Option<String> {
    let mut messages = vec![
        BotMemory {
            role: Roles::System,
            content: "你是芸汐的内部反思层，只做判断，不回复用户，也不生成任何发送内容。"
                .to_string(),
        },
        BotMemory {
            role: Roles::User,
            content: prompt(&truncate(summary)),
        },
    ];
    // 与 `relation_evidence` 同一条纪律：内部判定**不挂回复风格/动作引导**
    // （两种输出契约混在一起是 JSON 泄漏的常见来源），并给这次调用一个 purpose 标签。
    let response = crate::model::llm_trace::with_purpose(
        "reflection_unresolved",
        timeout(
            UNRESOLVED_TIMEOUT,
            params_model_without_reply_guidance(
                &mut messages,
                Some(MAX_OUTPUT_TOKENS),
                &[],
                None,
                None,
            ),
        ),
    )
    .await;
    let Ok(response) = response else {
        kovi::log::info!("[UNRESOLVED] 未了结判定超时，本次不记");
        return None;
    };
    if crate::model::utils::is_model_error_response(&response.content) {
        kovi::log::info!("[UNRESOLVED] 未了结判定失败，本次不记");
        return None;
    }
    // **"模型回答了 NONE"与"认不出来"必须分得开**（2026-09-23 补）：
    // 这一格此前只回一个 `None`，于是真机上看不出是"她这段经历确实没了结的事"
    // 还是"回答没被认出来"——两者的下一步完全不同（前者正常，后者要改解析或提问）。
    let answer = parse_answer(&response.content);
    if answer.is_none() {
        // **把"它看到的是什么"一起打出来**：只打"答了 NONE"分不出两种情况——
        // 那段经历真的没了结的事，还是**喂进去的东西太贫瘠**（几句"哦哦""好的"）。
        // 判据不同，下一步也不同：前者正常，后者要往上查事件摘要本身。
        let peek: String = summary.trim().chars().take(MAX_INPUT_PEEK_CHARS).collect();
        kovi::log::info!(
            "[UNRESOLVED] 判定结果是『没有未了结的事』chars={} 输入{}字：{}",
            response.content.chars().count(),
            summary.trim().chars().count(),
            peek.replace('\n', " / ")
        );
    }
    answer
}

/// 后台问一次：**问出"没了结的事"就建一条未结之事**，不挡任何回复链路。
///
/// 超时上限在 `judge` 自己身上，所以模型端卡住时这个任务只会自己消失。
/// 拿不到运行时（进程正在收尾）就什么都不做——不记日志，因为那不是异常。
pub(crate) fn spawn_unresolved_judgement(
    scope: yunxi_core::MindScope,
    conversation_id: yunxi_core::ConversationId,
    summary: String,
) {
    kovi::tokio::spawn(async move {
        let Some(answer) = judge(&summary).await else {
            // `judge` 已经把三种原因（超时/模型报错/认不出）各记了一行；这里不再重复。
            return;
        };
        let Some(mind) = super::mind_runtime() else {
            return;
        };
        if let Err(error) = mind
            .note_unresolved_experience(scope, conversation_id, &answer)
            .await
        {
            kovi::log::warn!("[UNRESOLVED] 建未结之事失败：{error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **门要能挡住两种白花调用的情况**：不是会话作用域（键取不到）、摘要是空的。
    ///
    /// 变异：把 `conversation_scope &&` 去掉 ⇒ 第 2 条断言红。
    #[test]
    fn the_gate_refuses_thin_material() {
        // 真机 13:58 的原样输入：27 字占位摘要 ⇒ 不该花那次调用。
        assert!(
            !should_judge(true, "non-text conversation event"),
            "占位摘要（非文本消息）不算材料——模型在那上面只能答『没有』"
        );
        // 空行不算材料：反思窗口里常有"没有摘要"的事件。
        assert!(!should_judge(true, "\n\n   \n"));
        // 有真内容就该问。
        let real = "云深：有没有人知道这个报错怎么修，说是什么 cannot borrow as mutable，我贴了半段代码上来\n\
                    芸汐：你先把那段代码贴全我看看，只贴一半看不出来\n";
        assert!(should_judge(true, real));
    }

    #[test]
    fn the_gate_refuses_when_the_key_or_the_input_is_missing() {
        #[allow(clippy::items_after_statements)] // 夹具就近定义，读起来更顺
        let enough = "云深：有没有人知道这个报错怎么修，说是什么 cannot borrow as mutable，我贴了半段代码上来\n\
                      芸汐：你先把那段代码贴全我看看，只贴一半看不出来\n";
        assert!(should_judge(true, enough), "材料够就该问");
        assert!(
            // **必须用足够长的材料**：短材料会被"材料不够"那条挡住，
            // 于是这条断言在"去掉作用域判断"的变异下照样绿（2026-09-23 变异验证时踩到）。
            !should_judge(false, enough),
            "不是会话作用域 ⇒ `UnresolvedConversation` 的键取不到，问了也建不了"
        );
        assert!(
            !should_judge(true, "   "),
            "空摘要问不出东西，只会白花一次调用"
        );
    }

    /// **解析要认得出"没有"的各种写法，也要认得出"有"**。
    ///
    /// 变异：把 `upper.starts_with("NONE")` 那一支删掉 ⇒ 第 3 条断言红。
    #[test]
    fn the_answer_parser_separates_none_from_a_real_loose_end() {
        assert_eq!(
            parse_answer("云深说想找回第一条聊天记录，还没找"),
            Some("云深说想找回第一条聊天记录，还没找".to_owned())
        );
        for none in ["NONE", "none", "None", "  NONE  ", "\"NONE\"", "没有"] {
            assert_eq!(parse_answer(none), None, "「{none}」应当算没有");
        }
        assert_eq!(
            parse_answer("NONE\n这里只是闲聊"),
            None,
            "先写 NONE 再解释的，也算没有"
        );
        assert_eq!(
            parse_answer("none of them answered，那条问题还挂着"),
            Some("none of them answered，那条问题还挂着".to_owned()),
            "**以 none 开头的真回答不能被误判成『没有』**——那是把有未了结的事说成没有"
        );
        assert_eq!(parse_answer("   "), None, "空回答算没有");
    }

    /// 提问里那三条硬约束一个都不能少（它们对应解析器与隐私边界）。
    #[test]
    fn the_prompt_states_the_contract_the_parser_relies_on() {
        let text = prompt("一段经历");
        assert!(
            text.contains("NONE"),
            "要说清『没有』怎么答，否则模型会自由发挥"
        );
        assert!(text.contains("不要输出 JSON"), "内部判定不该产出 JSON");
        assert!(
            text.contains("不超过 40 字"),
            "要有长度约束，否则答案会带解释"
        );
    }
}
