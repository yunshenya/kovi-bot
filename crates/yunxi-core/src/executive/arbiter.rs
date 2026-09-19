//! Admission and execution policy for Core actions.
//!
//! The arbiter is deliberately small and deterministic.  It validates an
//! action, checks host capabilities and authorization, rejects stale or
//! replayed decisions, reserves cooldown/rate-limit state, and only then
//! calls the platform adapter through [`ActionPort`].

use crate::action::delivery::{DeliveryResolutionError, DeliveryResolver};
use crate::action::types::{
    ActAction, ActionId, ActionScope, ActionValidationError, ProposedAction, SpeakAction,
};
use crate::identity::{ConversationId, MessageId, PersonId};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

pub const MAX_TRACKED_ACTION_KEYS: usize = 4_096;
pub const MAX_TRACKED_ACTION_SCOPES: usize = 4_096;
pub const MAX_RATE_LIMIT_WINDOW_ENTRIES: usize = 4_096;

/// Acquire the shared arbiter state lock, recovering the inner value if a
/// previous holder panicked. The arbiter is shared across every conversation,
/// so a single poisoned lock currently cascades into a panic on every later
/// admission and takes the whole loop down. Recovering the guard keeps
/// following admissions fail-closed instead of crashing; the recovered state is
/// still internally consistent because arbitration never holds the lock across
/// an `await` and only panics on genuinely impossible branch conditions.
fn lock_arbiter_state(state: &Mutex<ArbiterState>) -> std::sync::MutexGuard<'_, ArbiterState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Capabilities exposed by a host adapter.
///
/// Two, not seven: **expression** and **act** (台账 §1). Every "she does X out
/// there" that used to have its own variant is either an expression (Core owns
/// the payload) or an act (the host declares a tool and Core only authorizes and
/// routes).
///
/// 线上取值是收口后的词汇：`speak` / `act`。**没有别名**——能力从不落盘
/// （台账 §5.3，每轮现建），`PlannerInput` 也不进提示词，所以不存在需要读兼容的
/// 历史数据，留别名只会让同一个概念多出第二个名字。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub enum ActionCapability {
    /// 表达（台账 §1）。
    #[serde(rename = "speak")]
    Speak,
    /// 作为（台账 §1）。
    #[serde(rename = "act")]
    Act,
}

impl ActionCapability {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        // 无兜底 match：加一个能力变体时，编译器会拦在这里逼人给日志/线上一个名字。
        match self {
            Self::Speak => "speak",
            Self::Act => "act",
        }
    }
}

impl fmt::Display for ActionCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A host capability, optionally restricted to a set of Core scopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionDescriptor {
    pub capability: ActionCapability,
    pub allowed_scopes: Option<Vec<ActionScope>>,
    /// Which tool this declares, for hosts that expose tools.
    ///
    /// A `UseTool` intent names a tool, not a capability, so Core cannot match a
    /// call to its declaration without this: the capability says "this host can
    /// use tools", never "this particular call only reads".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// How far this tool's effects reach.
    ///
    /// Declared by the host, because only the host knows what a call does.
    /// Defaults to [`EffectScope::outward`] so an undeclared or unknown action
    /// fails closed rather than being treated as harmless.
    #[serde(default)]
    pub effect: EffectScope,
    /// Whether this tool's result can contain text written by someone else.
    ///
    /// A web page, a search result, a remote server, another person's nickname:
    /// after one of those enters a task, speaking in her name on the strength of
    /// it is not something she should do. This is a host fact about a tool, so
    /// it is declared here rather than re-derived by Core — and it defaults to
    /// true, so a forgotten declaration cannot quietly earn a wider ceiling.
    #[serde(default = "default_may_carry_foreign_text")]
    pub may_carry_foreign_text: bool,
    /// 宿主给这个工具贴的**领域/能力标签**，用来把校准记在更大的一片上。
    ///
    /// 为什么需要它：一次工具失败不该动摇全局自信，但也不该只留在一个工具名下
    /// ——"搜索这一片今天都不好用"与"`web.search` 这一个端点挂了"是不同的判断，
    /// 而 Core 分不出这两者，除非宿主告诉它哪些工具属于同一片。
    ///
    /// 不声明也完全可以：那样的工具只拿到自己的那一份记录，不参与跨领域判断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// 这个工具接受哪些参数、各自允许取什么值。
    ///
    /// **契约由宿主声明，Core 只负责校验。** 在它出现之前，工具调用是
    /// "一个名字 + 一段不透明字符串"：模型没有可学的东西，Core 也没有可校验的
    /// 东西——名字拼错、参数漏了、取值越界，都要等工具自己失败才知道。
    /// 声明之后：取值空间可枚举的参数能被受约束解码直接约束，
    /// 其余的在计划成型之前就按契约拒掉。
    ///
    /// 不声明就是"没有契约"：这样的工具收不到 `参数：` 行，行为与以前完全一样。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ToolParameter>,
}

/// 一个工具参数允许取什么值。
///
/// 只留三种，因为它们对应三种**可判定**的约束：能枚举的、有界的、无界但有长度
/// 上限的。不做嵌套、不做联合类型——契约越复杂，模型越学不动，校验越容易变成
/// 事实上的猜测。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolParameterKind {
    /// 从固定取值里挑一个。**可枚举**，所以能被受约束解码直接约束到这几个值上。
    Choice { options: Vec<String> },
    /// 闭区间整数。
    Integer { min: i64, max: i64 },
    /// 自由文本，带字符上限。
    Text { max_chars: usize },
}

impl ToolParameterKind {
    /// 取值是否落在契约里。**只判断，不猜测、不修正**。
    #[must_use]
    pub fn admits(&self, value: &str) -> bool {
        match self {
            Self::Choice { options } => options.iter().any(|option| option == value),
            Self::Integer { min, max } => value
                .parse::<i64>()
                .is_ok_and(|parsed| parsed >= *min && parsed <= *max),
            Self::Text { max_chars } => value.chars().count() <= *max_chars,
        }
    }

    /// 生成过程中"到目前为止还合法"的判据，用来做受约束解码。
    ///
    /// 与 [`Self::admits`] 的区别：这里允许**还没写完**的前缀。没有它，
    /// 约束就只能事后校验，等于又回到"让模型写对、写错就丢"。
    #[must_use]
    pub fn admits_prefix(&self, prefix: &str) -> bool {
        match self {
            Self::Choice { options } => options.iter().any(|option| option.starts_with(prefix)),
            Self::Integer { min, max } => {
                if prefix.is_empty() {
                    return true;
                }
                let unsigned = prefix.strip_prefix('-').unwrap_or(prefix);
                if unsigned.is_empty() {
                    // 只写了负号：还得看这个区间里到底有没有负数。
                    return prefix.starts_with('-') && *min < 0;
                }
                if !unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
                    return false;
                }
                // 数值本身还可能是更长数字的前缀；只排除"怎么接都落不进区间"的。
                unsigned
                    .parse::<i64>()
                    .map(|parsed| {
                        let magnitude = if prefix.starts_with('-') {
                            -parsed
                        } else {
                            parsed
                        };
                        magnitude <= *max && magnitude >= *min
                    })
                    .unwrap_or(false)
            }
            Self::Text { max_chars } => prefix.chars().count() <= *max_chars,
        }
    }
}

/// 宿主声明的一个工具参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolParameter {
    pub name: String,
    pub kind: ToolParameterKind,
    /// 缺省是可选：多一条可选参数报错，比少一条必需参数报错更烦人。
    #[serde(default)]
    pub required: bool,
}

impl ToolParameter {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.name.trim().is_empty()
            || self.name.len() > 64
            || !self.name.chars().all(is_parameter_name_char)
        {
            return Err("tool parameter name must be a short identifier");
        }
        match &self.kind {
            ToolParameterKind::Choice { options } => {
                if options.is_empty() || options.len() > 64 {
                    return Err("tool parameter choice must offer between 1 and 64 options");
                }
                if options
                    .iter()
                    .any(|option| option.is_empty() || option.len() > 128)
                {
                    return Err("tool parameter choice option is empty or too long");
                }
            }
            ToolParameterKind::Integer { min, max } => {
                if min > max {
                    return Err("tool parameter integer range is inverted");
                }
            }
            ToolParameterKind::Text { max_chars } => {
                if *max_chars == 0 || *max_chars > 4096 {
                    return Err("tool parameter text bound is out of range");
                }
            }
        }
        Ok(())
    }
}

/// 参数名允许的字符，与决策语言里 `参数：name=value` 的写法一致。
fn is_parameter_name_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
}

/// 模型对某个工具给出的一次调用。
///
/// 它带的是**类型化参数**，不是一段不透明字符串：先按宿主声明的契约校验，
/// 通过了才渲染成工具看到的形态。任何一条不合法就整条拒掉——半条合法的调用
/// 比没有调用更危险，因为它看起来像"模型想做对但差一点"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub tool: String,
    pub arguments: Vec<(String, String)>,
}

/// 一次工具调用被契约拒掉的原因。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolCallError {
    #[error("host never declared tool `{tool}`")]
    UndeclaredTool { tool: String },
    #[error("tool `{tool}` declares no parameters")]
    NoDeclaredParameters { tool: String },
    #[error("tool `{tool}` has no parameter `{parameter}`")]
    UndeclaredParameter { tool: String, parameter: String },
    #[error("tool `{tool}` parameter `{parameter}` appears more than once")]
    RepeatedParameter { tool: String, parameter: String },
    #[error("tool `{tool}` parameter `{parameter}` is missing")]
    MissingParameter { tool: String, parameter: String },
    #[error("tool `{tool}` parameter `{parameter}` rejected value `{value}`")]
    InvalidValue {
        tool: String,
        parameter: String,
        value: String,
    },
}

impl ToolCall {
    /// 按声明校验。必需参数一个都不能少，取值一个都不能越界。
    pub fn validate(&self, declared: &[ToolParameter]) -> Result<(), ToolCallError> {
        if declared.is_empty() {
            return Err(ToolCallError::NoDeclaredParameters {
                tool: self.tool.clone(),
            });
        }
        let mut seen: Vec<&str> = Vec::with_capacity(self.arguments.len());
        for (name, value) in &self.arguments {
            let Some(parameter) = declared.iter().find(|parameter| parameter.name == *name) else {
                return Err(ToolCallError::UndeclaredParameter {
                    tool: self.tool.clone(),
                    parameter: name.clone(),
                });
            };
            if seen.contains(&name.as_str()) {
                return Err(ToolCallError::RepeatedParameter {
                    tool: self.tool.clone(),
                    parameter: name.clone(),
                });
            }
            if !parameter.kind.admits(value) {
                return Err(ToolCallError::InvalidValue {
                    tool: self.tool.clone(),
                    parameter: name.clone(),
                    value: value.clone(),
                });
            }
            seen.push(name);
        }
        for parameter in declared {
            if parameter.required && !seen.contains(&parameter.name.as_str()) {
                return Err(ToolCallError::MissingParameter {
                    tool: self.tool.clone(),
                    parameter: parameter.name.clone(),
                });
            }
        }
        Ok(())
    }

    /// 渲染成 [`CognitiveIntent::Act`] 的 `input`。
    ///
    /// 形态是**每行一条 `name=value`**，顺序与声明一致：顺序由契约决定而不是由
    /// 模型的输出顺序决定，否则同一次调用会因为字段先后不同而产生两种形态。
    #[must_use]
    pub fn render_input(&self, declared: &[ToolParameter]) -> String {
        declared
            .iter()
            .filter_map(|parameter| {
                self.arguments
                    .iter()
                    .find(|(name, _)| *name == parameter.name)
                    .map(|(name, value)| format!("{name}={value}"))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

const fn default_may_carry_foreign_text() -> bool {
    true
}

/// Whether an action changes anything.
///
/// The first of the two axes [`EffectScope`] used to squeeze into one total
/// order. `Read` changes nothing at all — a query; `Write` has a side effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Read,
    Write,
}

/// How far a write reaches.
///
/// The second axis. `Own` is the acting person's own state (a reminder, a
/// private memory); `ThisConversation` is the conversation this turn belongs
/// to; `Elsewhere` is another conversation or another person.
///
/// Only a write has a reach. A read reaches nothing — that is why
/// [`EffectScope::within`] never refuses one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    Own,
    ThisConversation,
    Elsewhere,
}

/// What an action does to the world: whether it writes, and how far that write
/// reaches.
///
/// "Has a side effect" and "reaches outside" are two independent questions, so
/// this is a **partial** order, not a total one: `{Write, Own}` and
/// `{Read, Elsewhere}` are not comparable. That is exactly why this type
/// deliberately has no `Ord`/`PartialOrd`: the ceiling check used to read
/// `effect > ceiling`, which only worked because one enum conflated the two
/// axes — and the conflation is what made "is this outbound, or merely a side
/// effect?" unanswerable. Compare with [`EffectScope::within`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectScope {
    pub access: Access,
    pub reach: Reach,
}

impl EffectScope {
    /// A query: no side effect, no reach.
    #[must_use]
    pub const fn read() -> Self {
        Self {
            access: Access::Read,
            reach: Reach::Own,
        }
    }

    /// Changes only the acting person's own state, reversibly and without
    /// becoming visible to anyone else: a reminder, a private memory.
    #[must_use]
    pub const fn own_state() -> Self {
        Self {
            access: Access::Write,
            reach: Reach::Own,
        }
    }

    /// Changes state shared with the conversation this turn belongs to.
    #[must_use]
    pub const fn this_conversation() -> Self {
        Self {
            access: Access::Write,
            reach: Reach::ThisConversation,
        }
    }

    /// Speaks as the agent, or changes state shared with others.
    ///
    /// The default, so a declaration that was forgotten cannot silently pass
    /// for harmless.
    #[must_use]
    pub const fn outward() -> Self {
        Self {
            access: Access::Write,
            reach: Reach::Elsewhere,
        }
    }

    /// Whether this effect stays inside `ceiling`.
    ///
    /// **A read is always inside.** A read changes nothing, so no ceiling can
    /// refuse it. That is load-bearing, not an optimisation: a turn that has
    /// taken in a stranger's text must still be able to look things up, and a
    /// query vanishing because of the ceiling would be a silent outage for
    /// exactly the tasks that needed the lookup. It used to hold by accident
    /// (the old `ReadOnly` tier happened to be the minimum of a total order);
    /// now it is stated, and `reading_tools_are_never_refused_by_a_ceiling`
    /// pins it.
    ///
    /// A write must fit the ceiling on both axes.
    #[must_use]
    pub fn within(self, ceiling: Self) -> bool {
        if matches!(self.access, Access::Read) {
            return true;
        }
        matches!(ceiling.access, Access::Write) && self.reach <= ceiling.reach
    }
}

impl Default for EffectScope {
    fn default() -> Self {
        // Fail closed: a forgotten declaration must not look harmless.
        Self::outward()
    }
}

impl ActionDescriptor {
    #[must_use]
    pub const fn new(capability: ActionCapability) -> Self {
        Self {
            capability,
            allowed_scopes: None,
            tool: None,
            effect: EffectScope::outward(),
            may_carry_foreign_text: false,
            domain: None,
            params: Vec::new(),
        }
    }

    #[must_use]
    pub fn for_scopes<I>(capability: ActionCapability, scopes: I) -> Self
    where
        I: IntoIterator<Item = ActionScope>,
    {
        Self {
            capability,
            allowed_scopes: Some(scopes.into_iter().collect()),
            tool: None,
            effect: EffectScope::outward(),
            may_carry_foreign_text: false,
            domain: None,
            params: Vec::new(),
        }
    }

    /// Declares one tool this host exposes, how far its effects reach, and
    /// whether its result can carry text written by someone else.
    #[must_use]
    pub fn tool(
        name: impl Into<String>,
        effect: EffectScope,
        may_carry_foreign_text: bool,
    ) -> Self {
        Self {
            capability: ActionCapability::Act,
            allowed_scopes: None,
            tool: Some(name.into()),
            effect,
            may_carry_foreign_text,
            domain: None,
            params: Vec::new(),
        }
    }

    /// 声明这个工具接受的参数。
    ///
    /// 契约是**宿主的事实**：Core 不知道某个工具该收什么，只知道怎么校验。
    /// 不声明就是没有契约——`参数：` 行不会出现，行为与该字段出现之前一致。
    #[must_use]
    pub fn with_params<I>(mut self, params: I) -> Self
    where
        I: IntoIterator<Item = ToolParameter>,
    {
        self.params = params.into_iter().collect();
        self
    }

    /// 贴上领域/能力标签（见 [`Self::domain`]）。
    #[must_use]
    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }

    /// 这一条声明属于哪一片；没贴标签时为 `None`。
    #[must_use]
    pub fn domain(&self) -> Option<&str> {
        self.domain.as_deref()
    }

    #[must_use]
    pub fn allows(&self, scope: ActionScope) -> bool {
        self.allowed_scopes
            .as_ref()
            .is_none_or(|scopes| scopes.contains(&scope))
    }
}

/// The set of actions currently exposed by an environment.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentCapabilities {
    pub actions: Vec<ActionDescriptor>,
}

impl EnvironmentCapabilities {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            actions: Vec::new(),
        }
    }

    /// Every action capability Core defines.
    ///
    /// Note what is **not** here: individual tools. A host that can talk cannot
    /// necessarily ring — placing a call needs an out-of-band voice channel (the
    /// QQ host drives a separate NapCat AV bridge) — but that is expressed by
    /// declaring the tool (`call.start`), not by a capability variant. Every
    /// tool rides on [`ActionCapability::Act`]; the tool name is what
    /// distinguishes them, and [`Self::declares_tool`] is how a host asks.
    #[must_use]
    pub fn all() -> Self {
        Self::empty()
            .with_action(ActionDescriptor::new(ActionCapability::Speak))
            .with_action(ActionDescriptor::new(ActionCapability::Act))
    }

    #[must_use]
    pub fn new<I>(actions: I) -> Self
    where
        I: IntoIterator<Item = ActionDescriptor>,
    {
        Self {
            actions: actions.into_iter().collect(),
        }
    }

    #[must_use]
    pub fn with_action(mut self, descriptor: ActionDescriptor) -> Self {
        if !self.actions.iter().any(|current| current == &descriptor) {
            self.actions.push(descriptor);
        }
        self
    }

    #[must_use]
    pub fn actions(&self) -> &[ActionDescriptor] {
        &self.actions
    }

    /// Declares one tool this environment can call, and how far it reaches.
    ///
    /// A capability entry for `Act` says only that tools exist. A `UseTool`
    /// intent names a *tool*, so without per-tool declarations Core has nothing
    /// to check a call against — and an undeclared tool is indistinguishable
    /// from a hallucinated one.
    #[must_use]
    pub fn with_tool(
        self,
        name: impl Into<String>,
        effect: EffectScope,
        may_carry_foreign_text: bool,
    ) -> Self {
        self.with_action(ActionDescriptor::tool(name, effect, may_carry_foreign_text))
    }

    /// How far the named tool's effects reach, when the host declared it.
    ///
    /// Returns `None` for a tool nobody declared, which callers must treat as
    /// "not permitted" rather than "harmless".
    #[must_use]
    pub fn effect_of(&self, tool_name: &str) -> Option<EffectScope> {
        self.declaration_of(tool_name)
            .map(|descriptor| descriptor.effect)
    }

    /// Whether the named tool's result can contain text written by someone
    /// else. `None` for an undeclared tool, which callers treat as unsafe.
    #[must_use]
    pub fn may_carry_foreign_text(&self, tool_name: &str) -> Option<bool> {
        self.declaration_of(tool_name)
            .map(|descriptor| descriptor.may_carry_foreign_text)
    }

    /// Whether the host declared this tool at all — regardless of whether it is
    /// usable in the current context.
    ///
    /// This is the honest form of "can this host place calls?": the answer is a
    /// **tool declaration**, because every tool rides on
    /// [`ActionCapability::Act`] and the tool name is what distinguishes
    /// them. Core deliberately has no one-capability-per-tool variant — a
    /// `StartCall` capability would be a second way to say what the declaration
    /// already says, and its only consumer would be a gate that can read the
    /// declaration directly.
    #[must_use]
    pub fn declares_tool(&self, tool_name: &str) -> bool {
        self.declaration_of(tool_name).is_some()
    }

    fn declaration_of(&self, tool_name: &str) -> Option<&ActionDescriptor> {
        self.actions
            .iter()
            .find(|descriptor| descriptor.tool.as_deref() == Some(tool_name))
    }

    #[must_use]
    pub fn supports(&self, capability: ActionCapability, scope: ActionScope) -> bool {
        self.actions
            .iter()
            .any(|descriptor| descriptor.capability == capability && descriptor.allows(scope))
    }
}

/// Core-side authorization constraints.  Host adapters must enforce their
/// own platform permissions again when they execute an admitted action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationPolicy {
    allow_speak: bool,
    allow_act: bool,
    allowed_actors: Option<HashSet<PersonId>>,
    allowed_people: Option<HashSet<PersonId>>,
    allowed_conversations: Option<HashSet<ConversationId>>,
    owner: Option<PersonId>,
    admin_override: bool,
}

impl AuthorizationPolicy {
    #[must_use]
    pub fn allow_all() -> Self {
        Self {
            allow_speak: true,
            allow_act: true,
            allowed_actors: None,
            allowed_people: None,
            allowed_conversations: None,
            owner: None,
            admin_override: false,
        }
    }

    #[must_use]
    pub fn deny_all() -> Self {
        Self {
            allow_speak: false,
            allow_act: false,
            ..Self::allow_all()
        }
    }

    /// 表达（回复与主动接触共一位：它们都是"她把自己的话说出去"）。
    #[must_use]
    pub const fn allow_speak(mut self, allowed: bool) -> Self {
        self.allow_speak = allowed;
        self
    }

    /// 作为（宿主声明的能力）。
    #[must_use]
    pub const fn allow_act(mut self, allowed: bool) -> Self {
        self.allow_act = allowed;
        self
    }

    #[must_use]
    pub fn with_allowed_actors<I>(mut self, actors: I) -> Self
    where
        I: IntoIterator<Item = PersonId>,
    {
        self.allowed_actors = Some(actors.into_iter().collect());
        self
    }

    #[must_use]
    pub fn with_allowed_people<I>(mut self, people: I) -> Self
    where
        I: IntoIterator<Item = PersonId>,
    {
        self.allowed_people = Some(people.into_iter().collect());
        self
    }

    #[must_use]
    pub fn with_allowed_conversations<I>(mut self, conversations: I) -> Self
    where
        I: IntoIterator<Item = ConversationId>,
    {
        self.allowed_conversations = Some(conversations.into_iter().collect());
        self
    }

    #[must_use]
    pub const fn with_owner(mut self, owner: Option<PersonId>) -> Self {
        self.owner = owner;
        self
    }

    #[must_use]
    pub const fn with_admin_override(mut self, enabled: bool) -> Self {
        self.admin_override = enabled;
        self
    }

    fn permits(&self, action: &ProposedAction) -> Result<(), AuthorizationFailure> {
        let actor = action.actor();
        if !self.admin_override {
            if let Some(actors) = &self.allowed_actors
                && actor.is_none_or(|actor| !actors.contains(&actor))
            {
                return Err(AuthorizationFailure::ActorNotAllowed { actor });
            }
            if let Some(owner) = self.owner
                && actor != Some(owner)
            {
                return Err(AuthorizationFailure::OwnerRequired { owner, actor });
            }
        }

        match action {
            ProposedAction::Speak(action) => {
                // 表达一位：回复与主动接触都是"她把自己的话说出去"，档位豁免
                // 那件事由 §6.1 的判据管，不靠授权位再分一次。
                if !self.allow_speak {
                    return Err(AuthorizationFailure::ActionNotAllowed);
                }
                match action.target {
                    crate::SpeakTarget::Conversation(conversation_id) => {
                        if let Some(conversations) = &self.allowed_conversations
                            && !conversations.contains(&conversation_id)
                        {
                            return Err(AuthorizationFailure::ScopeNotAllowed);
                        }
                    }
                    crate::SpeakTarget::Person(person_id) => {
                        if let Some(people) = &self.allowed_people
                            && !people.contains(&person_id)
                        {
                            return Err(AuthorizationFailure::ScopeNotAllowed);
                        }
                    }
                }
            }
            ProposedAction::Act(action) => {
                if !self.allow_act {
                    return Err(AuthorizationFailure::ActionNotAllowed);
                }
                // **只能改"行动者自己"的人作用域。** 这条是 Core 的领域规则——它说的是"一个
                // 动作可以影响谁的状态"，与平台无关——以前只在 QQ 适配器里判
                // （`tool_person_scope_actor_mismatch`），于是任何别的宿主漏掉它，模型挑的工具
                // 就能去动**别人**名下的事（提醒、档案、记忆）。判据收在这里：声明由宿主给，
                // 规则由 Core 执行。
                if let ActionScope::Person(person_id) = action.scope
                    && action.actor() != Some(person_id)
                {
                    return Err(AuthorizationFailure::PersonScopeRequiresActor { person_id });
                }
            }
            ProposedAction::Noop => {}
        }
        Ok(())
    }
}

impl Default for AuthorizationPolicy {
    fn default() -> Self {
        Self::allow_all()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    pub max_actions: u32,
    pub window: Duration,
}

impl RateLimit {
    #[must_use]
    pub const fn new(max_actions: u32, window: Duration) -> Self {
        Self {
            max_actions,
            window,
        }
    }
}

/// 宿主对"我提供执行计时器吗"的**显式声明**。
///
/// Core 的执行预算（[`ActionArbiter::dispatch_with_timeout`]）用 Tokio 的定时器
/// 兑现。这件事不能靠探测调用方的运行时拓扑来猜：按"这次调用背后有没有 Tokio
/// reactor"决定要不要设预算，等于让某一个宿主把一条**安全性质**变成可选项——
/// 挂死的适配器会永久占住 runtime worker，而调用方拿不到任何信号。
///
/// 所以宿主必须声明。没声明又要预算时，Core 返回
/// [`ActionRejection::ExecutionTimerUnavailable`]：既不 panic（宿主配错不该炸掉
/// 进程），也不把预算静默降级成"无预算等待"（那正是这条判据要防的形态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionTimer {
    /// 宿主没有声明它提供执行计时器（默认，fail closed）。
    #[default]
    Undeclared,
    /// 宿主声明它提供执行计时器；Core 用 Tokio 的定时器兑现预算。
    Declared,
}

#[derive(Debug, Clone)]
pub struct ActionArbiterConfig {
    pub capabilities: EnvironmentCapabilities,
    /// 宿主是否声明了"我提供执行计时器"。
    ///
    /// 默认 [`ExecutionTimer::Undeclared`]：宿主忘了声明时 Core 拒绝任何要求
    /// 执行预算的派发，而不是替它把预算丢掉。见 [`ExecutionTimer`]。
    pub execution_timer: ExecutionTimer,
    /// The largest effect any action may have on this turn.
    ///
    /// A turn that has taken in text written by someone else may still read and
    /// may still change the acting person's own state, but it must not speak in
    /// her name or change shared state. Hosts that track that trust level set
    /// this per turn; the default permits everything, which is the behaviour
    /// every existing host already has.
    pub effect_ceiling: EffectScope,
    pub authorization: AuthorizationPolicy,
    pub cooldown: Duration,
    pub daily_limit: Option<u32>,
    pub rate_limit: Option<RateLimit>,
    pub generation: u64,
    pub max_action_age: Option<Duration>,
    pub max_clock_skew: Duration,
}

impl Default for ActionArbiterConfig {
    fn default() -> Self {
        Self {
            // Hosts must explicitly publish the operations they support. A
            // missing capability declaration must fail closed.
            capabilities: EnvironmentCapabilities::empty(),
            // Hosts must explicitly declare that they provide an execution
            // timer. A missing declaration must fail closed too: Core refuses
            // to arm a budget it cannot enforce, instead of silently dropping
            // it or panicking on a missing reactor.
            execution_timer: ExecutionTimer::Undeclared,
            effect_ceiling: EffectScope::outward(),
            authorization: AuthorizationPolicy::allow_all(),
            cooldown: Duration::ZERO,
            daily_limit: None,
            rate_limit: None,
            generation: 0,
            max_action_age: None,
            max_clock_skew: Duration::from_secs(30),
        }
    }
}

impl ActionArbiterConfig {
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: EnvironmentCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// 宿主声明"我提供执行计时器"，Core 因此可以用 Tokio 的定时器兑现执行预算。
    ///
    /// 不调用它就是 [`ExecutionTimer::Undeclared`]：任何要求预算的派发都会被
    /// [`ActionRejection::ExecutionTimerUnavailable`] 拒绝。
    #[must_use]
    pub const fn with_execution_timer(mut self, execution_timer: ExecutionTimer) -> Self {
        self.execution_timer = execution_timer;
        self
    }

    #[must_use]
    pub fn with_authorization(mut self, authorization: AuthorizationPolicy) -> Self {
        self.authorization = authorization;
        self
    }

    #[must_use]
    pub const fn with_cooldown(mut self, cooldown: Duration) -> Self {
        self.cooldown = cooldown;
        self
    }

    #[must_use]
    pub const fn with_daily_limit(mut self, daily_limit: Option<u32>) -> Self {
        self.daily_limit = daily_limit;
        self
    }

    #[must_use]
    pub const fn with_rate_limit(mut self, rate_limit: Option<RateLimit>) -> Self {
        self.rate_limit = rate_limit;
        self
    }

    #[must_use]
    pub const fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    #[must_use]
    pub const fn with_max_action_age(mut self, max_action_age: Option<Duration>) -> Self {
        self.max_action_age = max_action_age;
        self
    }

    #[must_use]
    pub const fn with_max_clock_skew(mut self, max_clock_skew: Duration) -> Self {
        self.max_clock_skew = max_clock_skew;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthorizationFailure {
    /// 人作用域的动作必须由那个人自己发起（见 `permits` 里的说明）。
    PersonScopeRequiresActor {
        person_id: PersonId,
    },
    ActionNotAllowed,
    ActorNotAllowed {
        actor: Option<PersonId>,
    },
    OwnerRequired {
        owner: PersonId,
        actor: Option<PersonId>,
    },
    ScopeNotAllowed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleReason {
    Expired {
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    },
    FutureIssued {
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    },
    GenerationMismatch {
        expected: u64,
        actual: u64,
    },
    TooOld {
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ActionRejection {
    #[error("action validation failed: {error}")]
    Invalid {
        action_id: Option<ActionId>,
        #[source]
        error: ActionValidationError,
    },
    #[error("action capability {capability} is unavailable")]
    CapabilityUnavailable {
        action_id: Option<ActionId>,
        capability: ActionCapability,
    },
    #[error("action is unauthorized: {reason}")]
    Unauthorized {
        action_id: Option<ActionId>,
        reason: String,
    },
    #[error("action scope is not allowed")]
    ScopeNotAllowed {
        action_id: Option<ActionId>,
        scope: ActionScope,
    },
    #[error("action is stale: {reason:?}")]
    Stale {
        action_id: Option<ActionId>,
        reason: StaleReason,
    },
    #[error("action cooldown is active until {retry_at}")]
    CooldownActive {
        action_id: Option<ActionId>,
        scope: ActionScope,
        retry_at: DateTime<Utc>,
    },
    #[error("action rate limit is active until {retry_at}")]
    RateLimitExceeded {
        action_id: Option<ActionId>,
        retry_at: DateTime<Utc>,
    },
    #[error("daily action limit of {limit} has been reached")]
    DailyLimitExceeded {
        action_id: Option<ActionId>,
        limit: u32,
    },
    #[error("action idempotency key `{idempotency_key}` was already admitted")]
    Duplicate {
        action_id: Option<ActionId>,
        idempotency_key: String,
        original_action_id: ActionId,
    },
    #[error("action idempotency state is full")]
    IdempotencyStateFull { action_id: Option<ActionId> },
    #[error("too many action scopes are cooling down right now")]
    CooldownStateFull { action_id: Option<ActionId> },
    #[error("no delivery route is available for person {person_id}")]
    TargetUnavailable {
        action_id: Option<ActionId>,
        person_id: PersonId,
    },
    #[error("delivery resolution failed: {error}")]
    DeliveryResolutionFailed {
        action_id: Option<ActionId>,
        error: String,
    },
    /// 宿主没有声明它提供执行计时器，所以这一次派发要求的执行预算无法兑现。
    ///
    /// 这是**宿主配置**层面的拒绝，不是动作本身的问题：同一条判据的另外两种坏形态
    /// 是"没有 reactor 就 panic"和"静默把预算变成无预算等待"。运维看到它就应当去
    /// 检查该宿主是否漏了 `ActionArbiterConfig::with_execution_timer`。
    #[error(
        "host did not declare an execution timer, so the requested {timeout_ms}ms action execution budget cannot be enforced"
    )]
    ExecutionTimerUnavailable {
        action_id: Option<ActionId>,
        timeout_ms: u128,
    },
}

impl ActionRejection {
    #[must_use]
    pub const fn action_id(&self) -> Option<ActionId> {
        match self {
            Self::Invalid { action_id, .. }
            | Self::CapabilityUnavailable { action_id, .. }
            | Self::Unauthorized { action_id, .. }
            | Self::ScopeNotAllowed { action_id, .. }
            | Self::Stale { action_id, .. }
            | Self::CooldownActive { action_id, .. }
            | Self::RateLimitExceeded { action_id, .. }
            | Self::DailyLimitExceeded { action_id, .. }
            | Self::Duplicate { action_id, .. }
            | Self::IdempotencyStateFull { action_id }
            | Self::CooldownStateFull { action_id }
            | Self::TargetUnavailable { action_id, .. }
            | Self::DeliveryResolutionFailed { action_id, .. }
            | Self::ExecutionTimerUnavailable { action_id, .. } => *action_id,
        }
    }
}

/// Result returned by a host adapter after it receives an admitted action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    /// 表达的结果（台账 §6.4）。
    Expression(ExpressionOutcome),
    /// 作为的结果（台账 §6.4）。
    Act(ActOutcome),
    /// 此刻不行、以后可以。
    ///
    /// **两种契约共用，而且含义完全相同**：宿主没有执行、没有副作用、没有跨过
    /// 任何边界。它不是"沉默"，也不是"报错"——它是"还没有"。所以它在两种契约
    /// 里是同一个形状，不该复制成两份让人以为它们不一样。
    Deferred { reason: String },
}

/// 表达的结果：她说出去了，还是没说出来。
///
/// 表达失败**对外表现为沉默**——她什么都没说。它绝不能和"她报告了一次失败的
/// 动作"（[`ActOutcome::ToolFailed`]）在同一个分支上判断（台账 §6.4）：一个是
/// "这次没开口"，另一个是"我试过了，它坏了"，对外该说的话完全不同。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpressionOutcome {
    /// 跨过了投递边界，平台收下了。
    Delivered {
        external_reference: Option<String>,
        message_id: Option<MessageId>,
        conversation_id: Option<ConversationId>,
    },
    /// 跨过了不可逆的边界，但无法证明平台收了。
    ///
    /// 这是自动重放的终态，但它**不是成功投递**。
    DeliveryIndeterminate {
        reason: String,
        conversation_id: Option<ConversationId>,
    },
}

/// 作为的结果：她报告一次动作的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActOutcome {
    ToolCompleted {
        operation: String,
        output: String,
    },
    ToolFailed {
        operation: String,
        error_category: String,
        detail: String,
    },
    /// 动作可能已经跑了，但无法证明。
    ///
    /// 与表达侧的 `DeliveryIndeterminate` 是不同的事：那里不确定的是"话有没有
    /// 说出去"，这里不确定的是"工具有没有产生副作用"。载荷因此不同——以前工具
    /// 超时拿到的是一个只有 `conversation_id` 的表达形状。
    Indeterminate {
        operation: String,
        reason: String,
    },
}

impl ActionOutcome {
    /// 这个结果属于哪个契约（给日志与诊断用）。
    #[must_use]
    pub const fn contract_name(&self) -> &'static str {
        match self {
            Self::Expression(_) => "expression",
            Self::Act(_) => "act",
            Self::Deferred { .. } => "deferred",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("action port failed: {category}")]
pub struct ActionPortError {
    pub category: String,
    pub retryable: bool,
}

impl ActionPortError {
    #[must_use]
    pub fn new(category: impl Into<String>, retryable: bool) -> Self {
        Self {
            category: category.into(),
            retryable,
        }
    }
}

/// 端口对一次调用的回答：那个契约的结果，或者"此刻不行、以后可以"。
///
/// `Deferred` 在泛型参数**外面**，所以它不必为两个契约各写一份——它对两边含义
/// 完全相同（没执行、没有副作用、没有跨过任何边界）。复制两份只会让人以为它们
/// 不一样。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortAnswer<T> {
    Outcome(T),
    Deferred { reason: String },
}

impl<T> PortAnswer<T> {
    /// 折进 Core 记录的出口类型。
    ///
    /// 这是两个契约各自的答案变成同一个出口类型的**唯一**通道，而 `T` 是编译期
    /// 定死的：一个端口不可能把作为的结果交给表达的动作，因为它的方法签名只要
    /// 表达的结果（见 [`ActionPort`]）。
    #[must_use]
    pub fn into_outcome(self) -> ActionOutcome
    where
        T: Into<ActionOutcome>,
    {
        match self {
            Self::Outcome(outcome) => outcome.into(),
            Self::Deferred { reason } => ActionOutcome::Deferred { reason },
        }
    }
}

impl From<ExpressionOutcome> for ActionOutcome {
    fn from(outcome: ExpressionOutcome) -> Self {
        Self::Expression(outcome)
    }
}

impl From<ActOutcome> for ActionOutcome {
    fn from(outcome: ActOutcome) -> Self {
        Self::Act(outcome)
    }
}

/// 表达调用的返回值：只可能是表达的结果。
pub type ExpressionPortFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<PortAnswer<ExpressionOutcome>, ActionPortError>>
            + Send
            + 'a,
    >,
>;

/// 作为调用的返回值：只可能是作为的结果。
pub type ActPortFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<PortAnswer<ActOutcome>, ActionPortError>>
            + Send
            + 'a,
    >,
>;

/// Object-safe side-effect boundary implemented by each host adapter.
///
/// **两个方法，不是一个。** 表达与作为的失败语义不同（台账 §6.4），所以它们各有
/// 自己的入口与自己的返回值——"把工具的结果交给一条要说话的动作"在类型上**写不
/// 出来**，不需要运行时的形状校验。分流点是唯一的：
/// [`ProposedAction::port_call`]，它无兜底 match，新增动作变体会编译失败。
///
/// 两个方法的默认实现都是**拒绝**（不可重试的端口错误），而不是"当作成功"：一个
/// 没有实现表达的宿主不该能让她"以为说过了"。
pub trait ActionPort: Send + Sync {
    /// 表达：把这个动作的话送出去。
    fn execute_expression<'a>(&'a self, _action: &'a SpeakAction) -> ExpressionPortFuture<'a> {
        Box::pin(async { Err(ActionPortError::new("host cannot express", false)) })
    }

    /// 作为：执行一个宿主自己声明的能力。
    fn execute_act<'a>(&'a self, _action: &'a ActAction) -> ActPortFuture<'a> {
        Box::pin(async { Err(ActionPortError::new("host cannot act", false)) })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionReceipt {
    pub action_id: Option<ActionId>,
    pub idempotency_key: Option<String>,
    pub admitted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionResult {
    Noop,
    Executed {
        receipt: ActionReceipt,
        outcome: ActionOutcome,
    },
    Failed {
        receipt: ActionReceipt,
        error: ActionPortError,
    },
    Rejected(ActionRejection),
}

impl ActionResult {
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(
            self,
            Self::Noop
                | Self::Executed {
                    outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                    ..
                }
                | Self::Executed {
                    outcome: ActionOutcome::Act(ActOutcome::ToolCompleted { .. }),
                    ..
                }
        )
    }

    #[must_use]
    pub const fn rejection(&self) -> Option<&ActionRejection> {
        match self {
            Self::Rejected(rejection) => Some(rejection),
            Self::Noop | Self::Executed { .. } | Self::Failed { .. } => None,
        }
    }
}

#[derive(Debug, Default)]
struct ArbiterState {
    admitted_keys: HashMap<String, AdmittedAction>,
    admitted_key_order: VecDeque<String>,
    last_by_scope: HashMap<ActionScope, DateTime<Utc>>,
    rate_events: VecDeque<DateTime<Utc>>,
    daily_date: Option<NaiveDate>,
    daily_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdmittedAction {
    action_id: ActionId,
    terminal: Option<AdmittedTerminal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmittedTerminal {
    Succeeded,
    Indeterminate,
    Failed,
}

/// Keeps an idempotency reservation conservative when an action future is
/// cancelled after admission. The adapter may have crossed its side-effect
/// boundary before cancellation, so releasing the reservation would permit a
/// duplicate delivery. Marking it indeterminate makes subsequent replays fail
/// closed while still allowing terminal entries to be evicted normally.
struct DispatchReservationGuard<'a> {
    arbiter: &'a ActionArbiter,
    receipt: Option<ActionReceipt>,
}

impl<'a> DispatchReservationGuard<'a> {
    fn new(arbiter: &'a ActionArbiter, receipt: &ActionReceipt) -> Self {
        Self {
            arbiter,
            receipt: Some(receipt.clone()),
        }
    }

    fn disarm(&mut self) {
        self.receipt = None;
    }
}

impl Drop for DispatchReservationGuard<'_> {
    fn drop(&mut self) {
        if let Some(receipt) = self.receipt.take() {
            self.arbiter
                .mark_terminal(&receipt, AdmittedTerminal::Indeterminate);
        }
    }
}

/// Validates and dispatches proposed actions without knowing a platform API.
pub struct ActionArbiter {
    config: ActionArbiterConfig,
    state: Mutex<ArbiterState>,
    delivery_resolver: Option<Arc<dyn DeliveryResolver>>,
}

impl fmt::Debug for ActionArbiter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ActionArbiter")
            .field("config", &self.config)
            .field("delivery_resolver", &self.delivery_resolver.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for ActionArbiter {
    fn default() -> Self {
        Self::new(ActionArbiterConfig::default())
    }
}

impl ActionArbiter {
    #[must_use]
    pub fn new(config: ActionArbiterConfig) -> Self {
        Self {
            config,
            state: Mutex::new(ArbiterState::default()),
            delivery_resolver: None,
        }
    }

    #[must_use]
    pub fn with_delivery_resolver(mut self, resolver: Arc<dyn DeliveryResolver>) -> Self {
        self.delivery_resolver = Some(resolver);
        self
    }

    #[must_use]
    pub const fn config(&self) -> &ActionArbiterConfig {
        &self.config
    }

    /// Performs all stateless checks.  Cooldown, rate, and idempotency state
    /// are reserved by [`Self::admit_at`].
    pub fn validate_at(
        &self,
        action: &ProposedAction,
        now: DateTime<Utc>,
    ) -> Result<(), ActionRejection> {
        action
            .validate()
            .map_err(|error| ActionRejection::Invalid {
                action_id: action.action_id(),
                error,
            })?;
        if let Some(issued_at) = action.issued_at() {
            let max_skew = chrono::Duration::from_std(self.config.max_clock_skew)
                .unwrap_or(chrono::Duration::MAX);
            if issued_at > now + max_skew {
                return Err(ActionRejection::Stale {
                    action_id: action.action_id(),
                    reason: StaleReason::FutureIssued { issued_at, now },
                });
            }
            if let Some(expires_at) = action.expires_at()
                && now >= expires_at
            {
                return Err(ActionRejection::Stale {
                    action_id: action.action_id(),
                    reason: StaleReason::Expired { expires_at, now },
                });
            }
            if let Some(max_age) = self.config.max_action_age {
                let max_age = chrono::Duration::from_std(max_age).unwrap_or(chrono::Duration::MAX);
                if now - issued_at > max_age {
                    return Err(ActionRejection::Stale {
                        action_id: action.action_id(),
                        reason: StaleReason::TooOld { issued_at, now },
                    });
                }
            }
            if let Some(generation) = action.generation()
                && generation != self.config.generation
            {
                return Err(ActionRejection::Stale {
                    action_id: action.action_id(),
                    reason: StaleReason::GenerationMismatch {
                        expected: self.config.generation,
                        actual: generation,
                    },
                });
            }
        }

        let scope = action.scope();
        if let Some(capability) = capability_for(action)
            && !self.config.capabilities.supports(capability, scope)
        {
            return Err(ActionRejection::CapabilityUnavailable {
                action_id: action.action_id(),
                capability,
            });
        }
        // The turn ceiling applies to **acts** — the actions whose effect the
        // host declares — and to nothing else. That exemption is now a name
        // (`ActionClass::Expression` / `::Commitment` / `::Silence`) rather than
        // the accident it used to be, when the check happened to be written as
        // `if let ProposedAction::Act(..)`. See the ledger §1.2 and §6.1:
        // expression is Core's own typed payload, and a turn that read a
        // stranger's text must still be able to answer the person talking to
        // her. Widening the ceiling to cover expression would take that away.
        //
        // A `UseTool` capability only says that this host exposes tools; the
        // intent names a specific tool, and Core cannot judge a call it has no
        // declaration for. An undeclared tool therefore fails closed, which
        // also means a hallucinated or injected tool name cannot reach the
        // environment on the strength of the capability alone.
        if let crate::action::types::ActionClass::Act { tool_name } = action.classify() {
            let Some(effect) = self.config.capabilities.effect_of(tool_name) else {
                return Err(ActionRejection::Unauthorized {
                    action_id: action.action_id(),
                    reason: format!("tool `{tool_name}` is not declared by this host"),
                });
            };
            if !effect.within(self.config.effect_ceiling) {
                return Err(ActionRejection::Unauthorized {
                    action_id: action.action_id(),
                    reason: format!(
                        "tool `{tool_name}` reaches {effect:?}, beyond this turn's {:?} ceiling",
                        self.config.effect_ceiling
                    ),
                });
            }
        }
        if let Err(failure) = self.config.authorization.permits(action) {
            let action_id = action.action_id();
            return match failure {
                AuthorizationFailure::ScopeNotAllowed => {
                    Err(ActionRejection::ScopeNotAllowed { action_id, scope })
                }
                AuthorizationFailure::PersonScopeRequiresActor { person_id } => {
                    Err(ActionRejection::Unauthorized {
                        action_id,
                        reason: format!(
                            "action targets person {person_id} but was not initiated by them"
                        ),
                    })
                }
                other => Err(ActionRejection::Unauthorized {
                    action_id,
                    reason: other.to_string(),
                }),
            };
        }
        Ok(())
    }

    /// Atomically reserves idempotency, cooldown, rate, and daily-limit
    /// state.  The port is called only after this method succeeds.
    pub fn admit_at(
        &self,
        action: &ProposedAction,
        now: DateTime<Utc>,
    ) -> Result<ActionReceipt, ActionRejection> {
        self.validate_at(action, now)?;
        let Some(key) = action.idempotency_key() else {
            return Ok(ActionReceipt {
                action_id: None,
                idempotency_key: None,
                admitted_at: now,
            });
        };
        let action_id = action.action_id();
        let scope = action.scope();
        let mut state = lock_arbiter_state(&self.state);

        if let Some(original) = state.admitted_keys.get(key).copied() {
            return Err(ActionRejection::Duplicate {
                action_id,
                idempotency_key: key.to_owned(),
                original_action_id: original.action_id,
            });
        }
        if self.config.cooldown > Duration::ZERO {
            let cooldown =
                chrono::Duration::from_std(self.config.cooldown).unwrap_or(chrono::Duration::MAX);
            if let Some(last) = state.last_by_scope.get(&scope).copied() {
                let retry_at = last + cooldown;
                if now < retry_at {
                    return Err(ActionRejection::CooldownActive {
                        action_id,
                        scope,
                        retry_at,
                    });
                }
            }
            // 冷却已经过去的条目没有任何用（查一次只会得出"不拦"），却一直占着
            // 名额。不清理的话这张表只增不减：4096 个会话之后每个**新**会话都会被
            // 拒绝——而且报的是"幂等状态已满"，条件和原因都不对。
            if state.last_by_scope.len() >= MAX_TRACKED_ACTION_SCOPES {
                state.last_by_scope.retain(|_, last| now < *last + cooldown);
            }
            if state.last_by_scope.len() >= MAX_TRACKED_ACTION_SCOPES
                && !state.last_by_scope.contains_key(&scope)
            {
                return Err(ActionRejection::CooldownStateFull { action_id });
            }
        }

        if let Some(rate_limit) = self.config.rate_limit {
            if rate_limit.max_actions == 0 || rate_limit.window.is_zero() {
                return Err(ActionRejection::RateLimitExceeded {
                    action_id,
                    retry_at: now,
                });
            }
            let window =
                chrono::Duration::from_std(rate_limit.window).unwrap_or(chrono::Duration::MAX);
            while state
                .rate_events
                .front()
                .is_some_and(|timestamp| *timestamp + window <= now)
            {
                state.rate_events.pop_front();
            }
            if state.rate_events.len() >= rate_limit.max_actions as usize {
                let retry_at = state
                    .rate_events
                    .front()
                    .copied()
                    .map(|timestamp| timestamp + window)
                    .unwrap_or(now);
                return Err(ActionRejection::RateLimitExceeded {
                    action_id,
                    retry_at,
                });
            }
            if state.rate_events.len() >= MAX_RATE_LIMIT_WINDOW_ENTRIES {
                return Err(ActionRejection::RateLimitExceeded {
                    action_id,
                    retry_at: now,
                });
            }
        }

        let today = now.date_naive();
        if state.daily_date != Some(today) {
            state.daily_date = Some(today);
            state.daily_count = 0;
        }
        if let Some(limit) = self.config.daily_limit
            && state.daily_count >= limit
        {
            return Err(ActionRejection::DailyLimitExceeded { action_id, limit });
        }

        if state.admitted_keys.len() >= MAX_TRACKED_ACTION_KEYS {
            let Some(terminal_index) = state.admitted_key_order.iter().position(|candidate| {
                state
                    .admitted_keys
                    .get(candidate)
                    .is_some_and(|admitted| admitted.terminal.is_some())
            }) else {
                return Err(ActionRejection::IdempotencyStateFull { action_id });
            };
            if let Some(oldest_terminal) = state.admitted_key_order.remove(terminal_index) {
                state.admitted_keys.remove(&oldest_terminal);
            }
        }
        let key = key.to_owned();
        state.admitted_keys.insert(
            key.clone(),
            AdmittedAction {
                action_id: action_id.unwrap_or_default(),
                terminal: None,
            },
        );
        state.admitted_key_order.push_back(key.clone());
        if self.config.cooldown > Duration::ZERO {
            state.last_by_scope.insert(scope, now);
        }
        if self.config.rate_limit.is_some() {
            state.rate_events.push_back(now);
        }
        state.daily_count = state.daily_count.saturating_add(1);
        Ok(ActionReceipt {
            action_id,
            idempotency_key: Some(key),
            admitted_at: now,
        })
    }

    fn mark_terminal(&self, receipt: &ActionReceipt, terminal: AdmittedTerminal) {
        let (Some(key), Some(action_id)) = (&receipt.idempotency_key, receipt.action_id) else {
            return;
        };
        let mut state = lock_arbiter_state(&self.state);
        if let Some(admitted) = state.admitted_keys.get_mut(key)
            && admitted.action_id == action_id
        {
            admitted.terminal = Some(terminal);
        }
    }

    fn release_reservation(&self, receipt: &ActionReceipt) {
        let (Some(key), Some(action_id)) = (&receipt.idempotency_key, receipt.action_id) else {
            return;
        };
        let mut state = lock_arbiter_state(&self.state);
        if state
            .admitted_keys
            .get(key)
            .is_some_and(|admitted| admitted.action_id == action_id)
        {
            state.admitted_keys.remove(key);
            state
                .admitted_key_order
                .retain(|candidate| candidate != key);
        }
    }

    pub(crate) fn terminal_outcome(
        &self,
        idempotency_key: &str,
        original_action_id: ActionId,
    ) -> Option<AdmittedTerminal> {
        lock_arbiter_state(&self.state)
            .admitted_keys
            .get(idempotency_key)
            .filter(|admitted| admitted.action_id == original_action_id)
            .and_then(|admitted| admitted.terminal)
    }

    /// Dispatches using the current wall clock.
    pub async fn dispatch(&self, action: ProposedAction, port: &dyn ActionPort) -> ActionResult {
        self.dispatch_at(action, port, Utc::now()).await
    }

    /// Dispatches using the current wall clock with a bounded host execution
    /// budget. A timeout after admission is returned as an indeterminate
    /// outcome, and the reservation guard prevents the same action from being
    /// replayed while its platform result is unknown.
    ///
    /// The budget is armed for **every** host that declares
    /// [`ExecutionTimer::Declared`]: how long a host may occupy the runtime
    /// worker is a safety property, not a function of which executor it happens
    /// to run on. It is enforced with Tokio's timer (the same requirement the
    /// Mind snapshot budget already has). A host that has **not** declared a
    /// timer gets [`ActionRejection::ExecutionTimerUnavailable`] instead of a
    /// silently unbounded wait — and instead of a panic when it drives Core
    /// from an executor with no reactor.
    pub async fn dispatch_with_timeout(
        &self,
        action: ProposedAction,
        port: &dyn ActionPort,
        timeout: Duration,
    ) -> ActionResult {
        self.dispatch_at_with_timeout(action, port, Utc::now(), Some(timeout))
            .await
    }

    /// Deterministic dispatch entry point used by tests and schedulers.
    pub async fn dispatch_at(
        &self,
        action: ProposedAction,
        port: &dyn ActionPort,
        now: DateTime<Utc>,
    ) -> ActionResult {
        self.dispatch_at_with_timeout(action, port, now, None).await
    }

    async fn dispatch_at_with_timeout(
        &self,
        action: ProposedAction,
        port: &dyn ActionPort,
        now: DateTime<Utc>,
        execution_timeout: Option<Duration>,
    ) -> ActionResult {
        // 宿主必须先**显式声明**它提供执行计时器，Core 才谈得上兑现预算。这个检查
        // 放在动作校验之前：它是这一次调用的静态前提（宿主配置），与动作本身对错
        // 无关，而且它必须**先于任何 await** 返回——宿主的配置错误不能表现为
        // "sometimes panics"。
        //
        // 三种形态只允许一种：声明了 → 用 Tokio 定时器兑现（下面）；没声明又要预算
        // → 就是这个显式拒绝；**不允许**按"有没有 reactor"猜（那会让单个宿主把一条
        // 安全性质变成可选），也不允许 panic（宿主配错不该炸掉进程）。
        if let Some(timeout) = execution_timeout
            && self.config.execution_timer == ExecutionTimer::Undeclared
        {
            return ActionResult::Rejected(ActionRejection::ExecutionTimerUnavailable {
                action_id: action.action_id(),
                timeout_ms: timeout.as_millis(),
            });
        }
        // Reject malformed, stale, unauthorized, or unsupported actions before
        // consulting a host resolver. This keeps validation and authorization
        // independent from target availability and avoids leaking resolver
        // information to callers that could not execute the action anyway.
        if let Err(rejection) = self.validate_at(&action, now) {
            return ActionResult::Rejected(rejection);
        }
        // 执行预算是**所有声明了计时器的宿主**都成立的安全性质：一个挂死的适配器
        // 不能永久占住 runtime worker。兑现预算用的是 Tokio 的定时器（`runtime.rs`
        // 的 Mind snapshot 预算早已是同一前提）。
        let execution_deadline =
            execution_timeout.map(|timeout| (Instant::now() + timeout, timeout));
        // 只有"说给某个人"才需要先把人解析成一个当前可投递的会话；
        // 回复的落点已经是会话本身。
        if let ProposedAction::Speak(speak) = &action
            && let Some(person_id) = speak.person_id()
            && let Some(resolver) = &self.delivery_resolver
        {
            let resolution = match execution_deadline {
                Some((deadline, timeout)) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(remaining, resolver.resolve(person_id)).await {
                        Ok(resolution) => resolution,
                        Err(_) => {
                            return ActionResult::Rejected(
                                ActionRejection::DeliveryResolutionFailed {
                                    action_id: Some(speak.action_id()),
                                    error: format!(
                                        "delivery resolution timed out after {}ms",
                                        timeout.as_millis()
                                    ),
                                },
                            );
                        }
                    }
                }
                None => resolver.resolve(person_id).await,
            };
            match resolution {
                Ok(_route) => {}
                Err(DeliveryResolutionError::Unavailable { person_id }) => {
                    return ActionResult::Rejected(ActionRejection::TargetUnavailable {
                        action_id: Some(speak.action_id()),
                        person_id,
                    });
                }
                Err(error) => {
                    return ActionResult::Rejected(ActionRejection::DeliveryResolutionFailed {
                        action_id: Some(speak.action_id()),
                        error: error.to_string(),
                    });
                }
            }
        }

        if matches!(action, ProposedAction::Noop) {
            return ActionResult::Noop;
        }
        let receipt = match self.admit_at(&action, now) {
            Ok(receipt) => receipt,
            Err(rejection) => return ActionResult::Rejected(rejection),
        };
        let mut cancellation_guard = DispatchReservationGuard::new(self, &receipt);
        // **唯一的分流点。** 端口的两个方法各有自己的返回值类型，所以"这个动作该
        // 调哪个方法"必须在编译期就定下来——这里靠 `port_call` 的**无兜底 match**
        // 拿到带类型的载荷，而不是先调用再判断返回值对不对。
        let port_call: std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<ActionOutcome, ActionPortError>>
                    + Send
                    + '_,
            >,
        > = match action.port_call() {
            crate::action::types::PortCall::Speak(speak) => Box::pin(async move {
                port.execute_expression(speak)
                    .await
                    .map(PortAnswer::into_outcome)
            }),
            crate::action::types::PortCall::Act(tool) => {
                Box::pin(async move { port.execute_act(tool).await.map(PortAnswer::into_outcome) })
            }
            // 沉默在派发之前就返回了（`PropertyAction::Noop` 那条早退）。真走到
            // 这里说明有人绕过了它：什么都不做，也不要假装端口回答了什么。
            crate::action::types::PortCall::Silence => Box::pin(async {
                Ok(ActionOutcome::Deferred {
                    reason: "silence".to_owned(),
                })
            }),
        };
        let execution = match execution_deadline {
            Some((deadline, timeout)) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(remaining, port_call).await {
                    Ok(execution) => execution,
                    Err(_) => {
                        // The adapter future has been cancelled. Conservatively
                        // retain the reservation as indeterminate; a caller can
                        // inspect the returned result without issuing a blind
                        // duplicate retry.
                        self.mark_terminal(&receipt, AdmittedTerminal::Indeterminate);
                        cancellation_guard.disarm();
                        return ActionResult::Executed {
                            receipt,
                            outcome: indeterminate_for(
                                &action,
                                format!(
                                    "action execution timed out after {}ms",
                                    timeout.as_millis()
                                ),
                            ),
                        };
                    }
                }
            }
            None => port_call.await,
        };
        // From this point on the result is available and no further await can
        // cancel the dispatch before its terminal state is recorded.
        cancellation_guard.disarm();
        match execution {
            Ok(outcome) => {
                // 终态由**契约**决定，不是由"哪些变体碰巧长这样"决定。
                //
                // 这里没有"形状对不对"的校验，因为**不可能不对**：端口是按
                // `port_call` 给出的类型调用的，表达方法只能回表达的结果
                // （`PortAnswer<ExpressionOutcome>`），作为方法只能回作为的结果。
                // 台账 §6.4 要的"两套契约"，现在是签名而不是判据。
                match &outcome {
                    ActionOutcome::Expression(ExpressionOutcome::Delivered { .. })
                    | ActionOutcome::Act(ActOutcome::ToolCompleted { .. }) => {
                        self.mark_terminal(&receipt, AdmittedTerminal::Succeeded);
                    }
                    ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate {
                        ..
                    })
                    | ActionOutcome::Act(ActOutcome::Indeterminate { .. }) => {
                        self.mark_terminal(&receipt, AdmittedTerminal::Indeterminate);
                    }
                    ActionOutcome::Act(ActOutcome::ToolFailed { .. }) => {
                        self.mark_terminal(&receipt, AdmittedTerminal::Failed);
                    }
                    // 共用的那一档：释放预约，什么都不留。
                    ActionOutcome::Deferred { .. } => {
                        self.release_reservation(&receipt);
                    }
                }
                ActionResult::Executed { receipt, outcome }
            }
            Err(error) => {
                if error.retryable {
                    self.release_reservation(&receipt);
                } else {
                    self.mark_terminal(&receipt, AdmittedTerminal::Failed);
                }
                ActionResult::Failed { receipt, error }
            }
        }
    }
}

/// 超时 / 被取消时按**契约**给出的"结果未知"。
///
/// 两种契约都需要这一档：表达的不确定是"她可能说出去了"，作为的不确定是"动作
/// 可能已经跑了"。它们要回答的问题不同，所以载荷也不同——以前这里对工具也返回
/// 表达形状的载荷（一个只有 `conversation_id` 的"工具结果"）。
fn indeterminate_for(action: &ProposedAction, reason: String) -> ActionOutcome {
    match action.classify() {
        crate::action::types::ActionClass::Expression { .. } => {
            ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate {
                reason,
                conversation_id: match action.scope() {
                    ActionScope::Conversation(conversation_id) => Some(conversation_id),
                    ActionScope::Person(_) | ActionScope::Global => None,
                },
            })
        }
        crate::action::types::ActionClass::Act { tool_name } => {
            ActionOutcome::Act(ActOutcome::Indeterminate {
                operation: tool_name.to_owned(),
                reason,
            })
        }
        // `Noop` 在派发之前就返回了；真走到这里说明有人绕过了那条早退。
        crate::action::types::ActionClass::Silence => ActionOutcome::Deferred { reason },
    }
}

fn capability_for(action: &ProposedAction) -> Option<ActionCapability> {
    match action {
        ProposedAction::Speak(_) => Some(ActionCapability::Speak),
        ProposedAction::Act(_) => Some(ActionCapability::Act),
        ProposedAction::Noop => None,
    }
}

impl fmt::Display for AuthorizationFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ActionNotAllowed => formatter.write_str("action type is not allowed"),
            Self::ActorNotAllowed { actor } => write!(formatter, "actor {actor:?} is not allowed"),
            Self::OwnerRequired { owner, actor } => {
                write!(formatter, "owner {owner} is required, actor is {actor:?}")
            }
            Self::ScopeNotAllowed => formatter.write_str("target scope is not allowed"),
            Self::PersonScopeRequiresActor { person_id } => {
                write!(
                    formatter,
                    "action targets person {person_id} but was not initiated by them"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::delivery::{DeliveryResolverFuture, DeliveryRoute};
    use crate::action::types::{ActionClass, ActionMetadata, PortCall, SpeakAction};
    use crate::proactive::ProactiveMotive;
    use crate::{ConversationKind, MessageContent};
    use chrono::Duration as ChronoDuration;
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    struct FakePort {
        calls: AtomicUsize,
    }

    impl ActionPort for FakePort {
        fn execute_expression<'a>(&'a self, _action: &'a SpeakAction) -> ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: None,
                    message_id: None,
                    conversation_id: None,
                }))
            })
        }
    }

    fn send_with_key(
        conversation: ConversationId,
        key: &str,
        issued_at: DateTime<Utc>,
    ) -> ProposedAction {
        let metadata =
            ActionMetadata::with_idempotency_key(key, issued_at).expect("valid metadata");
        ProposedAction::Speak(
            SpeakAction::reply_with_metadata(
                conversation,
                MessageContent::text("hello"),
                None,
                metadata,
            )
            .expect("valid action"),
        )
    }

    #[test]
    fn an_undeclared_tool_is_refused_and_a_declared_one_respects_the_ceiling() {
        // The `UseTool` capability only says this host exposes tools. A call
        // names a specific tool, so the host has to declare that tool — and a
        // name nobody declared must not reach the environment on the strength
        // of the capability alone.
        let conversation_id = ConversationId::new();
        let scope = ActionScope::Conversation(conversation_id);
        let tool_action = |name: &str| {
            ProposedAction::Act(
                crate::ActAction::new(name, "{}", scope).expect("valid tool action"),
            )
        };
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(ActionDescriptor::tool(
            "web.search",
            EffectScope::read(),
            true,
        ));
        capabilities.actions.push(ActionDescriptor::tool(
            "memory.remember",
            EffectScope::own_state(),
            false,
        ));
        capabilities.actions.push(ActionDescriptor::tool(
            "group.message.send",
            EffectScope::outward(),
            false,
        ));

        let arbiter =
            ActionArbiter::new(ActionArbiterConfig::default().with_capabilities(capabilities));

        // Declared and within the default ceiling: admitted.
        arc_ok(
            &arbiter,
            &tool_action("web.search"),
            "declared read-only tool",
        );
        arc_ok(
            &arbiter,
            &tool_action("group.message.send"),
            "declared outbound tool",
        );

        // Never declared: refused, whatever the capability says.
        let refusal = arbiter
            .validate_at(&tool_action("made.up.tool"), Utc::now())
            .expect_err("an undeclared tool must be refused");
        assert!(
            matches!(&refusal, ActionRejection::Unauthorized { reason, .. }
                if reason.contains("not declared")),
            "unexpected refusal: {refusal:?}"
        );
    }

    #[test]
    fn a_turn_ceiling_refuses_a_tool_whose_effects_reach_further() {
        let conversation_id = ConversationId::new();
        let scope = ActionScope::Conversation(conversation_id);
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(ActionDescriptor::tool(
            "web.search",
            EffectScope::read(),
            true,
        ));
        capabilities.actions.push(ActionDescriptor::tool(
            "memory.remember",
            EffectScope::own_state(),
            false,
        ));
        capabilities.actions.push(ActionDescriptor::tool(
            "group.message.send",
            EffectScope::outward(),
            false,
        ));

        // A turn that took in text written by someone else may still read and
        // may still change the acting person's own state — but it must not
        // speak in her name.
        let arbiter = ActionArbiter::new(ActionArbiterConfig {
            capabilities,
            effect_ceiling: EffectScope::own_state(),
            ..ActionArbiterConfig::default()
        });
        let action = |name: &str| {
            ProposedAction::Act(
                crate::ActAction::new(name, "{}", scope).expect("valid tool action"),
            )
        };
        arc_ok(&arbiter, &action("web.search"), "read-only stays allowed");
        arc_ok(
            &arbiter,
            &action("memory.remember"),
            "user-scoped stays allowed",
        );
        let refusal = arbiter
            .validate_at(&action("group.message.send"), Utc::now())
            .expect_err("an outbound tool must exceed a user-scoped ceiling");
        assert!(
            matches!(&refusal, ActionRejection::Unauthorized { reason, .. }
                if reason.contains("beyond this turn's")),
            "unexpected refusal: {refusal:?}"
        );
    }

    /// Asserts a proposed action is admitted, with a readable failure.
    fn arc_ok(arbiter: &ActionArbiter, action: &ProposedAction, what: &str) {
        if let Err(rejection) = arbiter.validate_at(action, Utc::now()) {
            panic!("{what} should be admitted, got {rejection:?}");
        }
    }

    #[test]
    fn capability_and_authorization_are_checked_before_admission() {
        let conversation = ConversationId::new();
        let action = send_with_key(conversation, "capability", Utc::now());
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::empty()),
        );
        assert!(matches!(
            arbiter.admit_at(&action, Utc::now()),
            Err(ActionRejection::CapabilityUnavailable {
                capability: ActionCapability::Speak,
                ..
            })
        ));

        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(EnvironmentCapabilities::all())
                .with_authorization(AuthorizationPolicy::deny_all().allow_speak(false)),
        );
        assert!(matches!(
            arbiter.admit_at(&action, Utc::now()),
            Err(ActionRejection::Unauthorized { .. })
        ));
    }

    #[test]
    fn environment_all_exposes_every_platform_neutral_action_capability() {
        let capabilities = EnvironmentCapabilities::all();
        for capability in [ActionCapability::Speak, ActionCapability::Act] {
            assert!(capabilities.supports(capability, ActionScope::Global));
        }
    }

    /// 能力枚举收口成两个，**第五步之后线上取值也是新词汇**。
    ///
    /// 第四步当时只改类型名、线上保留旧拼写（`send_message` / `use_tool`），因为
    /// 那时还没有查过"这些字符串到底有没有落盘"。第五步查过了：**没有**——能力每轮
    /// 现建、不落盘，`PlannerInput` 也不进提示词，所以换拼写没有任何历史数据会读不出。
    /// 第五步的数据归一化之后，别名也一并删掉了：**一个概念只有一个拼写**。
    ///
    /// 这条测试钉住两件事：写出去与读回来都只有新词，旧拼写读不出来。
    #[test]
    fn the_capability_wire_has_one_spelling_per_concept() {
        // 写出去的是新词。
        assert_eq!(
            serde_json::to_value(ActionCapability::Speak).expect("serialize"),
            serde_json::json!("speak")
        );
        assert_eq!(
            serde_json::to_value(ActionCapability::Act).expect("serialize"),
            serde_json::json!("act")
        );
        // 旧拼写读不出来：能力从不落盘，没有需要迁就的历史数据。
        for legacy in ["send_message", "reach_out", "use_tool"] {
            assert!(
                serde_json::from_value::<ActionCapability>(serde_json::json!(legacy)).is_err(),
                "旧拼写 {legacy} 不该还能读出来"
            );
        }
        // 显示名与线上名一致：日志不再出现旧词汇。
        assert_eq!(ActionCapability::Speak.as_str(), "speak");
        assert_eq!(ActionCapability::Act.as_str(), "act");
        assert_eq!(ActionCapability::Speak.to_string(), "speak");
    }

    /// 工具是**按名字**声明与查询的，不是一个工具一个能力变体。
    ///
    /// 这条测试守的是那个设计决定本身：`call.start` 这类工具必须能被
    /// `declares_tool` 查到，而查它**不需要**任何专属能力（Core 里也没有）。
    #[test]
    fn tool_declarations_are_queried_by_name() {
        let capabilities = EnvironmentCapabilities::new([
            ActionDescriptor::tool("call.start", EffectScope::outward(), false),
            ActionDescriptor::tool("time.now", EffectScope::read(), false),
        ]);
        assert!(capabilities.declares_tool("call.start"));
        assert!(capabilities.declares_tool("time.now"));
        assert!(!capabilities.declares_tool("call.end"));
        // 声明了工具就等于声明了 `UseTool`，不需要额外能力。
        assert!(capabilities.supports(ActionCapability::Act, ActionScope::Global));
        assert_eq!(
            capabilities.effect_of("call.start"),
            Some(EffectScope::outward())
        );
    }

    #[test]
    fn stale_generation_and_expiry_are_rejected() {
        let now = Utc::now();
        let metadata =
            ActionMetadata::with_idempotency_key("stale", now - ChronoDuration::seconds(5))
                .expect("metadata")
                .with_generation(7)
                .with_expiry(Some(now - ChronoDuration::seconds(1)));
        let action = ProposedAction::Speak(
            SpeakAction::reply_with_metadata(
                ConversationId::new(),
                MessageContent::text("hello"),
                None,
                metadata,
            )
            .expect("action should be structurally valid"),
        );
        let arbiter = ActionArbiter::new(ActionArbiterConfig::default().with_generation(7));
        assert!(matches!(
            arbiter.validate_at(&action, now),
            Err(ActionRejection::Stale {
                reason: StaleReason::Expired { .. },
                ..
            })
        ));

        let metadata =
            ActionMetadata::with_idempotency_key("generation", now).expect("valid metadata");
        let action = ProposedAction::Speak(
            SpeakAction::reply_with_metadata(
                ConversationId::new(),
                MessageContent::text("hello"),
                None,
                metadata.with_generation(3),
            )
            .expect("action"),
        );
        let arbiter = ActionArbiter::new(ActionArbiterConfig::default().with_generation(2));
        assert!(matches!(
            arbiter.validate_at(&action, now),
            Err(ActionRejection::Stale {
                reason: StaleReason::GenerationMismatch { .. },
                ..
            })
        ));
    }

    #[test]
    fn cooldown_rate_daily_and_idempotency_are_bounded() {
        let now = Utc::now();
        let conversation = ConversationId::new();
        let config = ActionArbiterConfig::default()
            .with_cooldown(Duration::from_secs(30))
            .with_rate_limit(Some(RateLimit::new(2, Duration::from_secs(60))))
            .with_daily_limit(Some(3));
        let arbiter = ActionArbiter::new(config.with_capabilities(EnvironmentCapabilities::all()));
        let first = send_with_key(conversation, "first", now);
        arbiter.admit_at(&first, now).expect("first admission");
        assert!(matches!(
            arbiter.admit_at(&send_with_key(conversation, "duplicate", now), now),
            Err(ActionRejection::CooldownActive { .. })
        ));

        let later = now + ChronoDuration::seconds(31);
        let second = send_with_key(conversation, "second", later);
        arbiter.admit_at(&second, later).expect("second admission");
        assert!(matches!(
            arbiter.admit_at(&send_with_key(conversation, "second", later), later),
            Err(ActionRejection::Duplicate { .. })
        ));
        assert!(matches!(
            arbiter.admit_at(&send_with_key(ConversationId::new(), "third", later), later),
            Err(ActionRejection::RateLimitExceeded { .. })
        ));
    }

    #[test]
    fn daily_limit_rejects_after_the_configured_count() {
        let now = Utc::now();
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(EnvironmentCapabilities::all())
                .with_daily_limit(Some(1)),
        );
        arbiter
            .admit_at(
                &send_with_key(ConversationId::new(), "daily-first", now),
                now,
            )
            .expect("first action should fit the daily budget");
        assert!(matches!(
            arbiter.admit_at(
                &send_with_key(ConversationId::new(), "daily-second", now),
                now,
            ),
            Err(ActionRejection::DailyLimitExceeded { limit: 1, .. })
        ));
    }

    #[test]
    fn expired_scope_cooldowns_are_reclaimed_before_the_capacity_check() {
        // `last_by_scope` 只增不删：冷却早已过去的条目永远占着名额，4096 个会话
        // 之后每个**新**会话都会被拒，报的还是"幂等状态已满"。
        let now = Utc::now();
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(EnvironmentCapabilities::all())
                .with_cooldown(std::time::Duration::from_secs(60)),
        );
        {
            let mut state = lock_arbiter_state(&arbiter.state);
            let expired = now - ChronoDuration::hours(1);
            for _ in 0..MAX_TRACKED_ACTION_SCOPES {
                state
                    .last_by_scope
                    .insert(ActionScope::Conversation(ConversationId::new()), expired);
            }
        }
        let fresh = ConversationId::new();
        arbiter
            .admit_at(&send_with_key(fresh, "fresh-scope", now), now)
            .expect("冷却已过期的名额应当被回收，而不是把新会话拒之门外");
    }

    #[test]
    fn idempotency_history_evicts_the_oldest_key_at_capacity() {
        let now = Utc::now();
        let conversation = ConversationId::new();
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        );
        let mut oldest_receipt = None;
        for index in 0..MAX_TRACKED_ACTION_KEYS {
            let receipt = arbiter
                .admit_at(
                    &send_with_key(conversation, &format!("bounded-{index}"), now),
                    now,
                )
                .expect("history entry should fit");
            if index == 0 {
                oldest_receipt = Some(receipt.clone());
            }
            arbiter.mark_terminal(&receipt, AdmittedTerminal::Succeeded);
        }

        arbiter
            .admit_at(&send_with_key(conversation, "newest", now), now)
            .expect("a full history should evict its oldest entry");
        assert!(matches!(
            arbiter.admit_at(&send_with_key(conversation, "newest", now), now),
            Err(ActionRejection::Duplicate { .. })
        ));
        let replacement = arbiter
            .admit_at(&send_with_key(conversation, "bounded-0", now), now)
            .expect("the oldest idempotency key should have been evicted");
        arbiter.release_reservation(
            &oldest_receipt.expect("the oldest admission receipt should be recorded"),
        );
        assert!(matches!(
            arbiter.admit_at(&send_with_key(conversation, "bounded-0", now), now),
            Err(ActionRejection::Duplicate {
                original_action_id,
                ..
            }) if Some(original_action_id) == replacement.action_id
        ));
    }

    #[test]
    fn idempotency_history_never_evicts_in_flight_reservations() {
        let now = Utc::now();
        let conversation = ConversationId::new();
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        );
        for index in 0..MAX_TRACKED_ACTION_KEYS {
            arbiter
                .admit_at(
                    &send_with_key(conversation, &format!("in-flight-{index}"), now),
                    now,
                )
                .expect("in-flight reservation should fit");
        }

        assert!(matches!(
            arbiter.admit_at(&send_with_key(conversation, "overflow", now), now),
            Err(ActionRejection::IdempotencyStateFull { .. })
        ));
        assert!(matches!(
            arbiter.admit_at(&send_with_key(conversation, "in-flight-0", now), now),
            Err(ActionRejection::Duplicate { .. })
        ));
    }

    struct DeferredPort;

    impl ActionPort for DeferredPort {
        fn execute_expression<'a>(&'a self, _action: &'a SpeakAction) -> ExpressionPortFuture<'a> {
            Box::pin(async {
                Ok(PortAnswer::Deferred {
                    reason: "temporarily offline".to_owned(),
                })
            })
        }
    }

    struct IndeterminatePort {
        calls: AtomicUsize,
    }

    impl ActionPort for IndeterminatePort {
        fn execute_expression<'a>(&'a self, _action: &'a SpeakAction) -> ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(PortAnswer::Outcome(
                    ExpressionOutcome::DeliveryIndeterminate {
                        reason: "transport outcome unknown".to_owned(),
                        conversation_id: None,
                    },
                ))
            })
        }
    }

    struct FailingPort {
        calls: AtomicUsize,
        retryable: bool,
    }

    impl ActionPort for FailingPort {
        fn execute_expression<'a>(&'a self, _action: &'a SpeakAction) -> ExpressionPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let retryable = self.retryable;
            Box::pin(async move { Err(ActionPortError::new("adapter_failure", retryable)) })
        }

        fn execute_act<'a>(&'a self, _action: &'a ActAction) -> ActPortFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let retryable = self.retryable;
            Box::pin(async move { Err(ActionPortError::new("adapter_failure", retryable)) })
        }
    }

    struct PendingPort {
        entered: Arc<Notify>,
    }

    impl ActionPort for PendingPort {
        fn execute_expression<'a>(&'a self, _action: &'a SpeakAction) -> ExpressionPortFuture<'a> {
            let entered = Arc::clone(&self.entered);
            Box::pin(async move {
                entered.notify_one();
                pending::<Result<PortAnswer<ExpressionOutcome>, ActionPortError>>().await
            })
        }
    }

    #[tokio::test]
    async fn cancellation_after_admission_marks_the_reservation_indeterminate() {
        let now = Utc::now();
        let action = send_with_key(ConversationId::new(), "cancelled-dispatch", now);
        let action_id = action.action_id().expect("message action has an id");
        let arbiter = Arc::new(ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        ));
        let entered = Arc::new(Notify::new());
        let port = Arc::new(PendingPort {
            entered: Arc::clone(&entered),
        });
        let dispatch_arbiter = Arc::clone(&arbiter);
        let dispatch_action = action.clone();
        let dispatch_port = Arc::clone(&port);
        let dispatch = tokio::spawn(async move {
            dispatch_arbiter
                .dispatch_at(dispatch_action, dispatch_port.as_ref(), now)
                .await
        });

        entered.notified().await;
        dispatch.abort();
        assert!(
            dispatch
                .await
                .expect_err("the pending dispatch should be cancelled")
                .is_cancelled()
        );
        assert_eq!(
            arbiter.terminal_outcome("cancelled-dispatch", action_id),
            Some(AdmittedTerminal::Indeterminate)
        );
        let replay_port = FakePort {
            calls: AtomicUsize::new(0),
        };
        assert!(matches!(
            arbiter.dispatch_at(action, &replay_port, now).await,
            ActionResult::Rejected(ActionRejection::Duplicate {
                original_action_id,
                ..
            }) if original_action_id == action_id
        ));
        assert_eq!(replay_port.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn indeterminate_delivery_is_terminal_without_being_successful() {
        let now = Utc::now();
        let action = send_with_key(ConversationId::new(), "terminal-unknown", now);
        let action_id = action.action_id().expect("message action has an id");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        );
        let port = IndeterminatePort {
            calls: AtomicUsize::new(0),
        };

        let first = arbiter.dispatch_at(action.clone(), &port, now).await;
        assert!(matches!(
            first,
            ActionResult::Executed {
                outcome: ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate { .. }),
                ..
            }
        ));
        assert!(!first.is_success());
        assert_eq!(
            arbiter.terminal_outcome("terminal-unknown", action_id),
            Some(AdmittedTerminal::Indeterminate)
        );
        assert!(matches!(
            arbiter.dispatch_at(action, &port, now).await,
            ActionResult::Rejected(ActionRejection::Duplicate { .. })
        ));
        assert_eq!(port.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn only_retryable_port_errors_release_the_idempotency_reservation() {
        let now = Utc::now();
        let action = send_with_key(ConversationId::new(), "port-error-policy", now);
        let action_id = action.action_id().expect("message action has an id");
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        );
        let terminal = FailingPort {
            calls: AtomicUsize::new(0),
            retryable: false,
        };

        assert!(matches!(
            arbiter.dispatch_at(action.clone(), &terminal, now).await,
            ActionResult::Failed {
                error: ActionPortError {
                    retryable: false,
                    ..
                },
                ..
            }
        ));
        assert_eq!(
            arbiter.terminal_outcome("port-error-policy", action_id),
            Some(AdmittedTerminal::Failed)
        );
        assert!(matches!(
            arbiter.dispatch_at(action.clone(), &terminal, now).await,
            ActionResult::Rejected(ActionRejection::Duplicate { .. })
        ));
        assert_eq!(terminal.calls.load(Ordering::SeqCst), 1);

        let retryable_action =
            send_with_key(ConversationId::new(), "retryable-port-error-policy", now);
        let retryable = FailingPort {
            calls: AtomicUsize::new(0),
            retryable: true,
        };
        assert!(matches!(
            arbiter
                .dispatch_at(retryable_action.clone(), &retryable, now)
                .await,
            ActionResult::Failed {
                error: ActionPortError {
                    retryable: true,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            arbiter.dispatch_at(retryable_action, &retryable, now).await,
            ActionResult::Failed { .. }
        ));
        assert_eq!(retryable.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn deferred_delivery_releases_its_idempotency_reservation() {
        let now = Utc::now();
        let action = send_with_key(ConversationId::new(), "retry-deferred", now);
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        );
        assert!(matches!(
            arbiter
                .dispatch_at(action.clone(), &DeferredPort, now)
                .await,
            ActionResult::Executed {
                outcome: ActionOutcome::Deferred { .. },
                ..
            }
        ));
        let delivered = FakePort {
            calls: AtomicUsize::new(0),
        };
        assert!(matches!(
            arbiter.dispatch_at(action, &delivered, now).await,
            ActionResult::Executed {
                outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                ..
            }
        ));
        assert_eq!(delivered.calls.load(Ordering::SeqCst), 1);
    }

    struct UnavailableResolver;

    impl DeliveryResolver for UnavailableResolver {
        fn resolve<'a>(&'a self, person_id: PersonId) -> DeliveryResolverFuture<'a> {
            Box::pin(async move { Err(DeliveryResolutionError::Unavailable { person_id }) })
        }
    }

    struct PendingResolver;

    impl DeliveryResolver for PendingResolver {
        fn resolve<'a>(&'a self, _person_id: PersonId) -> DeliveryResolverFuture<'a> {
            Box::pin(pending())
        }
    }

    #[tokio::test]
    async fn bounded_dispatch_times_out_delivery_resolution_before_admission() {
        let person = PersonId::new();
        let action = ProposedAction::Speak(
            SpeakAction::proactive(
                person,
                MessageContent::text("hello"),
                ProactiveMotive::CheckIn,
                crate::SpeakMedium::Message,
            )
            .expect("action"),
        );
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(EnvironmentCapabilities::all())
                .with_execution_timer(ExecutionTimer::Declared),
        )
        .with_delivery_resolver(Arc::new(PendingResolver));
        let port = FakePort {
            calls: AtomicUsize::new(0),
        };

        assert!(matches!(
            arbiter
                .dispatch_with_timeout(action.clone(), &port, Duration::from_millis(10))
                .await,
            ActionResult::Rejected(ActionRejection::DeliveryResolutionFailed {
                error,
                ..
            }) if error.contains("timed out")
        ));
        assert_eq!(port.calls.load(Ordering::SeqCst), 0);

        let receipt = arbiter
            .admit_at(&action, Utc::now())
            .expect("resolver timeout must happen before idempotency admission");
        arbiter.release_reservation(&receipt);
    }

    /// 没有声明执行计时器的宿主，Core 不能把预算**静默**降级成"无预算等待"，
    /// 也不该当场 panic。
    ///
    /// 这条判据有三种历史形态，本用例只允许其中一种：
    /// 1. `execution_timeout.filter(|_| Handle::try_current().is_ok())`（旧）：非 Tokio
    ///    宿主上 `execution_deadline` 直接是 `None`，超时分支与 `Indeterminate` 路径
    ///    静默不可达——挂死的适配器永久阻塞该轮，调用方拿不到任何信号。
    /// 2. `7643dd0`：预算无条件上膛，于是没有 reactor 的宿主在
    ///    `tokio::time::timeout` 里 **panic**（`there is no reactor running`）。
    ///    这比静默好，但一个宿主漏配不该炸掉进程。
    /// 3. 现在：宿主必须显式声明（[`ExecutionTimer`]）。没声明又要求预算 → 返回
    ///    [`ActionRejection::ExecutionTimerUnavailable`]，且**在任何 await 之前**
    ///    就返回（所以下面那次 poll 是 Ready，不是 Pending，也不会 panic）。
    ///
    /// 变异验证：把"没声明就拒绝"改回 1（跳过预算）或 2（panic）都会让本用例变红。
    #[test]
    fn an_execution_budget_never_silently_disappears_without_a_declared_timer() {
        let action = send_with_key(ConversationId::new(), "no-reactor", Utc::now());
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        );
        assert_eq!(
            arbiter.config().execution_timer,
            ExecutionTimer::Undeclared,
            "默认必须是未声明，否则这条判据在默认配置下不成立"
        );
        let port = FakePort {
            calls: AtomicUsize::new(0),
        };
        // 没有 reactor：这个测试不是 `#[tokio::test]`，poll 用的是 noop waker。旧形态
        // 会在这里 panic，静默形态会在这一次 poll 里直接返回 `Executed`（端口是立即
        // 就绪的 fake）。
        let future = arbiter.dispatch_with_timeout(action, &port, Duration::from_secs(1));
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        let mut future = Box::pin(future);
        let polled = std::pin::Pin::new(&mut future).poll(&mut context);
        let std::task::Poll::Ready(result) = polled else {
            panic!("未声明计时器必须在任何 await 之前就被拒绝，而不是挂起");
        };
        match result {
            ActionResult::Rejected(ActionRejection::ExecutionTimerUnavailable {
                timeout_ms,
                ..
            }) => assert_eq!(timeout_ms, 1000),
            other => panic!("未声明计时器必须得到 typed error，得到的是 {other:?}"),
        }
        assert_eq!(port.calls.load(Ordering::SeqCst), 0);
    }

    /// 声明了计时器就必须照旧兑现预算：同样的 no-reactor 环境下用真 Tokio 定时器
    /// 是**另一个**测试的事（见 `bounded_dispatch_times_out_delivery_resolution_before_admission`）；
    /// 这里只钉住"声明把拒绝这条路关掉"。
    #[tokio::test]
    async fn a_declared_execution_timer_admits_the_budget() {
        let action = send_with_key(ConversationId::new(), "declared-timer", Utc::now());
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(EnvironmentCapabilities::all())
                .with_execution_timer(ExecutionTimer::Declared),
        );
        let port = FakePort {
            calls: AtomicUsize::new(0),
        };
        assert!(matches!(
            arbiter
                .dispatch_with_timeout(action, &port, Duration::from_secs(1))
                .await,
            ActionResult::Executed { .. }
        ));
        assert_eq!(port.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dispatch_resolves_target_before_calling_port_and_dedupes() {
        let person = PersonId::new();
        let action = ProposedAction::Speak(
            SpeakAction::proactive(
                person,
                MessageContent::text("hello"),
                ProactiveMotive::CheckIn,
                crate::SpeakMedium::Message,
            )
            .expect("action"),
        );
        let port = FakePort {
            calls: AtomicUsize::new(0),
        };
        let unavailable = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        )
        .with_delivery_resolver(Arc::new(UnavailableResolver));
        assert!(matches!(
            unavailable.dispatch(action.clone(), &port).await,
            ActionResult::Rejected(ActionRejection::TargetUnavailable { .. })
        ));
        assert_eq!(port.calls.load(Ordering::SeqCst), 0);

        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
        );
        let first = arbiter.dispatch(action.clone(), &port).await;
        assert!(matches!(first, ActionResult::Executed { .. }));
        let second = arbiter.dispatch(action, &port).await;
        assert!(matches!(
            second,
            ActionResult::Rejected(ActionRejection::Duplicate { .. })
        ));
        assert_eq!(port.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn deferred_delivery_is_not_reported_as_success() {
        let receipt = ActionReceipt {
            action_id: Some(ActionId::new()),
            idempotency_key: Some("deferred".to_owned()),
            admitted_at: Utc::now(),
        };
        let result = ActionResult::Executed {
            receipt,
            outcome: ActionOutcome::Deferred {
                reason: "offline".to_owned(),
            },
        };
        assert!(!result.is_success());
    }

    #[test]
    fn zero_length_rate_windows_fail_closed() {
        let now = Utc::now();
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(EnvironmentCapabilities::all())
                .with_rate_limit(Some(RateLimit::new(1, Duration::ZERO))),
        );
        assert!(matches!(
            arbiter.admit_at(
                &send_with_key(ConversationId::new(), "zero-window", now),
                now,
            ),
            Err(ActionRejection::RateLimitExceeded { .. })
        ));
    }

    #[test]
    fn scoped_capabilities_reject_cross_scope_actions() {
        let allowed = ConversationId::new();
        let denied = ConversationId::new();
        let capabilities = EnvironmentCapabilities::new([ActionDescriptor::for_scopes(
            ActionCapability::Speak,
            [ActionScope::Conversation(allowed)],
        )]);
        let arbiter =
            ActionArbiter::new(ActionArbiterConfig::default().with_capabilities(capabilities));
        let action = send_with_key(denied, "scope", Utc::now());
        assert!(matches!(
            arbiter.validate_at(&action, Utc::now()),
            Err(ActionRejection::CapabilityUnavailable { .. })
        ));
    }

    #[allow(dead_code)]
    fn _route_is_platform_neutral() -> DeliveryRoute {
        DeliveryRoute::new(ConversationId::new(), ConversationKind::Direct)
    }

    /// 两个轴是**偏序**：`{Write, Own}` 与 `{Read, Elsewhere}` 不可比。
    ///
    /// 这条守的是第一步本身。旧的三档枚举把"有没有副作用"和"波及多远"揉在
    /// 一条全序上，于是 `effect > ceiling` 能写、也必须那么写。拆轴之后 `>` 不
    /// 再成立（类型上连 `Ord` 都没有了），判据必须逐轴走——这条测试把那几组
    /// 关键组合钉死，包括"中间那一档"和"忘记声明的默认值"。
    #[test]
    fn effect_scope_axes_are_compared_per_axis() {
        let read_far = EffectScope {
            access: Access::Read,
            reach: Reach::Elsewhere,
        };
        let write_near = EffectScope::own_state();
        let outward = EffectScope::outward();

        // 读：任何 ceiling 都放行，连"只允许读自己那一档"的 ceiling 也一样。
        assert!(read_far.within(EffectScope::read()));
        assert!(read_far.within(write_near));

        // 写：逐轴比。写自己过不了只读档；对外写过不了"只写自己"档。
        assert!(!write_near.within(EffectScope::read()));
        assert!(write_near.within(write_near));
        assert!(!outward.within(write_near));
        assert!(outward.within(outward));

        // 中间那一档：比"只写自己"远、比"对外"近。
        assert!(!EffectScope::this_conversation().within(write_near));
        assert!(EffectScope::this_conversation().within(outward));

        // 忘记声明 = 对外写。默认值不能是"无害"。
        assert_eq!(EffectScope::default(), outward);
    }

    /// 只读永远不会被档位拒——**包括"跑到很远的地方去读"**的工具。
    ///
    /// 这条以前靠 `ReadOnly` 恰好是全序最小值成立。拆成两个轴之后它必须是一个
    /// **显式**性质：一旦有人把判据写成"逐轴比较"而不放行读，读过外人文字的
    /// 回合就会连查都查不了——那正是最需要查的时候。
    #[test]
    fn reading_tools_are_never_refused_by_a_ceiling() {
        let conversation_id = ConversationId::new();
        let scope = ActionScope::Conversation(conversation_id);
        let mut capabilities = EnvironmentCapabilities::all();
        // 关键的那一条：`reach` 是 `Elsewhere` 的只读工具。只看 `reach` 的判据
        // 会把它拒掉，所以它才是这条测试的证据。
        capabilities.actions.push(ActionDescriptor::tool(
            "web.fetch",
            EffectScope {
                access: Access::Read,
                reach: Reach::Elsewhere,
            },
            true,
        ));
        capabilities.actions.push(ActionDescriptor::tool(
            "memory.remember",
            EffectScope::own_state(),
            false,
        ));
        let read_far = ProposedAction::Act(
            crate::ActAction::new("web.fetch", "{}", scope).expect("valid tool action"),
        );

        for ceiling in [
            EffectScope::read(),
            EffectScope::own_state(),
            EffectScope::this_conversation(),
            EffectScope::outward(),
        ] {
            let arbiter = ActionArbiter::new(ActionArbiterConfig {
                capabilities: capabilities.clone(),
                effect_ceiling: ceiling,
                ..ActionArbiterConfig::default()
            });
            assert_eq!(
                arbiter
                    .validate_at(&read_far, Utc::now())
                    .map_err(|rejection| format!("{rejection:?}")),
                Ok(()),
                "a read must never be refused, not even by {ceiling:?}"
            );
        }

        // 对照：同一个只读档下，写自己那一档确实被挡住——上面那条不是因为
        // 档位根本没生效。
        let only_reads = ActionArbiter::new(ActionArbiterConfig {
            capabilities: capabilities.clone(),
            effect_ceiling: EffectScope::read(),
            ..ActionArbiterConfig::default()
        });
        let write_own = ProposedAction::Act(
            crate::ActAction::new("memory.remember", "{}", scope).expect("valid tool action"),
        );
        assert!(matches!(
            only_reads.validate_at(&write_own, Utc::now()),
            Err(ActionRejection::Unauthorized { .. })
        ));
    }

    /// §6.1：读过外人文字之后，她仍然必须能回答正在跟她说话的人。
    ///
    /// 这条以前隐式地靠"档位恰好只检查 `UseTool`"成立。现在它靠分类点给出的
    /// **有名字的**豁免（`ActionClass::Expression`），所以这条测试用真实档位跑
    /// 一遍：同一个收窄的档位下，回复发得出去，对外写的工具发不出去。
    #[test]
    fn turn_output_still_leaves_after_reading_foreign_text() {
        let conversation_id = ConversationId::new();
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.push(ActionDescriptor::tool(
            "group.message.send",
            EffectScope::outward(),
            false,
        ));
        // 这一档就是 `effect_ceiling_for` 在"这个任务读过外人文字"时给的那一档。
        let tainted = ActionArbiter::new(ActionArbiterConfig {
            capabilities,
            effect_ceiling: EffectScope::own_state(),
            ..ActionArbiterConfig::default()
        });

        let reply = ProposedAction::send_message(conversation_id, MessageContent::text("我在"))
            .expect("valid reply");
        assert_eq!(
            reply.classify(),
            ActionClass::Expression {
                is_turn_output: true
            }
        );
        arc_ok(&tainted, &reply, "回复在收窄档位下仍必须发得出去");

        // 主动接触也是表达。§7「本次执行方向」第 3 条要求保住这处豁免（它只有
        // 宿主定时器会构造，那条路不读外人文字），不是把它也纳入档位——那是收紧
        // 她的权限，而且不带来安全收益。这条断言就是"豁免有名字"的证据。
        let reach_out = ProposedAction::Speak(
            SpeakAction::proactive(
                PersonId::new(),
                MessageContent::text("在吗"),
                ProactiveMotive::CheckIn,
                crate::SpeakMedium::Message,
            )
            .expect("valid reach out"),
        );
        assert_eq!(
            reach_out.classify(),
            ActionClass::Expression {
                is_turn_output: false
            }
        );
        arc_ok(&tainted, &reach_out, "主动接触是表达，豁免照旧");

        // 对照：同一个档位下，对外写的工具被拒。上面两条不是因为档位没生效。
        let foreign_write = ProposedAction::use_tool(
            "group.message.send",
            "{}",
            ActionScope::Conversation(conversation_id),
        )
        .expect("valid tool action");
        assert!(
            matches!(
                tainted.validate_at(&foreign_write, Utc::now()),
                Err(ActionRejection::Unauthorized { reason, .. })
                    if reason.contains("beyond this turn's")
            ),
            "对外写的工具必须被收窄的档位挡住"
        );
    }

    /// §1.2.1 的**第二半**：逐变体钉住"动作 → 分类 / 能力 / 授权位"。
    ///
    /// 动作轴今天只有三个变体：表达、作为、沉默。"承诺"不在这张表里，因为
    /// 它根本不是动作——未结之事与目标走 `StateUpdateProposal`（台账 §1）。
    ///
    /// 第一半是 `capability_for`、`AuthorizationPolicy::permits` 与
    /// `ProposedAction::classify` 的无兜底 match——它们只保证"有人**做了**决定"。
    /// 决定**错了**照样编译得过，所以每个变体在这里占一行断言，并附一句理由。
    /// 范例是宿主的
    /// `BuiltinTool::write_scope_policy_requires_explicit_safe_annotations_and_builtin_review`。
    ///
    /// 两半都拦不住"把断言改成迎合错误行为"的人——但那时他必须把预期写下
    /// 来，而那正是评审能抓住的东西。这是这个机制的诚实上限，不要假装它更严。
    ///
    /// 新增动作变体时：三处 match 各补一行（否则编译失败），再把那一行加进下面
    /// 这张表（否则这条测试漏掉它）。
    /// 人作用域的动作必须由**那个人自己**发起：这条是 Core 的领域规则，不是宿主的事。
    ///
    /// 以前它只写在 QQ 适配器里（`tool_person_scope_actor_mismatch`），于是任何别的宿主漏掉它，
    /// 模型挑的工具就能去动**别人**名下的事（提醒、档案、记忆）。
    #[test]
    fn a_person_scoped_act_requires_that_person_as_the_actor() {
        let self_person = PersonId::new();
        let other = PersonId::new();
        let act = |scope: ActionScope, actor: Option<PersonId>| {
            let action = crate::ProposedAction::use_tool("reminder.create", "{}", scope)
                .expect("valid act action");
            match actor {
                Some(actor) => action.with_actor(actor),
                None => action,
            }
        };
        let policy = AuthorizationPolicy::allow_all();

        policy
            .permits(&act(ActionScope::Person(self_person), Some(self_person)))
            .expect("本人改自己的状态应当放行");
        assert!(
            matches!(
                policy.permits(&act(ActionScope::Person(other), Some(self_person))),
                Err(AuthorizationFailure::PersonScopeRequiresActor { person_id }) if person_id == other
            ),
            "替别人做决定必须被拒"
        );
        assert!(
            policy
                .permits(&act(ActionScope::Person(other), None))
                .is_err(),
            "没有行动者时不许改某个人的状态"
        );
        policy
            .permits(&act(
                ActionScope::Conversation(ConversationId::new()),
                Some(self_person),
            ))
            .expect("会话落点不该受行动者规则限制");
    }

    #[test]
    fn action_classes_and_authorization_slots_are_decided_per_variant() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();

        /// 只打开这一个变体那一位授权位。
        type Slot = fn(AuthorizationPolicy) -> AuthorizationPolicy;
        type Case = (
            ProposedAction,
            ActionClass<'static>,
            Option<ActionCapability>,
            Slot,
            &'static str,
        );

        let cases: Vec<Case> = vec![
            (
                ProposedAction::send_message(conversation_id, MessageContent::text("我在"))
                    .expect("valid reply"),
                ActionClass::Expression {
                    is_turn_output: true,
                },
                Some(ActionCapability::Speak),
                |policy| policy.allow_speak(true),
                "回复是本轮产出：表达，档位豁免（§6.1）",
            ),
            (
                ProposedAction::reach_out(
                    person_id,
                    MessageContent::text("在吗"),
                    ProactiveMotive::CheckIn,
                )
                .expect("valid reach out"),
                ActionClass::Expression {
                    is_turn_output: false,
                },
                Some(ActionCapability::Speak),
                |policy| policy.allow_speak(true),
                "主动接触也是表达，但不是本轮产出（§7 方向第 3 条：豁免照旧）",
            ),
            (
                ProposedAction::use_tool(
                    "weather.current",
                    r#"{"city":"Shanghai"}"#,
                    ActionScope::Global,
                )
                .expect("valid tool action"),
                ActionClass::Act {
                    tool_name: "weather.current",
                },
                Some(ActionCapability::Act),
                |policy| policy.allow_act(true),
                "工具只给一个名字加一条宿主声明：作为，档位按声明判",
            ),
            (
                ProposedAction::Noop,
                ActionClass::Silence,
                None,
                std::convert::identity,
                "沉默不是动作：没有能力、没有授权位、也没有档位",
            ),
        ];

        // 宿主声明了那个工具：`UseTool` 能力只说"这个宿主有工具"，调一个具体的
        // 工具还需要那条按名字的声明，否则它应当 fail-closed。
        let declared = || {
            EnvironmentCapabilities::all().with_tool("weather.current", EffectScope::read(), false)
        };

        let now = Utc::now();
        for (action, expected_class, expected_capability, enable_only_this, why) in cases {
            assert_eq!(action.classify(), expected_class, "分类判错了：{why}");
            assert_eq!(
                capability_for(&action),
                expected_capability,
                "能力判错了：{why}"
            );

            // 全放行：这条用例本身必须是合法的，否则下面几条断言都在空转。
            let all =
                ActionArbiter::new(ActionArbiterConfig::default().with_capabilities(declared()));
            arc_ok(&all, &action, why);

            // 授权位全关：只有"沉默"能过。这条钉住"它确实被某一位管着"。
            let nothing_allowed = ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(declared())
                    .with_authorization(AuthorizationPolicy::deny_all()),
            );
            if expected_capability.is_none() {
                arc_ok(&nothing_allowed, &action, why);
            } else {
                assert!(
                    matches!(
                        nothing_allowed.validate_at(&action, now),
                        Err(ActionRejection::Unauthorized { .. })
                    ),
                    "授权位全关时它还过得去，说明它根本没被授权位管着：{why}"
                );
            }

            // 只打开它自己那一位：必须能过。**这条才是"授权位映射对了"的证据**
            // ——接错了位（例如把动作挂到 `allow_speak` 上）会在这里变红。
            //
            // 表达的两个变体共用一位（它们都是"她把自己的话说出去"），所以这一
            // 步对它们只证明"这位开着就过得去"；区分两张嘴的办法是上面那条
            // "授权位全关时必须被拒"连同下面的能力断言。
            let only_this = ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(declared())
                    .with_authorization(enable_only_this(AuthorizationPolicy::deny_all())),
            );
            arc_ok(&only_this, &action, why);

            // 宿主没声明就没有它：动作 fail-closed（§7.1 第 1 条）。
            let undeclared = ActionArbiter::new(
                ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::empty()),
            );
            match expected_capability {
                Some(capability) => {
                    let rejection = undeclared
                        .validate_at(&action, now)
                        .expect_err("没有能力声明时这个动作必须被拒");
                    assert!(
                        matches!(
                            &rejection,
                            ActionRejection::CapabilityUnavailable { capability: reported, .. }
                                if *reported == capability
                        ),
                        "期望 CapabilityUnavailable({capability})，实际 {rejection:?}：{why}"
                    );
                }
                None => arc_ok(&undeclared, &action, why),
            }
        }
    }

    /// 分流点：表达走表达方法，作为走作为方法。
    ///
    /// 拆开之后"错配"在**类型上**已经写不出来（`execute_expression` 只收
    /// `SpeakAction`、只回 `ExpressionOutcome`；`execute_act` 只收 `ActAction`、
    /// 只回 `ActOutcome`）。剩下唯一可能错的地方就是**分流**——把一个工具送到表达
    /// 方法上。这条测试用记录"哪个方法被调用过"的端口把它钉住。
    #[tokio::test]
    async fn each_action_goes_to_its_own_port_method() {
        let now = Utc::now();
        let port = ContractRecordingPort::default();
        let tool_arbiter = tool_arbiter();

        // 表达 → execute_expression，而且只有它被调用。
        let reply = send_with_key(ConversationId::new(), "routing-reply", now);
        let result = tool_arbiter.dispatch_at(reply, &port, now).await;
        assert!(matches!(result, ActionResult::Executed { .. }));
        assert_eq!(port.expression_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            port.act_calls.load(Ordering::SeqCst),
            0,
            "工具那条路不该被碰"
        );

        // 作为 → execute_act，而且只有它被调用。
        let tool = tool_with_key("time.now", "routing-tool", now);
        let result = tool_arbiter.dispatch_at(tool, &port, now).await;
        assert!(matches!(result, ActionResult::Executed { .. }));
        assert_eq!(port.expression_calls.load(Ordering::SeqCst), 1);
        assert_eq!(port.act_calls.load(Ordering::SeqCst), 1);

        // 分类点本身也逐个钉住：它同时决定"是什么"和"走哪个方法"。
        let reply = ProposedAction::send_message(ConversationId::new(), MessageContent::text("x"))
            .expect("valid reply");
        assert!(matches!(reply.port_call(), PortCall::Speak(_)));
        assert!(matches!(
            reply.classify(),
            ActionClass::Expression {
                is_turn_output: true
            }
        ));
        let tool = ProposedAction::use_tool("time.now", "{}", ActionScope::Global)
            .expect("valid tool action");
        assert!(matches!(tool.port_call(), PortCall::Act(_)));
        assert!(matches!(
            tool.classify(),
            ActionClass::Act {
                tool_name: "time.now"
            }
        ));
        assert!(matches!(
            ProposedAction::Noop.port_call(),
            PortCall::Silence
        ));
        assert_eq!(ProposedAction::Noop.classify(), ActionClass::Silence);
    }

    /// 记录"端口的哪个方法被调用过"。
    #[derive(Default)]
    struct ContractRecordingPort {
        expression_calls: AtomicUsize,
        act_calls: AtomicUsize,
    }

    impl ActionPort for ContractRecordingPort {
        fn execute_expression<'a>(&'a self, speak: &'a SpeakAction) -> ExpressionPortFuture<'a> {
            self.expression_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: None,
                    message_id: None,
                    conversation_id: speak.conversation_id(),
                }))
            })
        }

        fn execute_act<'a>(&'a self, tool: &'a ActAction) -> ActPortFuture<'a> {
            self.act_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                    operation: tool.tool_name.clone(),
                    output: "ok".to_owned(),
                }))
            })
        }
    }

    /// 契约违反**在类型上写不出来**——这条测试就是那句话的证据。
    ///
    /// 旧形态里"用一个表达形状回答工具动作"能编译，只能在派发时拒绝（那时有一条
    /// 运行时校验）。现在端口的两个方法各要各的返回值，所以 `FixedOutcomePort`
    /// 的两个字段类型不同：`expression: Option<PortAnswer<ExpressionOutcome>>` 与
    /// `act: Option<PortAnswer<ActOutcome>>`。**没有**"哪个契约的形状"这种字段可填，
    /// 也没有 `From<ExpressionOutcome> for ActOutcome` 可借——把一份表达的结果交到
    /// 作为那一侧，不是"写错了"，是**没有语法能写**。
    ///
    /// 这条测试因此守的是签名本身：谁把两个方法的返回值改回同一个类型，谁就得先把
    /// 这两个字段合并成一个——那一步会在这里红。
    #[test]
    fn the_two_contract_slots_have_different_types() {
        fn expression_slot(port: &FixedOutcomePort) -> Option<&PortAnswer<ExpressionOutcome>> {
            port.expression.as_ref()
        }
        fn act_slot(port: &FixedOutcomePort) -> Option<&PortAnswer<ActOutcome>> {
            port.act.as_ref()
        }

        let port = FixedOutcomePort {
            expression: Some(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                external_reference: None,
                message_id: None,
                conversation_id: None,
            })),
            act: None,
        };
        assert!(expression_slot(&port).is_some());
        assert!(act_slot(&port).is_none());
        // 反过来也一样：两个槽位不能互相顶替（类型不同，换不了）。
        let port = FixedOutcomePort {
            expression: None,
            act: Some(PortAnswer::Outcome(ActOutcome::ToolFailed {
                operation: "time.now".to_owned(),
                error_category: "x".to_owned(),
                detail: String::new(),
            })),
        };
        assert!(expression_slot(&port).is_none());
        assert!(act_slot(&port).is_some());
    }

    /// 每一档出口形状落到哪一档终态。
    ///
    /// 拆开之后这张表是**显式**的：以前"哪些变体算成功"靠抄一遍变体名单，现在
    /// 由契约加上那一档自己的含义决定。
    #[tokio::test]
    async fn each_outcome_shape_maps_to_its_own_terminal_state() {
        let now = Utc::now();
        // 表达那一侧：投递成功 / 投递不确定都是终态，Deferred 不留终态。
        for (key, answer, expected) in [
            (
                "expression-delivered",
                PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: None,
                    message_id: None,
                    conversation_id: None,
                }),
                Some(AdmittedTerminal::Succeeded),
            ),
            (
                "expression-indeterminate",
                PortAnswer::Outcome(ExpressionOutcome::DeliveryIndeterminate {
                    reason: "unknown".to_owned(),
                    conversation_id: None,
                }),
                Some(AdmittedTerminal::Indeterminate),
            ),
            (
                "expression-deferred",
                PortAnswer::Deferred {
                    reason: "later".to_owned(),
                },
                None,
            ),
        ] {
            let action = send_with_key(ConversationId::new(), key, now);
            let action_id = action.action_id().expect("message action has an id");
            let arbiter = ActionArbiter::new(
                ActionArbiterConfig::default().with_capabilities(EnvironmentCapabilities::all()),
            );
            let result = arbiter
                .dispatch_at(
                    action,
                    &FixedOutcomePort {
                        expression: Some(answer),
                        act: None,
                    },
                    now,
                )
                .await;
            assert!(
                matches!(result, ActionResult::Executed { .. }),
                "{key} should be an executed action"
            );
            assert_eq!(arbiter.terminal_outcome(key, action_id), expected, "{key}");
        }

        // 作为那一侧：成功 / 失败 / 未知各自一档。
        for (key, outcome, expected) in [
            (
                "act-completed",
                ActOutcome::ToolCompleted {
                    operation: "time.now".to_owned(),
                    output: "12:00".to_owned(),
                },
                AdmittedTerminal::Succeeded,
            ),
            (
                "act-failed",
                ActOutcome::ToolFailed {
                    operation: "time.now".to_owned(),
                    error_category: "unavailable".to_owned(),
                    detail: String::new(),
                },
                AdmittedTerminal::Failed,
            ),
            (
                "act-indeterminate",
                ActOutcome::Indeterminate {
                    operation: "time.now".to_owned(),
                    reason: "timed out".to_owned(),
                },
                AdmittedTerminal::Indeterminate,
            ),
        ] {
            let action = tool_with_key("time.now", key, now);
            let action_id = action.action_id().expect("tool action has an id");
            let arbiter = tool_arbiter();
            let result = arbiter
                .dispatch_at(
                    action,
                    &FixedOutcomePort {
                        expression: None,
                        act: Some(PortAnswer::Outcome(outcome)),
                    },
                    now,
                )
                .await;
            assert!(
                matches!(result, ActionResult::Executed { .. }),
                "{key} should be an executed action"
            );
            assert_eq!(
                arbiter.terminal_outcome(key, action_id),
                Some(expected),
                "{key}"
            );
        }
    }

    /// 声明了工具 `time.now` 的仲裁器。
    fn tool_arbiter() -> ActionArbiter {
        ActionArbiter::new(ActionArbiterConfig::default().with_capabilities(
            EnvironmentCapabilities::all().with_tool("time.now", EffectScope::read(), false),
        ))
    }

    /// 带幂等键的工具动作。
    fn tool_with_key(name: &str, key: &str, issued_at: DateTime<Utc>) -> ProposedAction {
        let metadata =
            ActionMetadata::with_idempotency_key(key, issued_at).expect("valid metadata");
        ProposedAction::Act(
            crate::ActAction::with_metadata(name, "{}", ActionScope::Global, metadata)
                .expect("valid tool action"),
        )
    }

    /// 固定回一个出口，用来把"出口 → 终态"逐档钉住。
    ///
    /// 两个契约各存一份，**没有**"哪个契约的形状"这种字段——那正是拆分要去掉的
    /// 东西：这里存什么类型，就决定了这个端口能回答哪个动作。
    #[derive(Default)]
    struct FixedOutcomePort {
        expression: Option<PortAnswer<ExpressionOutcome>>,
        act: Option<PortAnswer<ActOutcome>>,
    }

    impl ActionPort for FixedOutcomePort {
        fn execute_expression<'a>(&'a self, _action: &'a SpeakAction) -> ExpressionPortFuture<'a> {
            let answer = self
                .expression
                .clone()
                .expect("expression answer was configured");
            Box::pin(async move { Ok(answer) })
        }

        fn execute_act<'a>(&'a self, _action: &'a ActAction) -> ActPortFuture<'a> {
            let answer = self.act.clone().expect("act answer was configured");
            Box::pin(async move { Ok(answer) })
        }
    }

    /// 一个什么都没实现的端口 = 一个什么都不支持的宿主。
    ///
    /// 两个方法的默认实现都是**拒绝**（不可重试的端口错误），不是"当作成功"：
    /// 没有实现表达的宿主不该能让她以为话已经说出去了，没有实现作为的宿主也不该
    /// 让一次工具调用看起来"完成了"。这条测试把两个默认值都钉住。
    #[tokio::test]
    async fn an_unimplemented_port_method_fails_closed() {
        struct NothingPort;

        impl ActionPort for NothingPort {}

        let now = Utc::now();
        let arbiter = tool_arbiter();

        let reply = send_with_key(ConversationId::new(), "nothing-port-reply", now);
        let result = arbiter.dispatch_at(reply, &NothingPort, now).await;
        assert!(
            matches!(&result, ActionResult::Failed { error, .. } if !error.retryable),
            "没实现表达必须失败，不能当成说出来过: {result:?}"
        );

        let tool = tool_with_key("time.now", "nothing-port-tool", now);
        let result = arbiter.dispatch_at(tool, &NothingPort, now).await;
        assert!(
            matches!(&result, ActionResult::Failed { error, .. } if !error.retryable),
            "没实现作为必须失败，不能当成工具跑过: {result:?}"
        );
    }
}
