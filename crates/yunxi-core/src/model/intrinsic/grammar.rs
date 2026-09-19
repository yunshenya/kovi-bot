//! 本体模型的**受约束决策语言**。
//!
//! # 为什么是受约束解码，而不是"让模型把结构写对"
//!
//! 让模型自由生成结构化文本、再写解析器去猜，是明令禁止的做法：格式约束会削弱
//! 推理能力，而且解析失败只能靠正则硬猜或多轮重试堆砌。允许的是**服务端强制的
//! 受约束解码**——由这一侧保证输出合法，而不是指望模型自觉。
//!
//! 这里提供两半，缺一不可：
//!
//! 1. [`DecisionGrammar`]：一个字符级状态机，说清楚"这个决策语言里，下一个字符
//!    允许是什么"。它同时也是**合法性判据**：`feed` 返回 false 就是这条路已经死了。
//! 2. 采样侧的"取分数最高、且仍在语法里的 token"。贪心解码下，这与
//!    "把 logits 掩码后再 argmax"是同一件事——被掩掉的 token 分数视作负无穷，
//!    剩下的第 argmax 个就是分数最高且合法的那个。
//!
//! # 语言形状：扁平、行式、字段少
//!
//! ```text
//! 说
//! 文本：好呀，我在。
//! 工具：read_file
//! 目标：把作业问清楚
//! 预期：对方回一条消息
//! ```
//!
//! 第一行必须是 `说` / `等` / `沉默` 之一；其后每一行是 `字段：值`，顺序自由、
//! 每个字段至多一次。没有嵌套，也不回传大段文本再要求转格式——正文就是正文，
//! 只有它可以长。

use crate::executive::plan::DecisionDisposition;

/// 决策行：这一轮她决定怎么办。
const DECISION_SPEAK: &str = "说";
const DECISION_WAIT: &str = "等";
const DECISION_SILENCE: &str = "沉默";
const DECISION_KEYWORDS: [&str; 3] = [DECISION_SPEAK, DECISION_WAIT, DECISION_SILENCE];

/// 字段行的前缀。
const FIELD_TEXT: &str = "文本：";
const FIELD_REASON: &str = "理由：";
const FIELD_TOOL: &str = "工具：";
const FIELD_GOAL: &str = "目标：";

/// `说` 之后允许出现的字段。
///
/// `预期：` 暂时不在里面：Core 的 `PlanExpectation` 要的是**事件类型 + 时限**，
/// 不是一句话。让它收自由文本等于收一个没有读者的字段——那正是这一轮在清的东西。
/// 等它的取值空间能受约束地表达出来，再加回来。
const REPLY_FIELDS: [Field; 3] = [Field::Text, Field::Tool, Field::Goal];
/// `等` / `沉默` 之后只允许一条理由。
const SILENT_FIELDS: [Field; 1] = [Field::Reason];

/// 自由文本字段的字符上限（正文、理由、目标、预期）。
pub const MAX_FREE_FIELD_CHARS: usize = 512;
/// 工具名的字符上限。
pub const MAX_TOOL_NAME_CHARS: usize = 64;

/// 一个字段行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Text,
    Reason,
    Tool,
    Goal,
}

impl Field {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Text => FIELD_TEXT,
            Self::Reason => FIELD_REASON,
            Self::Tool => FIELD_TOOL,
            Self::Goal => FIELD_GOAL,
        }
    }

    const fn limit(self) -> usize {
        match self {
            Self::Tool => MAX_TOOL_NAME_CHARS,
            _ => MAX_FREE_FIELD_CHARS,
        }
    }
}

/// 语法接受之后得到的**类型化决策草稿**。
///
/// 它还不是 [`crate::DecisionPlan`]：语法只保证形状合法；语义（正文非空、
/// 工具名在本轮能力清单里、目标的长度与内容在界内）由后端映射时再校验一遍。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecisionDraft {
    pub disposition: Option<DecisionDisposition>,
    pub text: Option<String>,
    pub reason: Option<String>,
    pub tool: Option<String>,
    pub goal: Option<String>,
}

/// 决策语言的字符级状态机。
///
/// 它同时是判据与生成约束：`feed` 回答"这个字符还合法吗"，
/// [`Self::is_complete`] 回答"停在这里算不算一个完整决策"。
#[derive(Debug, Clone, Default)]
pub struct DecisionGrammar {
    disposition: Option<DecisionDisposition>,
    /// 当前这一行已经读到的内容（含已匹配的字段前缀）。
    line: String,
    /// 当前行的字段：前缀被完整匹配上之后定下来，此后整行剩余部分是自由文本。
    matched: Option<Field>,
    consumed: Vec<Field>,
    text: Option<String>,
    reason: Option<String>,
    tool: Option<String>,
    goal: Option<String>,
    dead: bool,
}

impl DecisionGrammar {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 停在这里算不算一个完整决策：决策行已经定下，且没有停在半行上。
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.dead && self.disposition.is_some() && self.line.is_empty()
    }

    /// 吃进一个字符。返回它是否合法——`false` 表示这个字符让整条输出作废。
    pub fn feed(&mut self, character: char) -> bool {
        if self.dead {
            return false;
        }
        match character {
            '\n' => self.end_line(),
            // CRLF：`\r` 不参与语法。
            '\r' => true,
            _ => self.push(character),
        }
    }

    fn push(&mut self, character: char) -> bool {
        if let Some(field) = self.matched {
            // 自由文本部分：只受长度限制（算上已匹配的前缀）。
            if self.line.chars().count() >= field.limit() + field.prefix().chars().count() {
                self.dead = true;
                return false;
            }
            self.line.push(character);
            return true;
        }
        self.line.push(character);
        if self.disposition.is_none() {
            // 第一行必须是决策关键词的前缀。
            let alive = DECISION_KEYWORDS
                .iter()
                .any(|keyword| keyword.starts_with(&self.line));
            if !alive {
                self.dead = true;
            }
            return alive;
        }
        // 其余行：必须是某个**当前允许的**字段前缀的前缀，或已经超过它。
        let is_prefix = self
            .allowed_fields()
            .any(|field| field.prefix().starts_with(&self.line));
        if is_prefix {
            return true;
        }
        let matched = self
            .allowed_fields()
            .find(|field| self.line.starts_with(field.prefix()));
        match matched {
            Some(field) => {
                self.matched = Some(field);
                true
            }
            None => {
                self.dead = true;
                false
            }
        }
    }

    /// 把整段文本喂进来，返回这一路是否一直合法。
    pub fn feed_str(&mut self, text: &str) -> bool {
        for character in text.chars() {
            if !self.feed(character) {
                return false;
            }
        }
        !self.dead
    }

    /// 生成结束时收尾：把没有换行结尾的最后一行按"行结束"处理。
    ///
    /// 模型常常直接给 EOS 而不是补一个换行。把这一行丢掉会让最后一条字段
    /// 凭空消失，按行结束处理才符合"它已经把这一行写完了"的本意。
    pub fn settle(&mut self) -> bool {
        if self.dead {
            return false;
        }
        if self.line.is_empty() {
            return true;
        }
        self.end_line()
    }

    /// 解析成决策草稿；非法或不完整都返回 `None`（fail-closed）。
    #[must_use]
    pub fn finish(&self) -> Option<DecisionDraft> {
        if !self.is_complete() {
            return None;
        }
        Some(DecisionDraft {
            disposition: self.disposition,
            text: self.text.clone(),
            reason: self.reason.clone(),
            tool: self.tool.clone(),
            goal: self.goal.clone(),
        })
    }

    /// 当前状态下还允许出现的字段行。
    fn allowed_fields(&self) -> impl Iterator<Item = Field> + '_ {
        let candidates: &[Field] = match self.disposition {
            // 决策行还没定下时，不允许任何字段行。
            None => &[],
            Some(DecisionDisposition::Reply) => &REPLY_FIELDS,
            // `等`（`Defer`）与 `沉默` 都只带一条理由。
            Some(_) => &SILENT_FIELDS,
        };
        candidates
            .iter()
            .copied()
            .filter(|field| !self.consumed.contains(field))
    }

    fn end_line(&mut self) -> bool {
        if self.line.is_empty() {
            // 空行不提供任何信息，只给模型一次用空白混过结构的机会。
            self.dead = true;
            return false;
        }
        let line = std::mem::take(&mut self.line);
        if self.disposition.is_none() {
            let disposition = match line.as_str() {
                DECISION_SPEAK => DecisionDisposition::Reply,
                // `等` 用 Core 已有的 `Defer`，不是把它压成沉默：
                // "她在等一件事"与"她不想说"是两种状态，压平了就再也分不出来。
                DECISION_WAIT => DecisionDisposition::Defer,
                DECISION_SILENCE => DecisionDisposition::Silent,
                _ => {
                    self.dead = true;
                    return false;
                }
            };
            self.disposition = Some(disposition);
            return true;
        }
        let Some(field) = self.matched.take() else {
            self.dead = true;
            return false;
        };
        let Some(value) = line.strip_prefix(field.prefix()) else {
            self.dead = true;
            return false;
        };
        let value = value.trim().to_owned();
        match field {
            Field::Text => self.text = Some(value),
            Field::Reason => self.reason = Some(value),
            Field::Tool => {
                if value.is_empty() || !value.chars().all(is_tool_name_char) {
                    self.dead = true;
                    return false;
                }
                self.tool = Some(value);
            }
            Field::Goal => self.goal = Some(value),
        }
        self.consumed.push(field);
        true
    }
}

/// 工具名允许的字符：宿主声明的是标识符，不是一句话。
fn is_tool_name_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-' | ':')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<DecisionDraft> {
        let mut grammar = DecisionGrammar::new();
        assert!(grammar.feed_str(text), "这一路本该合法：{text}");
        assert!(grammar.settle());
        grammar.finish()
    }

    #[test]
    fn a_full_speak_decision_parses_into_typed_fields() {
        let draft = parse("说\n文本：好呀，我在。\n工具：read_file\n目标：把作业问清楚\n")
            .expect("完整决策应当解析出来");
        assert_eq!(draft.disposition, Some(DecisionDisposition::Reply));
        assert_eq!(draft.text.as_deref(), Some("好呀，我在。"));
        assert_eq!(draft.tool.as_deref(), Some("read_file"));
        assert_eq!(draft.goal.as_deref(), Some("把作业问清楚"));
    }

    #[test]
    fn waiting_and_silence_are_two_different_dispositions_with_a_reason() {
        let waiting = parse("等\n理由：在等对方把话说完\n").expect("等待应当解析出来");
        assert_eq!(waiting.disposition, Some(DecisionDisposition::Defer));
        assert_eq!(waiting.reason.as_deref(), Some("在等对方把话说完"));

        let silent = parse("沉默\n理由：这话不是冲我来的\n").expect("沉默应当解析出来");
        assert_eq!(silent.disposition, Some(DecisionDisposition::Silent));
    }

    /// 决策行必须**恰好**是三个关键词之一。
    #[test]
    fn an_unknown_decision_line_kills_the_path() {
        let mut grammar = DecisionGrammar::new();
        assert!(!grammar.feed_str("说话\n"), "「说话」不是决策关键词");
        assert!(grammar.finish().is_none());
    }

    /// 字段必须属于当前决策允许的那一组。
    #[test]
    fn a_field_outside_the_allowed_set_kills_the_path() {
        // 沉默不能带正文。
        let mut silent = DecisionGrammar::new();
        assert!(silent.feed_str("沉默\n"));
        assert!(!silent.feed_str("文本：我不想说\n"));

        // 空行不给模型用空白混过结构的机会。
        let mut blank = DecisionGrammar::new();
        assert!(blank.feed_str("说\n"));
        assert!(!blank.feed_str("\n"));
    }

    /// 同一字段重复出现也算非法：它没有"取哪一次"的答案。
    #[test]
    fn repeating_a_single_valued_field_kills_the_path() {
        let mut grammar = DecisionGrammar::new();
        assert!(grammar.feed_str("说\n文本：第一句\n"));
        assert!(!grammar.feed_str("文本：第二句\n"));
    }

    /// 工具名是标识符，不是一句话。
    #[test]
    fn a_tool_name_outside_the_identifier_charset_kills_the_path() {
        let mut grammar = DecisionGrammar::new();
        assert!(grammar.feed_str("说\n文本：好\n"));
        assert!(!grammar.feed_str("工具：读 文件\n"));
    }

    /// 停在半行上不算完整决策——fail-closed，不猜。
    #[test]
    fn stopping_mid_line_is_not_a_complete_decision() {
        let mut grammar = DecisionGrammar::new();
        assert!(grammar.feed_str("说\n文本：还没写完"));
        assert!(!grammar.is_complete());
        assert!(grammar.finish().is_none());
    }

    /// 模型常常直接给 EOS 而不补换行：收尾要把最后一行算进去。
    #[test]
    fn settling_commits_a_trailing_line_without_a_newline() {
        let mut grammar = DecisionGrammar::new();
        assert!(grammar.feed_str("说\n文本：好呀"));
        assert!(grammar.settle());
        assert!(grammar.is_complete());
        let draft = grammar.finish().expect("收尾之后应当完整");
        assert_eq!(draft.text.as_deref(), Some("好呀"));
    }

    /// 决策行单独一行就是完整决策：不带字段的沉默是合法的。
    #[test]
    fn a_decision_line_alone_is_complete() {
        let draft = parse("沉默\n").expect("光一条决策行应当完整");
        assert_eq!(draft.disposition, Some(DecisionDisposition::Silent));
        assert_eq!(draft.text, None);
    }

    /// 自由文本字段有长度上限，超了就死了——不能靠一条长正文撑爆上下文。
    #[test]
    fn a_free_field_beyond_its_bound_kills_the_path() {
        let mut grammar = DecisionGrammar::new();
        assert!(grammar.feed_str("说\n文本："));
        let long = "字".repeat(MAX_FREE_FIELD_CHARS + 1);
        assert!(!grammar.feed_str(&long));
    }
}
