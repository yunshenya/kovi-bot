//! 本体模型的**受约束决策语言**。
//!
//! 决策草稿和工具契约默认可用；字符级生成语言及其测试要求 `local-inference`。
//!
//! # 为什么是受约束解码，而不是"让模型把结构写对"
//!
//! 让模型自由生成结构化文本、再写解析器去猜，是明令禁止的做法：格式约束会削弱
//! 推理能力，而且解析失败只能靠正则硬猜或多轮重试堆砌。允许的是**服务端强制的
//! 受约束解码**——由这一侧保证输出合法，而不是指望模型自觉。
//!
//! 这里提供两半，缺一不可：
//!
//! 1. `DecisionGrammar`：一个字符级状态机，说清楚"这个决策语言里，下一个字符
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

use crate::executive::arbiter::ToolParameter;
use crate::executive::plan::DecisionDisposition;

/// 决策行：这一轮她决定怎么办。
#[cfg(feature = "local-inference")]
const DECISION_SPEAK: &str = "说";
#[cfg(feature = "local-inference")]
const DECISION_WAIT: &str = "等";
#[cfg(feature = "local-inference")]
const DECISION_SILENCE: &str = "沉默";
#[cfg(feature = "local-inference")]
const DECISION_KEYWORDS: [&str; 3] = [DECISION_SPEAK, DECISION_WAIT, DECISION_SILENCE];

/// 字段行的前缀。
#[cfg(feature = "local-inference")]
const FIELD_TEXT: &str = "文本：";
#[cfg(feature = "local-inference")]
const FIELD_REASON: &str = "理由：";
#[cfg(feature = "local-inference")]
const FIELD_TOOL: &str = "工具：";
#[cfg(feature = "local-inference")]
const FIELD_GOAL: &str = "目标：";
#[cfg(feature = "local-inference")]
const FIELD_PARAM: &str = "参数：";

/// `说` 之后允许出现的字段。
///
/// `预期：` 暂时不在里面：Core 的 `PlanExpectation` 要的是**事件类型 + 时限**，
/// 不是一句话。让它收自由文本等于收一个没有读者的字段——那正是这一轮在清的东西。
/// 等它的取值空间能受约束地表达出来，再加回来。
#[cfg(feature = "local-inference")]
const REPLY_FIELDS: [Field; 3] = [Field::Text, Field::Tool, Field::Goal];
/// `等` / `沉默` 之后只允许一条理由。
#[cfg(feature = "local-inference")]
const SILENT_FIELDS: [Field; 1] = [Field::Reason];

/// 自由文本字段的字符上限（正文、理由、目标、预期）。
#[cfg(feature = "local-inference")]
pub const MAX_FREE_FIELD_CHARS: usize = 512;
/// 工具名的字符上限。
#[cfg(feature = "local-inference")]
pub const MAX_TOOL_NAME_CHARS: usize = 64;

/// 一条**受约束的生成语言**：说清楚"下一个字符还合不合法"，
/// 以及"停在这里算不算一个完整答案"。
///
/// 采样侧只需要这三件事就能把生成限制在语言之内；具体是决策语言还是
/// 一个只有两个取值的答案空间，对采样循环没有区别。
#[cfg(feature = "local-inference")]
pub trait TokenLanguage: Clone + Send {
    /// 吃进一段新文本。`false` 表示这条路已经非法。
    fn feed_str(&mut self, text: &str) -> bool;
    /// 停在这里算不算一个完整答案。
    fn is_complete(&self) -> bool;
    /// 生成结束时收尾；`false` 表示收不了尾。
    fn settle(&mut self) -> bool;
}

/// 一个**只有固定几个取值**的答案空间。
///
/// 分类这一类问题适合它：答案本来就那么几个，让模型自由发挥再由上层去猜
/// 它想说的是哪一个，是把可判定的问题变成不可判定的。这里直接把答案空间
/// 交给采样，写不出这几个取值之外的东西。
#[cfg(feature = "local-inference")]
#[derive(Debug, Clone, Default)]
pub struct AnswerSpace {
    options: Vec<String>,
    answer: String,
    dead: bool,
}

#[cfg(feature = "local-inference")]
impl AnswerSpace {
    #[must_use]
    pub fn new<I, S>(options: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            options: options.into_iter().map(Into::into).collect(),
            answer: String::new(),
            dead: false,
        }
    }
}

#[cfg(feature = "local-inference")]
impl TokenLanguage for AnswerSpace {
    fn feed_str(&mut self, text: &str) -> bool {
        for character in text.chars() {
            if self.dead {
                return false;
            }
            // 换行不是答案的一部分：模型习惯在答案后面补一个。
            if character == '\n' || character == '\r' {
                continue;
            }
            self.answer.push(character);
            if !self
                .options
                .iter()
                .any(|option| option.starts_with(&self.answer))
            {
                self.dead = true;
                return false;
            }
        }
        !self.dead
    }

    fn is_complete(&self) -> bool {
        !self.dead && self.options.contains(&self.answer)
    }

    fn settle(&mut self) -> bool {
        !self.dead
    }
}

#[cfg(feature = "local-inference")]
impl TokenLanguage for DecisionGrammar {
    fn feed_str(&mut self, text: &str) -> bool {
        Self::feed_str(self, text)
    }

    fn is_complete(&self) -> bool {
        Self::is_complete(self)
    }

    fn settle(&mut self) -> bool {
        Self::settle(self)
    }
}

/// 一个字段行。
#[cfg(feature = "local-inference")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Text,
    Reason,
    Tool,
    Goal,
    /// 工具的一个参数：`参数：name=value`。选了工具之后才允许出现。
    Param,
}

#[cfg(feature = "local-inference")]
impl Field {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Text => FIELD_TEXT,
            Self::Reason => FIELD_REASON,
            Self::Tool => FIELD_TOOL,
            Self::Goal => FIELD_GOAL,
            Self::Param => FIELD_PARAM,
        }
    }

    const fn limit(self) -> usize {
        match self {
            Self::Tool => MAX_TOOL_NAME_CHARS,
            _ => MAX_FREE_FIELD_CHARS,
        }
    }
}

/// 宿主这一轮声明的工具，以及它的参数契约。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrammarTool {
    pub name: String,
    pub params: Vec<ToolParameter>,
}

impl GrammarTool {
    /// 从能力清单里挑出**声明了参数契约**的工具。
    ///
    /// 没声明契约的工具不进这个清单：它收不到 `参数：` 行，
    /// 行为与这一层出现之前完全一样。
    #[must_use]
    pub fn declared(descriptors: &[crate::ActionDescriptor]) -> Vec<Self> {
        descriptors
            .iter()
            .filter(|descriptor| !descriptor.params.is_empty())
            .filter_map(|descriptor| {
                let name = descriptor.tool.clone()?;
                Some(Self {
                    name,
                    params: descriptor.params.clone(),
                })
            })
            .collect()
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
    /// 选定工具的参数，按声明顺序在映射时重排。
    pub arguments: Vec<(String, String)>,
}

/// 决策语言的字符级状态机。
///
/// 它同时是判据与生成约束：`feed` 回答"这个字符还合法吗"，
/// [`Self::is_complete`] 回答"停在这里算不算一个完整决策"。
#[cfg(feature = "local-inference")]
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
    /// 这一轮声明了参数契约的工具。空表示这一轮没有可调用的工具。
    tools: Vec<GrammarTool>,
    /// 已经选定的工具下标。
    selected_tool: Option<usize>,
    /// 已经写过的参数名。
    consumed_params: Vec<String>,
    arguments: Vec<(String, String)>,
    dead: bool,
}

#[cfg(feature = "local-inference")]
impl DecisionGrammar {
    /// 带上这一轮的工具契约。
    ///
    /// 有没有它决定了 `工具：` 那一行是"任意标识符"还是"必须是声明过的某一个"，
    /// 以及 `参数：` 行许不许出现。
    #[must_use]
    pub fn with_tools(tools: Vec<GrammarTool>) -> Self {
        Self {
            tools,
            ..Self::default()
        }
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
            self.line.push(character);
            let alive = match field {
                Field::Tool => self.tool_line_alive(),
                Field::Param => self.param_line_alive(),
                _ => self.line.chars().count() <= field.limit() + field.prefix().chars().count(),
            };
            if !alive {
                self.dead = true;
            }
            return alive;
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
        let fields = self.allowed_fields();
        if fields
            .iter()
            .any(|field| field.prefix().starts_with(&self.line))
        {
            return true;
        }
        let matched = fields
            .into_iter()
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

    /// `工具：` 行的内容：声明过契约时必须是某个声明名的前缀，否则退回旧的宽松口径。
    fn tool_line_alive(&self) -> bool {
        let Some(value) = self.line.strip_prefix(FIELD_TOOL) else {
            return false;
        };
        if value.is_empty() {
            return true;
        }
        if self.tools.is_empty() {
            return value.chars().all(is_tool_name_char);
        }
        self.tools.iter().any(|tool| tool.name.starts_with(value))
    }

    /// `参数：name=value`：名字要匹配声明，值要落在这个参数允许的取值空间里。
    ///
    /// 这里是**生成期**的约束：写下一个字之前就判它还算不算数，
    /// 而不是等整行写完再事后校验。
    fn param_line_alive(&self) -> bool {
        let Some(rest) = self.line.strip_prefix(FIELD_PARAM) else {
            return false;
        };
        let Some(tool) = self.selected_tool.and_then(|index| self.tools.get(index)) else {
            return false;
        };
        match rest.split_once('=') {
            None => {
                if rest.is_empty() {
                    return true;
                }
                tool.params
                    .iter()
                    .filter(|parameter| !self.consumed_params.contains(&parameter.name))
                    .any(|parameter| parameter.name.starts_with(rest))
            }
            Some((name, value)) => tool
                .params
                .iter()
                .find(|parameter| {
                    parameter.name == name && !self.consumed_params.contains(&parameter.name)
                })
                .is_some_and(|parameter| parameter.kind.admits_prefix(value)),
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
            arguments: self.arguments.clone(),
        })
    }

    /// 当前状态下还允许出现的字段行。
    fn allowed_fields(&self) -> Vec<Field> {
        let mut fields: Vec<Field> = match self.disposition {
            // 决策行还没定下时，不允许任何字段行。
            None => Vec::new(),
            Some(DecisionDisposition::Reply) => REPLY_FIELDS.to_vec(),
            // `等`（`Defer`）与 `沉默` 都只带一条理由。
            Some(_) => SILENT_FIELDS.to_vec(),
        };
        // 只有选了**带参数契约**的工具之后才允许 `参数：` 行。
        // 没选工具就写参数，等于给一个不存在的调用配参数。
        if self
            .selected_tool
            .and_then(|index| self.tools.get(index))
            .is_some_and(|tool| !tool.params.is_empty())
        {
            fields.push(Field::Param);
        }
        // `参数：` 可以出现多次（一个参数一行），所以它不参与去重。
        fields.retain(|field| !self.consumed.contains(field));
        fields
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
                if self.tools.is_empty() {
                    if value.is_empty() || !value.chars().all(is_tool_name_char) {
                        self.dead = true;
                        return false;
                    }
                } else if !self.tools.iter().any(|tool| tool.name == value) {
                    // 声明了契约就必须**恰好**是其中一个：拼错的名字不是
                    // "模型额外想到的能力"，是幻觉。
                    self.dead = true;
                    return false;
                }
                self.selected_tool = self.tools.iter().position(|tool| tool.name == value);
                self.tool = Some(value);
            }
            Field::Param => {
                let Some(tool) = self.selected_tool.and_then(|index| self.tools.get(index)) else {
                    self.dead = true;
                    return false;
                };
                let Some((name, raw)) = value.split_once('=') else {
                    self.dead = true;
                    return false;
                };
                let (name, raw) = (name.trim().to_owned(), raw.trim().to_owned());
                let Some(parameter) = tool.params.iter().find(|entry| entry.name == name) else {
                    self.dead = true;
                    return false;
                };
                if self.consumed_params.contains(&name) || !parameter.kind.admits(&raw) {
                    self.dead = true;
                    return false;
                }
                self.consumed_params.push(name.clone());
                self.arguments.push((name, raw));
                // 一个参数一行，所以它不参与去重。
                return true;
            }
            Field::Goal => self.goal = Some(value),
        }
        self.consumed.push(field);
        true
    }
}

/// 工具名允许的字符：宿主声明的是标识符，不是一句话。
#[cfg(feature = "local-inference")]
fn is_tool_name_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-' | ':')
}

#[cfg(all(test, feature = "local-inference"))]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<DecisionDraft> {
        let mut grammar = DecisionGrammar::with_tools(Vec::new());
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
    fn tool(name: &str, params: Vec<ToolParameter>) -> GrammarTool {
        GrammarTool {
            name: name.to_owned(),
            params,
        }
    }

    fn choice(name: &str, options: &[&str], required: bool) -> ToolParameter {
        ToolParameter {
            name: name.to_owned(),
            kind: crate::ToolParameterKind::Choice {
                options: options.iter().map(|option| (*option).to_owned()).collect(),
            },
            required,
        }
    }

    fn parse_with_tools(text: &str, tools: Vec<GrammarTool>) -> Option<DecisionDraft> {
        let mut grammar = DecisionGrammar::with_tools(tools);
        assert!(grammar.feed_str(text), "这一路本该合法：{text}");
        assert!(grammar.settle());
        grammar.finish()
    }

    /// 声明了契约时，`工具：` 只能是其中一个——拼错的名字不是"额外能力"。
    #[test]
    fn a_tool_outside_the_declared_set_kills_the_path() {
        let tools = vec![
            tool("read_file", Vec::new()),
            tool("web.search", Vec::new()),
        ];
        let mut grammar = DecisionGrammar::with_tools(tools.clone());
        assert!(grammar.feed_str("说\n文本：我去看看\n"));
        assert!(
            !grammar.feed_str("工具：read_fil\n"),
            "声明名读完了还得继续写，说明它拼的不是那一个"
        );

        let draft = parse_with_tools("说\n文本：我去看看\n工具：web.search\n", tools)
            .expect("声明过的工具应当解析出来");
        assert_eq!(draft.tool.as_deref(), Some("web.search"));
    }

    /// 参数名必须在选定工具的契约里。
    #[test]
    fn a_parameter_outside_the_selected_tools_contract_kills_the_path() {
        let tools = vec![
            tool("read_file", vec![choice("path", &["a.txt", "b.txt"], true)]),
            tool("web.search", vec![choice("query", &["news"], true)]),
        ];
        // 参数名属于**另一个**工具：不算数。
        let mut wrong_tool = DecisionGrammar::with_tools(tools.clone());
        assert!(wrong_tool.feed_str("说\n文本：好\n工具：read_file\n"));
        assert!(!wrong_tool.feed_str("参数：query"));
    }

    /// 枚举型参数的取值被约束到选项上：写一半就偏了，立刻判死。
    #[test]
    fn a_choice_value_outside_the_options_kills_the_path() {
        let tools = vec![tool(
            "read_file",
            vec![choice("path", &["a.txt", "b.txt"], true)],
        )];
        let mut grammar = DecisionGrammar::with_tools(tools.clone());
        assert!(grammar.feed_str("说\n文本：好\n工具：read_file\n"));
        // **不带换行**：拒绝必须发生在写坏的那一刻，而不是等整行写完再事后校验。
        // 只有生成期的前缀约束才会让这一条红；只在行尾校验的实现会放它过去。
        assert!(!grammar.feed_str("参数：path=c"));

        let draft = parse_with_tools("说\n文本：好\n工具：read_file\n参数：path=b.txt\n", tools)
            .expect("合法取值应当解析出来");
        assert_eq!(
            draft.arguments,
            vec![("path".to_owned(), "b.txt".to_owned())]
        );
    }

    /// 同一个参数写两遍没有"取哪一次"的答案。
    #[test]
    fn repeating_a_parameter_kills_the_path() {
        let tools = vec![tool("read_file", vec![choice("path", &["a.txt"], true)])];
        let mut grammar = DecisionGrammar::with_tools(tools);
        assert!(grammar.feed_str("说\n文本：好\n工具：read_file\n参数：path=a.txt\n"));
        assert!(!grammar.feed_str("参数：path=a.txt\n"));
    }

    /// 没选工具就写参数，等于给一个不存在的调用配参数。
    #[test]
    fn a_parameter_before_any_tool_kills_the_path() {
        let tools = vec![tool("read_file", vec![choice("path", &["a.txt"], true)])];
        let mut grammar = DecisionGrammar::with_tools(tools);
        assert!(grammar.feed_str("说\n文本：好\n"));
        assert!(!grammar.feed_str("参数：path=a.txt\n"));
    }

    /// 整数参数按区间约束，越界即死。
    #[test]
    fn an_integer_parameter_is_bounded_by_its_range() {
        let tools = vec![tool(
            "fetch",
            vec![ToolParameter {
                name: "limit".to_owned(),
                kind: crate::ToolParameterKind::Integer { min: 1, max: 20 },
                required: true,
            }],
        )];
        let mut grammar = DecisionGrammar::with_tools(tools);
        assert!(grammar.feed_str("说\n文本：好\n工具：fetch\n"));
        // 同理：越界要在写下的那一刻就判死。
        assert!(!grammar.feed_str("参数：limit=200"));
    }

    /// 空取值：生成期认为"还没写完"，行尾检查必须否掉它。
    ///
    /// 这一条专门盯**行尾**那一层：去掉它，`参数：path=` 会被当成一次合法调用，
    /// 而 Choice 的契约里根本没有空字符串这个取值。
    #[test]
    fn an_empty_parameter_value_dies_at_line_end() {
        let tools = vec![tool("read_file", vec![choice("path", &["a.txt"], true)])];
        let mut grammar = DecisionGrammar::with_tools(tools);
        assert!(grammar.feed_str("说\n文本：好\n工具：read_file\n"));
        assert!(grammar.feed_str("参数：path="), "还没写完，生成期不该判死");
        assert!(!grammar.feed_str("\n"), "写完了却是空的，行尾必须否掉");
    }

    /// 答案空间只认那几个取值，而且**在写下的那一刻**就判。
    #[test]
    fn an_answer_space_admits_only_its_own_options() {
        let mut space = AnswerSpace::new(["完", "未"]);
        // 不带换行：拒绝必须发生在写坏的那一刻，而不是等收尾时再看。
        assert!(!space.feed_str("好"), "答案空间外的第一个字就该判死");

        let mut ok = AnswerSpace::new(["完", "未"]);
        assert!(ok.feed_str("完"));
        assert!(ok.is_complete());
        // 已经是完整答案之后再多写，仍然不合法：答案空间里没有"完X"。
        assert!(!ok.feed_str("了"));
    }

    /// 还没写完时不算完整——采样侧据此决定 EOS 能不能停。
    #[test]
    fn a_partial_answer_is_not_complete() {
        // 「完」是「完整」的前缀，但它本身不是答案空间里的取值：
        // 停在"只是前缀"的位置上，采样侧不许收。
        let mut space = AnswerSpace::new(["完整", "未完成"]);
        assert!(space.feed_str("完"));
        assert!(!space.is_complete(), "「完」只是前缀，不是取值");
        assert!(space.feed_str("整"));
        assert!(space.is_complete());

        let mut whole = AnswerSpace::new(["完", "未"]);
        assert!(whole.feed_str("未"));
        assert!(whole.is_complete(), "「未」本身就是取值");
    }

    /// 尾随换行不算答案的一部分。
    #[test]
    fn a_trailing_newline_does_not_break_the_answer() {
        let mut space = AnswerSpace::new(["完", "未"]);
        assert!(space.feed_str("完\n"));
        assert!(space.is_complete());
    }

    #[test]
    fn an_unknown_decision_line_kills_the_path() {
        let mut grammar = DecisionGrammar::with_tools(Vec::new());
        assert!(!grammar.feed_str("说话\n"), "「说话」不是决策关键词");
        assert!(grammar.finish().is_none());
    }

    /// 字段必须属于当前决策允许的那一组。
    #[test]
    fn a_field_outside_the_allowed_set_kills_the_path() {
        // 沉默不能带正文。
        let mut silent = DecisionGrammar::with_tools(Vec::new());
        assert!(silent.feed_str("沉默\n"));
        assert!(!silent.feed_str("文本：我不想说\n"));

        // 空行不给模型用空白混过结构的机会。
        let mut blank = DecisionGrammar::with_tools(Vec::new());
        assert!(blank.feed_str("说\n"));
        assert!(!blank.feed_str("\n"));
    }

    /// 同一字段重复出现也算非法：它没有"取哪一次"的答案。
    #[test]
    fn repeating_a_single_valued_field_kills_the_path() {
        let mut grammar = DecisionGrammar::with_tools(Vec::new());
        assert!(grammar.feed_str("说\n文本：第一句\n"));
        assert!(!grammar.feed_str("文本：第二句\n"));
    }

    /// 工具名是标识符，不是一句话。
    #[test]
    fn a_tool_name_outside_the_identifier_charset_kills_the_path() {
        let mut grammar = DecisionGrammar::with_tools(Vec::new());
        assert!(grammar.feed_str("说\n文本：好\n"));
        assert!(!grammar.feed_str("工具：读 文件\n"));
    }

    /// 停在半行上不算完整决策——fail-closed，不猜。
    #[test]
    fn stopping_mid_line_is_not_a_complete_decision() {
        let mut grammar = DecisionGrammar::with_tools(Vec::new());
        assert!(grammar.feed_str("说\n文本：还没写完"));
        assert!(!grammar.is_complete());
        assert!(grammar.finish().is_none());
    }

    /// 模型常常直接给 EOS 而不补换行：收尾要把最后一行算进去。
    #[test]
    fn settling_commits_a_trailing_line_without_a_newline() {
        let mut grammar = DecisionGrammar::with_tools(Vec::new());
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
        let mut grammar = DecisionGrammar::with_tools(Vec::new());
        assert!(grammar.feed_str("说\n文本："));
        let long = "字".repeat(MAX_FREE_FIELD_CHARS + 1);
        assert!(!grammar.feed_str(&long));
    }
}
