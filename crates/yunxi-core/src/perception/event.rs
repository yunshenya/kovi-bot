use crate::action::intent::ToolNotificationPolicy;
use crate::executive::plan::{InteractionCueValidationError, InteractionCues};
use crate::identity::{
    ConversationId, ConversationKind, EventId, GoalId, MessageId, OpenLoopId, PersonId,
};
use crate::perception::interpretation::InterpretedMessage;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

pub const MAX_MESSAGE_CONTENT_BYTES: usize = 32 * 1_024;
/// "这轮给我发 N 条"这个契约支持的条数区间。
///
/// 它同时是宿主的每轮投递批量上限（`MAX_DELIVERABLE_BUBBLES_PER_TURN` 等）——所以出处只能是
/// 一处：以前 Core 写 `2..=16`、宿主写 16 和 8，各自漂开之后，越界的条数会在这里被**静默丢掉**，
/// 模型于是以为契约生效了。
pub const REQUESTED_MESSAGE_COUNT_RANGE: std::ops::RangeInclusive<u8> = 2..=16;
pub const MAX_MESSAGE_CONTENT_CHARS: usize = 8_192;
pub const MAX_MESSAGE_ATTACHMENTS: usize = 16;
/// 宿主声明的投递形态：名字的形状上限（稳定、小写点分，与宿主声明的事件种类同规矩）。
pub const MAX_HOST_FORM_NAME_CHARS: usize = 64;
/// 形态载荷（素材库标签 / 旋律模板名 ……）的上限。Core 不解释它，只保证有界、单行。
pub const MAX_HOST_FORM_DETAIL_CHARS: usize = 64;
pub const MAX_ATTACHMENT_REFERENCE_BYTES: usize = 4 * 1_024;
pub const MAX_ATTACHMENT_REFERENCE_CHARS: usize = 2 * 1_024;
pub const MAX_ATTACHMENT_MEDIA_TYPE_BYTES: usize = 256;
pub const MAX_ATTACHMENT_FILE_NAME_BYTES: usize = 1_024;
pub const MAX_TOOL_RESULT_BYTES: usize = 16 * 1_024;
pub const MAX_TOOL_RESULT_CHARS: usize = 4_096;
pub const MAX_TOOL_ERROR_DETAIL_BYTES: usize = 4 * 1_024;
pub const MAX_TOOL_ERROR_DETAIL_CHARS: usize = 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventPriority {
    Critical,
    High,
    Normal,
    Low,
}

impl EventPriority {
    #[must_use]
    pub const fn requires_backpressure(self) -> bool {
        matches!(self, Self::Critical | Self::High)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventScope {
    Global,
    Conversation { conversation_id: ConversationId },
    Person { person_id: PersonId },
    Goal { goal_id: GoalId },
}

impl EventScope {
    #[must_use]
    pub const fn conversation_id(self) -> Option<ConversationId> {
        match self {
            Self::Conversation { conversation_id } => Some(conversation_id),
            Self::Global | Self::Person { .. } | Self::Goal { .. } => None,
        }
    }

    /// 这条事件挂在谁名下（私聊就是那个人的作用域）。
    ///
    /// 与 [`Self::conversation_id`] 对称存在：**两个维度是并列的，不是二选一**。
    /// 私聊消息的作用域是 `Person`，而那一轮同样属于一个直接会话——只读会话 id 的
    /// 调用方会看到 `None`，于是"按人记下"的世界记录（观察、不确定项、人级因果）
    /// 一条都进不了快照。要的是两个都取，不是取到哪个算哪个。
    #[must_use]
    pub const fn person_id(self) -> Option<PersonId> {
        match self {
            Self::Person { person_id } => Some(person_id),
            Self::Global | Self::Conversation { .. } | Self::Goal { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceContext {
    trace_id: EventId,
    root_event_id: EventId,
    parent_event_id: Option<EventId>,
    depth: u8,
}

impl TraceContext {
    #[must_use]
    pub const fn root(event_id: EventId) -> Self {
        Self {
            trace_id: event_id,
            root_event_id: event_id,
            parent_event_id: None,
            depth: 0,
        }
    }

    pub(crate) fn child(
        &self,
        parent_event_id: EventId,
        max_depth: u8,
    ) -> Result<Self, TraceError> {
        let attempted_depth = u16::from(self.depth) + 1;
        if attempted_depth > u16::from(max_depth) {
            return Err(TraceError::DepthExceeded {
                depth: attempted_depth,
                max_depth,
            });
        }
        let depth = attempted_depth as u8;
        Ok(Self {
            trace_id: self.trace_id,
            root_event_id: self.root_event_id,
            parent_event_id: Some(parent_event_id),
            depth,
        })
    }

    #[must_use]
    pub const fn trace_id(self) -> EventId {
        self.trace_id
    }

    #[must_use]
    pub const fn root_event_id(self) -> EventId {
        self.root_event_id
    }

    #[must_use]
    pub const fn parent_event_id(self) -> Option<EventId> {
        self.parent_event_id
    }

    #[must_use]
    pub const fn depth(self) -> u8 {
        self.depth
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TraceError {
    #[error("derived event depth {depth} exceeds configured maximum {max_depth}")]
    DepthExceeded { depth: u16, max_depth: u8 },
    #[error("cannot derive an event from an invalid trace context")]
    InvalidContext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    Audio,
    Video,
    File,
}

/// A platform-neutral reference to message media.
///
/// Core preserves the reference as an opaque value. A host may use a URL,
/// content-addressed key, or another adapter-owned locator without exposing a
/// platform message segment in the domain model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    kind: AttachmentKind,
    reference: String,
    media_type: Option<String>,
    file_name: Option<String>,
}

impl Attachment {
    pub fn new(
        kind: AttachmentKind,
        reference: impl Into<String>,
    ) -> Result<Self, MessageValidationError> {
        let attachment = Self {
            kind,
            reference: reference.into(),
            media_type: None,
            file_name: None,
        };
        attachment.validate()?;
        Ok(attachment)
    }

    pub fn with_media_type(
        mut self,
        media_type: Option<String>,
    ) -> Result<Self, MessageValidationError> {
        self.media_type = media_type;
        self.validate()?;
        Ok(self)
    }

    pub fn with_file_name(
        mut self,
        file_name: Option<String>,
    ) -> Result<Self, MessageValidationError> {
        self.file_name = file_name;
        self.validate()?;
        Ok(self)
    }

    #[must_use]
    pub const fn kind(&self) -> AttachmentKind {
        self.kind
    }

    #[must_use]
    pub fn reference(&self) -> &str {
        &self.reference
    }

    #[must_use]
    pub fn media_type(&self) -> Option<&str> {
        self.media_type.as_deref()
    }

    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        self.file_name.as_deref()
    }

    pub fn validate(&self) -> Result<(), MessageValidationError> {
        validate_required_attachment_field(
            "reference",
            &self.reference,
            MAX_ATTACHMENT_REFERENCE_BYTES,
            Some(MAX_ATTACHMENT_REFERENCE_CHARS),
        )?;
        if let Some(media_type) = &self.media_type {
            validate_optional_attachment_field(
                "media_type",
                media_type,
                MAX_ATTACHMENT_MEDIA_TYPE_BYTES,
            )?;
        }
        if let Some(file_name) = &self.file_name {
            validate_optional_attachment_field(
                "file_name",
                file_name,
                MAX_ATTACHMENT_FILE_NAME_BYTES,
            )?;
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for Attachment {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            kind: AttachmentKind,
            reference: String,
            media_type: Option<String>,
            file_name: Option<String>,
        }

        let wire = Wire::deserialize(deserializer)?;
        Attachment::new(wire.kind, wire.reference)
            .and_then(|attachment| attachment.with_media_type(wire.media_type))
            .and_then(|attachment| attachment.with_file_name(wire.file_name))
            .map_err(serde::de::Error::custom)
    }
}

/// 宿主声明的一个**投递形态**：语音条 / 唱歌 / 表情包 / 将来任意一种。
///
/// **为什么 Core 里不再有 `voice` / `sing` / `sticker` 这三个字段**：它们是某一个
/// 宿主的词汇，不是"表达"这件事的通用结构。写进 Core 的领域类型之后，第二个宿主只能
/// 忽略它们，而"忽略"不是无害的——`is_empty()`、媒介校验与 `history_text()` 都在按
/// 这些字段做判断，宿主没有对应通道时 Core 会做出自己没有依据的结论。实测过的形态：
/// `apps/yunxi-cli`（没有素材库也没有歌声服务）上，Core 认为她发了一条非空可见回复，
/// 而宿主拿到 `as_text() == ""`，最后渲染出一个空行。
///
/// 与 [`crate::HostMedium`] 同一套信任模型：**宿主声明名字与属性，Core 只拥有
/// "属性意味着什么"**。加一个新的形态因此只动宿主一个文件，Core 零改动——这正是
/// `docs/core-abstractions-ledger.md` §8 给"泛化成功"定的度量。
///
/// 载荷 `detail` 是不透明字符串（素材库的键、旋律模板名……）：Core 只保证它非空、
/// 单行、有界、不含控制字符，**从不解释它的含义**，也不拿它去查任何东西。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostForm {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    /// 能不能搭在**只能出声**的媒介上（打电话）。宿主声明的诚实度与它声明工具的
    /// `effect` 是同一套：声明错了，Core 会放行一个宿主其实做不到的形状。
    #[serde(default)]
    speech_compatible: bool,
    /// 这个形态**自己就是一条完整回复**（"只发一张表情"不是沉默）。为 `false` 时
    /// 必须有正文或附件，否则这条内容算空。
    #[serde(default)]
    stands_alone: bool,
    /// 进短期上下文与长期记忆时的标记词（宿主话术，如 `表情包`）。`None` = 只写正文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_label: Option<String>,
    /// 标记后面要不要带上 `detail`（表情包要带素材标签；唱歌不带模板名——模板是投递
    /// 细节，不是"她唱了"这件事）。
    #[serde(default)]
    history_includes_detail: bool,
}

impl HostForm {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            detail: None,
            speech_compatible: false,
            stands_alone: false,
            history_label: None,
            history_includes_detail: false,
        }
    }

    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    #[must_use]
    pub const fn with_speech_compatible(mut self, value: bool) -> Self {
        self.speech_compatible = value;
        self
    }

    #[must_use]
    pub const fn with_stands_alone(mut self, value: bool) -> Self {
        self.stands_alone = value;
        self
    }

    #[must_use]
    pub fn with_history_label(mut self, label: impl Into<String>) -> Self {
        self.history_label = Some(label.into());
        self
    }

    #[must_use]
    pub const fn with_history_detail(mut self, value: bool) -> Self {
        self.history_includes_detail = value;
        self
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    #[must_use]
    pub const fn speech_compatible(&self) -> bool {
        self.speech_compatible
    }

    #[must_use]
    pub const fn stands_alone(&self) -> bool {
        self.stands_alone
    }

    #[must_use]
    pub fn history_label(&self) -> Option<&str> {
        self.history_label.as_deref()
    }

    #[must_use]
    pub const fn history_includes_detail(&self) -> bool {
        self.history_includes_detail
    }

    pub fn validate(&self) -> Result<(), MessageValidationError> {
        validate_host_form_field("form name", &self.name, MAX_HOST_FORM_NAME_CHARS)?;
        if !self.name.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '.' | '_' | '-')
        }) {
            return Err(MessageValidationError::InvalidHostFormName {
                reason: "形状只允许小写字母、数字与 . _ -",
            });
        }
        if let Some(detail) = &self.detail {
            validate_host_form_field("form detail", detail, MAX_HOST_FORM_DETAIL_CHARS)?;
        }
        if let Some(label) = &self.history_label {
            validate_host_form_field("form history label", label, MAX_HOST_FORM_DETAIL_CHARS)?;
        }
        if self.history_includes_detail && self.detail.is_none() {
            return Err(MessageValidationError::InvalidHostFormName {
                reason: "history_includes_detail 打开了却没有 detail",
            });
        }
        Ok(())
    }
}

/// 形态的名字 / 载荷 / 历史标记词共用的形状判据：非空、单行、有界、无控制字符。
///
/// 与 [`crate::HostMedium`] 的名字判据同源：这不是"标签在素材库里存不存在"——那是宿主
/// 说了算；Core 只保证不会把一个畸形字符串（换行、控制字符、超长文本）当成投递提示传下去。
fn validate_host_form_field(
    field: &'static str,
    value: &str,
    maximum_chars: usize,
) -> Result<(), MessageValidationError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(MessageValidationError::EmptyHostFormField { field });
    }
    if trimmed != value {
        return Err(MessageValidationError::HostFormFieldNotTrimmed { field });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(MessageValidationError::HostFormFieldHasControlCharacter { field });
    }
    if trimmed.chars().count() > maximum_chars {
        return Err(MessageValidationError::HostFormFieldTooLong {
            field,
            length: trimmed.chars().count(),
            maximum: maximum_chars,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MessageContent {
    text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<Attachment>,
    /// 宿主声明的投递形态；`None` = 按正文投递。
    ///
    /// 这是 Core 对"怎么送出去"的**唯一**抽象：Core 不认识任何具体形态（语音条、
    /// 歌声、表情包都不在它里面），只看宿主声明的属性意味着什么。没有对应通道的宿主
    /// 直接不声明，于是它在这条内容上看不到任何它做不到的要求。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    form: Option<HostForm>,
}

impl Default for MessageContent {
    fn default() -> Self {
        Self::text("")
    }
}

impl MessageContent {
    #[must_use]
    pub fn text(value: impl Into<String>) -> Self {
        Self {
            text: value.into(),
            attachments: Vec::new(),
            form: None,
        }
    }

    /// 声明这条内容的投递形态。形态的名字与属性由宿主给，Core 只按属性判。
    pub fn with_form(mut self, form: HostForm) -> Result<Self, MessageValidationError> {
        self.form = Some(form);
        self.validate()?;
        Ok(self)
    }

    /// 宿主声明的形态，`None` 表示按正文投递。
    #[must_use]
    pub const fn form(&self) -> Option<&HostForm> {
        self.form.as_ref()
    }

    #[must_use]
    pub fn as_text(&self) -> &str {
        &self.text
    }

    /// 这条内容在**短期上下文与长期记忆**里怎么描述：宿主声明的标记词 + 正文。
    ///
    /// 为什么不能只用 [`Self::as_text`]：那会把"怎么说的"抹掉，于是历史里她唱的那首歌
    /// 看起来像她打了一段歌词。线上 2026-09-14 19:38 就是这么翻车的——她按要求唱了
    /// 一段（QQ 语音），两分钟后有人回她"这是什么歌"，她答"歌我没听到呀，你发的是文字"。
    /// 标记词是**宿主话术**（与 [`crate::HostDeclaredEvent`] 的 `summary` 同源），Core
    /// 只负责把它摆进历史；前缀只进历史与记忆，不参与投递。
    #[must_use]
    pub fn history_text(&self) -> String {
        let text = self.as_text();
        let Some(label) = self.form.as_ref().and_then(HostForm::history_label) else {
            return text.to_owned();
        };
        let mut marker = format!("[{label}]");
        let form = self.form.as_ref();
        if form.is_some_and(HostForm::history_includes_detail)
            && let Some(detail) = form.and_then(HostForm::detail)
        {
            marker.push(' ');
            marker.push_str(detail);
        }
        if text.trim().is_empty() {
            marker
        } else {
            format!("{marker} {text}")
        }
    }

    pub fn with_attachments(
        mut self,
        attachments: Vec<Attachment>,
    ) -> Result<Self, MessageValidationError> {
        self.attachments = attachments;
        self.validate()?;
        Ok(self)
    }

    #[must_use]
    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    /// 宿主声明的形态里，有没有一个"自己就是一条完整回复"的形态。
    ///
    /// Core 的判断只到这里：它不知道"表情包"是什么，只知道宿主声明了"这个形态没有
    /// 正文也算说了话"。没有这个声明时，没有正文的消息仍然算空。
    #[must_use]
    pub fn form_stands_alone(&self) -> bool {
        self.form.as_ref().is_some_and(HostForm::stands_alone)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty() && !self.form_stands_alone()
    }

    pub fn validate(&self) -> Result<(), MessageValidationError> {
        if let Some(form) = &self.form {
            form.validate()?;
        }
        if self.text.contains('\0') {
            return Err(MessageValidationError::TextContainsNul);
        }
        if self.text.len() > MAX_MESSAGE_CONTENT_BYTES {
            return Err(MessageValidationError::TextTooLong {
                length: self.text.len(),
                maximum: MAX_MESSAGE_CONTENT_BYTES,
            });
        }
        let chars = self.text.chars().count();
        if chars > MAX_MESSAGE_CONTENT_CHARS {
            return Err(MessageValidationError::TextTooManyCharacters {
                length: chars,
                maximum: MAX_MESSAGE_CONTENT_CHARS,
            });
        }
        if self.attachments.len() > MAX_MESSAGE_ATTACHMENTS {
            return Err(MessageValidationError::TooManyAttachments {
                length: self.attachments.len(),
                maximum: MAX_MESSAGE_ATTACHMENTS,
            });
        }
        for attachment in &self.attachments {
            attachment.validate()?;
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for MessageContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            text: String,
            #[serde(default)]
            attachments: Vec<Attachment>,
            #[serde(default)]
            form: Option<HostForm>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let mut content = MessageContent::text(wire.text)
            .with_attachments(wire.attachments)
            .map_err(serde::de::Error::custom)?;
        content.form = wire.form;
        content.validate().map_err(serde::de::Error::custom)?;
        Ok(content)
    }
}

/// A complete message after a host has normalized platform input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub id: MessageId,
    pub conversation_id: ConversationId,
    pub sender: PersonId,
    pub content: MessageContent,
    pub timestamp: DateTime<Utc>,
    pub reply_to: Option<MessageId>,
}

impl Message {
    pub fn new(
        id: MessageId,
        conversation_id: ConversationId,
        sender: PersonId,
        content: MessageContent,
        timestamp: DateTime<Utc>,
    ) -> Result<Self, MessageValidationError> {
        let message = Self {
            id,
            conversation_id,
            sender,
            content,
            timestamp,
            reply_to: None,
        };
        message.validate()?;
        Ok(message)
    }

    #[must_use]
    pub fn with_reply_to(mut self, reply_to: Option<MessageId>) -> Self {
        self.reply_to = reply_to;
        self
    }

    pub fn validate(&self) -> Result<(), MessageValidationError> {
        self.content.validate()
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            id: MessageId,
            conversation_id: ConversationId,
            sender: PersonId,
            content: MessageContent,
            timestamp: DateTime<Utc>,
            reply_to: Option<MessageId>,
        }

        let wire = Wire::deserialize(deserializer)?;
        Message::new(
            wire.id,
            wire.conversation_id,
            wire.sender,
            wire.content,
            wire.timestamp,
        )
        .map(|message| message.with_reply_to(wire.reply_to))
        .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MessageValidationError {
    #[error("message text must not contain NUL")]
    TextContainsNul,
    #[error("message text is {length} bytes, above maximum {maximum}")]
    TextTooLong { length: usize, maximum: usize },
    #[error("message text is {length} characters, above maximum {maximum}")]
    TextTooManyCharacters { length: usize, maximum: usize },
    #[error("message has {length} attachments, above maximum {maximum}")]
    TooManyAttachments { length: usize, maximum: usize },
    #[error("attachment {field} must not be empty")]
    EmptyAttachmentField { field: &'static str },
    #[error("attachment {field} must not contain NUL")]
    AttachmentFieldContainsNul { field: &'static str },
    #[error("attachment {field} is {length} bytes, above maximum {maximum}")]
    AttachmentFieldTooLong {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
    #[error("attachment {field} is {length} characters, above maximum {maximum}")]
    AttachmentFieldTooManyCharacters {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
    #[error("host form name is invalid: {reason}")]
    InvalidHostFormName { reason: &'static str },
    #[error("host form {field} must not be empty")]
    EmptyHostFormField { field: &'static str },
    #[error("host form {field} must not have leading or trailing whitespace")]
    HostFormFieldNotTrimmed { field: &'static str },
    #[error("host form {field} must not contain control characters")]
    HostFormFieldHasControlCharacter { field: &'static str },
    #[error("host form {field} is {length} characters, above maximum {maximum}")]
    HostFormFieldTooLong {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
}

fn validate_required_attachment_field(
    field: &'static str,
    value: &str,
    maximum_bytes: usize,
    maximum_chars: Option<usize>,
) -> Result<(), MessageValidationError> {
    if value.trim().is_empty() {
        return Err(MessageValidationError::EmptyAttachmentField { field });
    }
    validate_attachment_field(field, value, maximum_bytes, maximum_chars)
}

fn validate_optional_attachment_field(
    field: &'static str,
    value: &str,
    maximum_bytes: usize,
) -> Result<(), MessageValidationError> {
    if value.trim().is_empty() {
        return Err(MessageValidationError::EmptyAttachmentField { field });
    }
    validate_attachment_field(field, value, maximum_bytes, None)
}

fn validate_attachment_field(
    field: &'static str,
    value: &str,
    maximum_bytes: usize,
    maximum_chars: Option<usize>,
) -> Result<(), MessageValidationError> {
    if value.contains('\0') {
        return Err(MessageValidationError::AttachmentFieldContainsNul { field });
    }
    if value.len() > maximum_bytes {
        return Err(MessageValidationError::AttachmentFieldTooLong {
            field,
            length: value.len(),
            maximum: maximum_bytes,
        });
    }
    if let Some(maximum) = maximum_chars {
        let length = value.chars().count();
        if length > maximum {
            return Err(MessageValidationError::AttachmentFieldTooManyCharacters {
                field,
                length,
                maximum,
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageReceivedEvent {
    pub message_id: MessageId,
    pub conversation_id: ConversationId,
    pub sender: PersonId,
    pub content: MessageContent,
    pub reply_to: Option<MessageId>,
    pub timestamp: DateTime<Utc>,
    pub conversation_kind: ConversationKind,
    pub addressed_to_agent: bool,
    pub replies_to_agent: bool,
    /// 这条是"接续"：发言者正是她此刻在群里对话的那个人，这句话接着往下说。
    ///
    /// 与 `addressed_to_agent` 的区别：没有 @、没有引用、正文也没点名，所以
    /// 它既不是点名也不该被当成旁听。宿主用对话焦点（她上一次可见回复是对谁
    /// 说的、之后有没有别人插话）判定它；判定成立时这条按"对她说的"处理——
    /// 可以产生可见回复，但用接续档的回复间隔，而不是未点名的防刷屏档。
    ///
    pub continuation_to_agent: bool,
    /// 这条来信是在要求"停下"（别再回了 / 停住当前这轮）。
    ///
    /// **当前状态：Core 这一侧读它，但生产环境里没有写它的人。** 消费方是完整的——
    /// `AttentionSystem` 把它当作必须处理的理由（`AttentionReason::StopRequested`），
    /// `planner` 据此调低舒适度目标与好感增量，`mind/decision` 用它挡掉自主发言，
    /// `model/intrinsic` 用它取消兜底回复；可宿主侧的入口一直是硬编码 `false`
    /// （`bridge.rs` 四处构造点），所以线上这条链路目前不会触发。
    ///
    /// 真正的"停"现在走宿主语义层：`wants_stop` → `interrupt::cancel`，只对宿主自己
    /// 那轮的可见回复生效。**不要**因为"这里恒为 false"就删字段与那串分支——那是一套
    /// 接好线只缺生产者的能力；缺的是给 Core 接管的回合也送一个停止信号（宿主语义层
    /// 的判定晚于事件提交，需要一条后续信号，而不是复活这个布尔），属于独立特性。
    pub stop_requested: bool,
    pub explicit_request: bool,
    /// Whether this observation may produce a visible reply.
    ///
    /// Hosts set this to `false` when another execution path owns user-visible
    /// effects but Core should still observe the message and update state.
    pub visible_reply_allowed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSentEvent {
    pub message_id: MessageId,
    pub conversation_id: ConversationId,
    pub timestamp: DateTime<Utc>,
    /// Bounded content of a successfully delivered Core action. Older event
    /// payloads may omit it, in which case WorkingState still records timing
    /// and identity without inventing conversation text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageCollisionDetectedEvent {
    pub conversation_id: ConversationId,
    pub outgoing_generation: u64,
    pub conversation_version: u64,
    pub fingerprint: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCompletedEvent {
    pub operation: String,
    pub output: String,
    pub requires_follow_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFailedEvent {
    pub operation: String,
    pub error_category: String,
    pub detail: String,
    pub requires_follow_up: bool,
}

/// Fixed-point wire representation of semantic evidence already produced by
/// a host understanding pass. Fixed-point fields keep WorldEvent equality and
/// serialization deterministic while the planner consumes normalized floats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionCuesObservedEvent {
    pub person_id: PersonId,
    pub sentiment_valence_millis: i16,
    pub sentiment_arousal_millis: i16,
    pub sentiment_confidence_millis: u16,
    pub gratitude_strength_millis: u16,
}

impl InteractionCuesObservedEvent {
    pub fn new(
        person_id: PersonId,
        cues: InteractionCues,
    ) -> Result<Self, InteractionCueValidationError> {
        cues.validate()?;
        Ok(Self {
            person_id,
            sentiment_valence_millis: (cues.sentiment_valence * 1_000.0).round() as i16,
            sentiment_arousal_millis: (cues.sentiment_arousal * 1_000.0).round() as i16,
            sentiment_confidence_millis: (cues.sentiment_confidence * 1_000.0).round() as u16,
            gratitude_strength_millis: (cues.gratitude_strength * 1_000.0).round() as u16,
        })
    }

    #[must_use]
    pub fn cues(self) -> InteractionCues {
        InteractionCues {
            sentiment_valence: f32::from(self.sentiment_valence_millis) / 1_000.0,
            sentiment_arousal: f32::from(self.sentiment_arousal_millis) / 1_000.0,
            sentiment_confidence: f32::from(self.sentiment_confidence_millis) / 1_000.0,
            gratitude_strength: f32::from(self.gratitude_strength_millis) / 1_000.0,
        }
    }

    fn validate(self) -> Result<(), EventValidationError> {
        for (field, value) in [
            ("sentiment_valence_millis", self.sentiment_valence_millis),
            ("sentiment_arousal_millis", self.sentiment_arousal_millis),
        ] {
            if !(-1_000..=1_000).contains(&value) {
                return Err(EventValidationError::InteractionCueOutOfRange { field });
            }
        }
        for (field, value) in [
            (
                "sentiment_confidence_millis",
                self.sentiment_confidence_millis,
            ),
            ("gratitude_strength_millis", self.gratitude_strength_millis),
        ] {
            if value > 1_000 {
                return Err(EventValidationError::InteractionCueOutOfRange { field });
            }
        }
        Ok(())
    }
}

/// 宿主那次会话理解给出的**解释结果**，作为一条独立事件晚到。
///
/// # 为什么它是一条独立事件，而不是挂在入站消息上
///
/// 会话理解是**后台**跑的（宿主不等待它，见 `events.rs` 的
/// `observe_core_owned_message`）：结果到账时，那条消息的事件早已被处理过。
/// 所以它走与 [`InteractionCuesObservedEvent`] 同一条**晚到通道**——同一次理解
/// 的两个出口：一个交情绪证据（cues），一个交"这句话在做什么"（本事件）。
///
/// 挂不上入站消息还有第二个理由：`WorldEvent` 的信封注解是给"事件进场时就知道"
/// 的东西准备的（[`WorldEvent::with_interpretation`]）；这一格是**事后**才有的。
///
/// # 它是观察型事件，但**必须知道自己在说哪条消息**
///
/// 与 cues 一样，运行时对它**不买模型轮**（`observed_without_planning`）：
/// 它补齐的是上下文与诊断面，不是一次表达机会。所以它的注意力档位是一份**记录**，
/// 不是一笔开销。
///
/// 但"不参与这一轮回复"不等于"可以没有归属"。此前这个事件只带 `person_id`：
/// 它落进全局工作状态、跑不进任何会话的上下文，于是模型认出来的
/// [`SpeechAct::Correction`] / [`SpeechAct::Promise`] 在下一轮也读不到——名额花了，
/// 话没带到。所以因果 ID（`message_id`）与会话归属（`conversation_id`）跟着事件走：
/// 宿主在**提交时**就知道它们（它是在给某条具体消息补理解），Core 也就能把这条
/// 解释放进**它说的那个会话**。
///
/// 两个字段是 `Option` 但**没有 `serde(default)`**：取值可以是 `null`（确实不知道
/// 说的是哪条消息），键不能缺——与 `MessageReceivedEvent` 那条"宿主与 Core 同仓同发、
/// 少一个字段就是坏载荷"是同一条规矩。`scope()` 把它们折成事件作用域，`validate`
/// 按那个函数判，所以"字段说会话、信封说人"这种自相矛盾的事件进不来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageInterpretedEvent {
    /// 这条解释关于谁。
    pub person_id: PersonId,
    /// 这条解释针对的**原消息**（因果 ID）。
    pub message_id: Option<MessageId>,
    /// 原消息所在会话。有了它，解释才进得了那个会话的上下文。
    pub conversation_id: Option<ConversationId>,
    /// 解释结果本体。
    pub interpretation: InterpretedMessage,
}

impl MessageInterpretedEvent {
    /// 造一条晚到的解释结果。**两个因果字段必须显式给**——它们不是可选的理解，
    /// 是"这句话说的是哪条消息"本身；确实不知道就传 `None`，但别默认省略。
    #[must_use]
    pub const fn new(
        person_id: PersonId,
        message_id: Option<MessageId>,
        conversation_id: Option<ConversationId>,
        interpretation: InterpretedMessage,
    ) -> Self {
        Self {
            person_id,
            message_id,
            conversation_id,
            interpretation,
        }
    }

    /// 这条解释该走哪个事件作用域。
    ///
    /// 知道会话就按会话走（那样它才进得了那个会话的工作状态），否则退回按人走
    /// （旧宿主的读法，与 `InteractionCuesObserved` 一致）。
    #[must_use]
    pub const fn scope(&self) -> crate::EventScope {
        match self.conversation_id {
            Some(conversation_id) => crate::EventScope::Conversation { conversation_id },
            None => crate::EventScope::Person {
                person_id: self.person_id,
            },
        }
    }

    pub fn validate(&self) -> Result<(), crate::InterpretationValidationError> {
        self.interpretation.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderDueEvent {
    pub reference: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalUpdatedEvent {
    pub goal_id: GoalId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCompletedEvent {
    pub goal_id: GoalId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProspectiveMemoryEvent {
    pub open_loop_id: OpenLoopId,
}

/// A host-generated opportunity for the agent to continue an active
/// conversation without a new inbound message.
///
/// The conversation scope carries the routing identity. The host remains
/// responsible for admission, cooldowns, and eligibility.
///
/// `conversation_kind` and `person_id` are copied from the host-side
/// lifecycle claim when available. They are deliberately optional so events
/// written by older hosts (whose payload was `{}`) remain readable. Keeping
/// this trusted routing context on the event means a tick can still be
/// planned after the bounded working-state snapshot has evicted the original
/// inbound message.
///
/// # 为什么读数跟着事件走
///
/// **没有入站消息的回合，Core 手里只有路由。** 而"她此刻要不要主动开口"要读的那些
/// 事实——关系等级、记忆锚点、闲了多久、宿主自己的全局闸门——全部只有宿主知道，
/// 也不进 Core 的持久状态（见 `docs/proactive-into-expression-plan.md` §2）。
///
/// 所以宿主在**提交 tick 时**把它们打包挂在事件上，Core 在同一个回合里用它们做**唯一
/// 一次**判定（注意 → 情境 → 表达判定 → 规划 → 仲裁 → 投递）。三个字段都
/// `Option` + `serde(default)`：旧宿主（载荷是 `{}`）写的事件仍然可读，读数为空时
/// 判定退化成"没有读数"而不是报错。
///
/// 这三个类型都是**宿主投影**：它们由宿主从配置与读数折出来，Core 不读配置、
/// 也不修改它们。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AutonomousConversationTickEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<ConversationKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<PersonId>,
    /// Host-side claim token. Older hosts may omit it; current schedulers use
    /// it to ensure a stale claim cannot finish a newer claim for the same
    /// conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_token: Option<u64>,
    /// 宿主自己的读数与三道全局闸门（社交电量、系统负载、全局冷却、当日配额）
    /// 以及它那把显著度尺子。`None` = 这个宿主没带读数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<crate::proactive::ProactiveContext>,
    /// 这次开口的理由读数（关系等级、好奇、记忆与近期事件的显著度、闲了多久）。
    /// `None` = 宿主没给候选，判定按"没有落点"处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<crate::proactive::ProactiveCandidate>,
    /// 判据表（宿主从配置折进来）。`None` = 用 Core 的默认判据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<crate::proactive::ProactiveTuning>,
    /// 这一轮正在做的事：到期承诺、未闭合线索或唤醒的正文。
    /// 没有时判定才退回动机名。旧事件不带这个字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionSucceededEvent {
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionFailedEvent {
    pub idempotency_key: String,
    pub error_category: String,
}

/// A proposed action that was refused before a host attempted a side effect.
///
/// Rejections are events as well as return values so callers can feed the
/// decision back into the same bounded runtime without pretending delivery
/// failed at the platform layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRejectedEvent {
    pub idempotency_key: String,
    pub reason: String,
}

/// A perception kind the host declares instead of Core learning it.
///
/// Core has no idea what "build failed" or "the sensor tripped" means, and after
/// this it does not have to (台账 §1.3). The host declares the kind's name and
/// the one attribute Core needs in order to decide whether this is worth a
/// round — its **attention tier** — and Core decides from that declaration,
/// exactly as it decides a tool's reach from the host's declared effect.
///
/// Adding a new perception kind therefore costs Core **zero** edits: one
/// declaration plus one event. `CallEnded` is the proof: it used to be a
/// dedicated Core variant (perception kind + payload type + outcome enum +
/// `EventType` spelling + attention branch + prompt branch + persisted value,
/// 6–8 edits), and it now travels through this channel with no Core-side
/// vocabulary at all — the QQ host owns the kind name, the tier and the prose.
///
/// The names below are deliberately *not* Core's business: `kind` is a key the
/// host owns and Core only bounds and carries, and `summary` is prose Core
/// passes through without parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostDeclaredEvent {
    /// 宿主给这个种类起的名字：稳定、小写、点分（`build.failed`）。
    ///
    /// 它是声明与落盘用的键，不是给人看的散文（人读的是 `summary`）。有界、
    /// 非空、不含 NUL —— 它会进日志、工作状态与期望模式。
    kind: String,
    /// 这个种类该占她多少注意力（忽略 / 观察 / 关注 / 必办）。
    ///
    /// **宿主声明而不是 Core 决定**：只有宿主知道"构建失败"是要她马上处理，
    /// 还是记一笔就够。Core 拥有的是这四档的语义与后果（哪一档会花一轮）。
    attention: crate::AttentionDisposition,
    /// 宿主自己写的一句话摘要（有界）。Core 不解析它，只把它带进这一轮。
    summary: String,
}

impl HostDeclaredEvent {
    pub fn new(
        kind: impl Into<String>,
        attention: crate::AttentionDisposition,
        summary: impl Into<String>,
    ) -> Result<Self, EventValidationError> {
        let event = Self {
            kind: kind.into(),
            attention,
            summary: summary.into(),
        };
        event.validate()?;
        Ok(event)
    }

    #[must_use]
    pub fn kind(&self) -> &str {
        &self.kind
    }

    #[must_use]
    pub const fn attention(&self) -> crate::AttentionDisposition {
        self.attention
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    fn validate(&self) -> Result<(), EventValidationError> {
        check_payload_size(
            "host_event_kind",
            self.kind.len(),
            MAX_HOST_EVENT_KIND_BYTES,
        )?;
        check_payload_size(
            "host_event_summary",
            self.summary.len(),
            MAX_HOST_EVENT_SUMMARY_BYTES,
        )?;
        check_payload_char_count(
            "host_event_summary",
            self.summary.chars().count(),
            MAX_HOST_EVENT_SUMMARY_CHARS,
        )?;
        if self.kind.trim().is_empty() || self.kind.contains('\0') {
            return Err(EventValidationError::InvalidHostEventKind);
        }
        Ok(())
    }
}

/// 宿主声明的种类名与摘要的长度上限。它们会进日志与期望模式，所以有界。
pub const MAX_HOST_EVENT_KIND_BYTES: usize = 128;
pub const MAX_HOST_EVENT_SUMMARY_BYTES: usize = 2 * 1_024;
pub const MAX_HOST_EVENT_SUMMARY_CHARS: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum WorldEventKind {
    MessageReceived(MessageReceivedEvent),
    MessageSent(MessageSentEvent),
    MessageCollisionDetected(MessageCollisionDetectedEvent),
    InteractionCuesObserved(InteractionCuesObservedEvent),
    MessageInterpreted(MessageInterpretedEvent),
    ToolCompleted(ToolCompletedEvent),
    ToolFailed(ToolFailedEvent),
    ReminderDue(ReminderDueEvent),
    GoalUpdated(GoalUpdatedEvent),
    GoalCompleted(GoalCompletedEvent),
    ProspectiveMemoryDue(ProspectiveMemoryEvent),
    AutonomousConversationTick(AutonomousConversationTickEvent),
    ActionSucceeded(ActionSucceededEvent),
    ActionFailed(ActionFailedEvent),
    ActionRejected(ActionRejectedEvent),
    /// 宿主声明的种类（台账 §1.3）。Core 不认识它，只按声明的属性对待它。
    HostDeclared(HostDeclaredEvent),
    IdleTick,
    MaintenanceTick,
    HostStarted,
    HostStopping,
}

impl WorldEventKind {
    /// 这条事件携带的**入站正文**（只有 `MessageReceived` 有）。
    ///
    /// 用途是给长期记忆召回当查询词：她的记忆检索要拿到"对方刚说了什么"才能按相关性
    /// 取记忆，而不是只按重要度取。附件不计入（正文为空时返回空串，调用方按"没有
    /// 查询词"处理即可）。
    #[must_use]
    pub fn message_text(&self) -> Option<&str> {
        match self {
            Self::MessageReceived(message) => Some(message.content.as_text()),
            _ => None,
        }
    }

    #[must_use]
    pub const fn event_type(&self) -> EventType {
        match self {
            Self::MessageReceived(_) => EventType::MessageReceived,
            Self::MessageSent(_) => EventType::MessageSent,
            Self::MessageCollisionDetected(_) => EventType::MessageCollisionDetected,
            Self::InteractionCuesObserved(_) => EventType::InteractionCuesObserved,
            Self::MessageInterpreted(_) => EventType::MessageInterpreted,
            Self::ToolCompleted(_) => EventType::ToolCompleted,
            Self::ToolFailed(_) => EventType::ToolFailed,
            Self::ReminderDue(_) => EventType::ReminderDue,
            Self::GoalUpdated(_) => EventType::GoalUpdated,
            Self::GoalCompleted(_) => EventType::GoalCompleted,
            Self::ProspectiveMemoryDue(_) => EventType::ProspectiveMemoryDue,
            Self::AutonomousConversationTick(_) => EventType::AutonomousConversationTick,
            Self::ActionSucceeded(_) => EventType::ActionSucceeded,
            Self::ActionFailed(_) => EventType::ActionFailed,
            Self::ActionRejected(_) => EventType::ActionRejected,
            Self::HostDeclared(_) => EventType::HostDeclared,
            Self::IdleTick => EventType::IdleTick,
            Self::MaintenanceTick => EventType::MaintenanceTick,
            Self::HostStarted => EventType::HostStarted,
            Self::HostStopping => EventType::HostStopping,
        }
    }
}

impl EventType {
    /// **这一类事件有没有可能产出一句可见回复。**
    ///
    /// 与 [`WorldEventKind::baseline_disposition`] 是同一件事的两种粒度：那个逐条判
    /// （同一种事件带不同载荷结论不同，例如"没点名又没被允许回复"的消息是沉默），
    /// 这里判的是**存在性**——这一类事件里**有没有**载荷能让基线判成 `Reply`。
    ///
    /// 为什么需要它：指标基线要按类抽样给人标注（"该接没接"），而账本里只有事件
    /// 类型。用 `attention` 单独筛会抽出一批**按定义就不可能说话**的记录性事件——
    /// 2026-09-21 实测：12 条 `must_handle × silent` **全部**是 `message_interpreted`
    /// （宿主晚到的解释结果），基线对它的判据本来就是沉默。拿它当"该接没接"去请人
    /// 标注，等于让人去标 12 条假样本。
    ///
    /// **故意不留 `_` 兜底**：新增一种事件时编译器会拦住，逼人当场判一遍
    /// （与 `baseline_disposition` 同一条纪律）。
    #[must_use]
    pub const fn may_produce_a_visible_reply(self) -> bool {
        match self {
            // 载荷允许回复时基线就是 Reply。
            Self::MessageReceived
            | Self::ProspectiveMemoryDue
            | Self::AutonomousConversationTick
            | Self::ToolCompleted
            | Self::ToolFailed => true,
            // 宿主声明的种类：档位由载荷里的 `attention` 定，MustHandle 时才回。
            Self::HostDeclared => true,
            // 以下都是**记录性**事件：她自己动作的回执、别人的动静、宿主生命周期、
            // 心跳、以及宿主晚到的解释结果。基线一律沉默——不是"她选择不说"。
            Self::MessageSent
            | Self::MessageCollisionDetected
            | Self::InteractionCuesObserved
            | Self::MessageInterpreted
            | Self::ReminderDue
            | Self::GoalUpdated
            | Self::GoalCompleted
            | Self::ActionSucceeded
            | Self::ActionFailed
            | Self::ActionRejected
            | Self::IdleTick
            | Self::MaintenanceTick
            | Self::HostStarted
            | Self::HostStopping => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    MessageReceived,
    MessageSent,
    MessageCollisionDetected,
    InteractionCuesObserved,
    /// 晚到的解释结果（见 [`MessageInterpretedEvent`]）。
    MessageInterpreted,
    ToolCompleted,
    ToolFailed,
    ReminderDue,
    GoalUpdated,
    GoalCompleted,
    ProspectiveMemoryDue,
    AutonomousConversationTick,
    ActionSucceeded,
    ActionFailed,
    ActionRejected,
    /// 宿主声明的种类。**具体是哪一种由载荷里的名字携带**：`EventType` 是
    /// "这一类"，它保持 `Copy`，而线上取值一个没动（台账 §7 第六步）。
    HostDeclared,
    IdleTick,
    MaintenanceTick,
    HostStarted,
    HostStopping,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldEvent {
    id: EventId,
    occurred_at: DateTime<Utc>,
    scope: EventScope,
    priority: EventPriority,
    trace: TraceContext,
    kind: WorldEventKind,
    /// Optional trusted actor provenance for host-produced action results.
    ///
    /// This lives on the envelope rather than the public payload structs so
    /// older callers that construct `ToolCompletedEvent`/`ToolFailedEvent`
    /// remain source-compatible. Missing provenance is intentionally treated
    /// as unauthorised for actions that require an actor.
    // Provenance is process-local trust data. It may be serialized for
    // diagnostics, but wire input must never be able to mint an actor.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    actor: Option<PersonId>,
    /// Opaque originating Core message for derived action results. This is
    /// process-local context used by adapters that need to map back to a
    /// platform message; it is never accepted from or emitted to the wire.
    #[serde(skip)]
    source_message_id: Option<MessageId>,
    /// Trusted explicit message-count contract captured by the host at ingress.
    /// It is process-local envelope metadata, so a wire payload cannot mint or
    /// alter the contract while derived tool-result events retain it.
    #[serde(skip)]
    requested_message_count: Option<u8>,
    /// **这条事件是不是"已经进过感知层"的一次重放。**
    ///
    /// 给"决策补交"用（`plugins/model` 的 `promote_shadow_candidate`）：被门挡下的
    /// 一条消息本来已经作为观察进过一次感知层（工作记忆、情绪与关系的减量都在
    /// `prepare_turn_input` 里跑过），补交时**不能把这些增量再记一遍**。
    ///
    /// 与 `actor` / `requested_message_count` 同类：**进程内的信封标记**，
    /// 线上输入不可能铸造它（`serde(skip)`），所以平台侧伪造不了。
    #[serde(skip)]
    already_observed: bool,
    /// Trusted request-level preference for how tool result follow-ups should
    /// be delivered. It follows the causal chain but cannot be set by wire
    /// input.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    tool_notification_policy: Option<ToolNotificationPolicy>,
    /// **解释后事件**：宿主那一次会话理解给出的"这条消息是什么意思"。
    ///
    /// 与 `actor` / `source_message_id` 同一个理由挂在信封上而不是 payload 结构体上：
    /// 旧调用方构造 payload 时一个字节都不用改。没带它的事件不会因此掉出主链——
    /// 入站消息按自己的结构标记退回推导（见 [`WorldEvent::interpreted`]）。
    ///
    /// 它**可以被序列化**：这一格的数据本来就来自宿主，不是 Core 自己的信任数据，
    /// 所以线稿往返没有"伪造权限"的问题（与 `actor` 相反）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interpretation: Option<InterpretedMessage>,
}

impl WorldEvent {
    #[must_use]
    pub fn new(
        occurred_at: DateTime<Utc>,
        scope: EventScope,
        priority: EventPriority,
        kind: WorldEventKind,
    ) -> Self {
        let id = EventId::new();
        Self {
            id,
            occurred_at,
            scope,
            priority,
            trace: TraceContext::root(id),
            kind,
            actor: None,
            source_message_id: None,
            already_observed: false,
            requested_message_count: None,
            tool_notification_policy: None,
            interpretation: None,
        }
    }

    /// **这条事件是"已经观察过"的重放**（见 `already_observed` 字段）。
    #[must_use]
    pub const fn already_observed(&self) -> bool {
        self.already_observed
    }

    /// 把这条事件标成"已经观察过"：感知层只更新注意力与工作记忆的**读取**，
    /// 不再跑一次减量。
    #[must_use]
    pub fn mark_already_observed(mut self) -> Self {
        self.already_observed = true;
        self
    }

    #[must_use]
    pub fn message_received(priority: EventPriority, message: MessageReceivedEvent) -> Self {
        Self::new(
            message.timestamp,
            EventScope::Conversation {
                conversation_id: message.conversation_id,
            },
            priority,
            WorldEventKind::MessageReceived(message),
        )
    }

    pub fn derived_from(
        parent: &Self,
        occurred_at: DateTime<Utc>,
        scope: EventScope,
        priority: EventPriority,
        kind: WorldEventKind,
        max_depth: u8,
    ) -> Result<Self, TraceError> {
        parent
            .validate_trace(max_depth)
            .map_err(|_| TraceError::InvalidContext)?;
        let id = EventId::new();
        Ok(Self {
            id,
            occurred_at,
            scope,
            priority,
            trace: parent.trace.child(parent.id, max_depth)?,
            kind,
            actor: None,
            source_message_id: parent.source_message_id(),
            // **派生事件默认是"没观察过"**：工具结果、动作回执都是新的事实，
            // 该走自己的减量。只有宿主显式标记的补交才是重放。
            already_observed: false,
            requested_message_count: parent.requested_message_count,
            tool_notification_policy: parent.tool_notification_policy(),
            // 派生事件不是那条入站消息本身：它有自己的种类，把它爹的解释结果一起
            // 继承下去只会让"这条工具结果是什么意思"这句问不出答案的话看起来像有答案。
            interpretation: None,
        })
    }

    #[must_use]
    pub const fn id(&self) -> EventId {
        self.id
    }

    #[must_use]
    pub const fn occurred_at(&self) -> DateTime<Utc> {
        self.occurred_at
    }

    #[must_use]
    pub const fn scope(&self) -> EventScope {
        self.scope
    }

    #[must_use]
    pub const fn priority(&self) -> EventPriority {
        self.priority
    }

    #[must_use]
    pub const fn trace(&self) -> TraceContext {
        self.trace
    }

    #[must_use]
    pub const fn kind(&self) -> &WorldEventKind {
        &self.kind
    }

    /// Returns the trusted actor provenance attached by the producing host.
    #[must_use]
    pub const fn actor(&self) -> Option<PersonId> {
        self.actor
    }

    /// Attaches trusted actor provenance to a derived event.
    #[must_use]
    pub const fn with_actor(mut self, actor: PersonId) -> Self {
        self.actor = Some(actor);
        self
    }

    /// 给这条事件挂上**解释结果**——解释后事件的唯一写法。
    ///
    /// 宿主在**已经跑过**的那一次会话理解里拿到分类，把它交给 Core；Core 不会因为
    /// 少了这一格就自己去调一次模型（那就把"分类"变成了每条消息的额外成本）。
    #[must_use]
    pub fn with_interpretation(mut self, interpretation: InterpretedMessage) -> Self {
        self.interpretation = Some(interpretation);
        self
    }

    /// 这条事件的**解释结果**；没有"消息在说什么"这回事的事件返回 `None`。
    ///
    /// 宿主挂了解释结果就用它；没挂时，入站消息按自己的结构标记退回推导
    /// （[`InterpretedMessage::from_legacy_markers`]，证据来源如实记成
    /// [`InterpretationEvidence::HostDeclared`]）。
    ///
    /// 这是主链上"解释结果"那一格的**唯一读法**：注意力与后面的消费方都从这里取，
    /// 免得两处各自去读散装标记、慢慢读出两个答案。
    #[must_use]
    pub fn interpreted(&self) -> Option<InterpretedMessage> {
        if let Some(interpretation) = self.interpretation {
            return Some(interpretation);
        }
        match self.kind() {
            WorldEventKind::MessageReceived(message) => {
                Some(InterpretedMessage::from_legacy_markers(message))
            }
            _ => None,
        }
    }

    /// Returns the originating Core message for this event's causal chain.
    /// Received messages derive it from their payload; later derived events
    /// carry it on the private envelope.
    #[must_use]
    pub const fn source_message_id(&self) -> Option<MessageId> {
        match self.source_message_id {
            Some(message_id) => Some(message_id),
            None => match &self.kind {
                WorldEventKind::MessageReceived(message) => Some(message.message_id),
                _ => None,
            },
        }
    }

    /// Returns the host-validated explicit message-count contract carried by
    /// this event's causal chain.
    #[must_use]
    pub const fn requested_message_count(&self) -> Option<u8> {
        self.requested_message_count
    }

    /// Attaches a bounded explicit message-count contract to an ingress event.
    /// Values outside the supported compact range are ignored so callers cannot
    /// create an unbounded delivery plan through metadata alone.
    ///
    /// The bounds live in [`REQUESTED_MESSAGE_COUNT_RANGE`] and the host derives
    /// its own per-turn batch limits from the same constant, so they cannot drift
    /// apart. It was 8 until an explicit "连续给我发10条消息" was silently dropped
    /// here, which made the model fall back to writing its own numbered list and
    /// get cut off mid-list.
    #[must_use]
    pub fn with_requested_message_count(mut self, count: Option<usize>) -> Self {
        self.requested_message_count = count
            .and_then(|count| u8::try_from(count).ok())
            .filter(|count| REQUESTED_MESSAGE_COUNT_RANGE.contains(count));
        self
    }

    #[must_use]
    pub const fn tool_notification_policy(&self) -> Option<ToolNotificationPolicy> {
        self.tool_notification_policy
    }

    #[must_use]
    pub const fn with_tool_notification_policy(mut self, policy: ToolNotificationPolicy) -> Self {
        self.tool_notification_policy = Some(policy);
        self
    }

    pub fn validate(&self, max_trace_depth: u8) -> Result<(), EventValidationError> {
        self.validate_trace(max_trace_depth)?;
        self.validate_scope()?;
        // 解释结果来自宿主/线稿，进门就校验一次：越界的置信度要在门口挡下，
        // 而不是让它在后面参与判定时悄悄当作满值用。
        if let Some(interpretation) = self.interpretation {
            interpretation
                .validate()
                .map_err(EventValidationError::InvalidInterpretation)?;
        }
        self.validate_payload()
    }

    fn validate_trace(&self, max_trace_depth: u8) -> Result<(), EventValidationError> {
        if self.trace.depth > max_trace_depth {
            return Err(EventValidationError::TraceDepthExceeded {
                depth: self.trace.depth,
                maximum: max_trace_depth,
            });
        }
        let valid = self.trace.trace_id == self.trace.root_event_id
            && match self.trace.depth {
                0 => self.trace.root_event_id == self.id && self.trace.parent_event_id.is_none(),
                1 => {
                    self.trace.root_event_id != self.id
                        && self.trace.parent_event_id == Some(self.trace.root_event_id)
                }
                _ => {
                    self.trace.root_event_id != self.id
                        && self.trace.parent_event_id.is_some_and(|parent| {
                            parent != self.id && parent != self.trace.root_event_id
                        })
                }
            };
        if !valid {
            return Err(EventValidationError::InvalidTraceContext);
        }
        Ok(())
    }

    pub(crate) fn validate_scope(&self) -> Result<(), EventValidationError> {
        let expected_conversation = match &self.kind {
            WorldEventKind::MessageReceived(message) => {
                if message.timestamp != self.occurred_at {
                    return Err(EventValidationError::TimestampMismatch);
                }
                Some(message.conversation_id)
            }
            WorldEventKind::MessageSent(message) => {
                if message.timestamp != self.occurred_at {
                    return Err(EventValidationError::TimestampMismatch);
                }
                Some(message.conversation_id)
            }
            WorldEventKind::MessageCollisionDetected(collision) => Some(collision.conversation_id),
            _ => None,
        };
        if let Some(expected) = expected_conversation
            && self.scope.conversation_id() != Some(expected)
        {
            return Err(EventValidationError::ScopeMismatch);
        }

        let expected_goal = match &self.kind {
            WorldEventKind::GoalUpdated(goal) => Some(goal.goal_id),
            WorldEventKind::GoalCompleted(goal) => Some(goal.goal_id),
            _ => None,
        };
        if let Some(expected) = expected_goal
            && self.scope != (EventScope::Goal { goal_id: expected })
        {
            return Err(EventValidationError::ScopeMismatch);
        }
        if let WorldEventKind::InteractionCuesObserved(cues) = &self.kind
            && self.scope
                != (EventScope::Person {
                    person_id: cues.person_id,
                })
        {
            return Err(EventValidationError::ScopeMismatch);
        }
        if let WorldEventKind::MessageInterpreted(interpreted) = &self.kind
            && self.scope != interpreted.scope()
        {
            return Err(EventValidationError::ScopeMismatch);
        }
        if matches!(
            self.kind,
            WorldEventKind::IdleTick
                | WorldEventKind::MaintenanceTick
                | WorldEventKind::HostStarted
                | WorldEventKind::HostStopping
        ) && self.scope != EventScope::Global
        {
            return Err(EventValidationError::ScopeMismatch);
        }
        if let WorldEventKind::AutonomousConversationTick(tick) = &self.kind {
            // tick 有两种形态，作用域各随其形：
            //
            // - **会话里的续聊**：作用域是那段会话（"她还在这段对话里，要不要再说一句"）；
            // - **主动接触一个人**：作用域是**那个人**（"她要不要去找他"）。落点本来就
            //   是一个人，投递时由宿主解析成他的私聊会话；Executive 的冷却与配额也因此
            //   记在他名下。
            //
            // 两者都要求 `person_id` 与作用域**指向同一个人**：不一致的事件会让判定读
            // 一个人的状态、却把账记到另一个人头上。
            let consistent = match (self.scope, tick.person_id) {
                (EventScope::Conversation { .. }, _) => true,
                (EventScope::Person { person_id }, Some(tick_person)) => person_id == tick_person,
                (EventScope::Person { .. }, None)
                | (EventScope::Goal { .. } | EventScope::Global, _) => false,
            };
            if !consistent {
                return Err(EventValidationError::ScopeMismatch);
            }
        }
        Ok(())
    }

    fn validate_payload(&self) -> Result<(), EventValidationError> {
        const MAX_OPERATION_BYTES: usize = 1_024;
        const MAX_REFERENCE_BYTES: usize = 1_024;
        const MAX_IDEMPOTENCY_KEY_BYTES: usize = 512;
        const MAX_ERROR_CATEGORY_BYTES: usize = 256;

        match &self.kind {
            WorldEventKind::MessageReceived(message) => {
                validate_event_message_content(&message.content)
            }
            WorldEventKind::MessageSent(message) => message
                .content
                .as_ref()
                .map_or(Ok(()), validate_event_message_content),
            WorldEventKind::ToolCompleted(tool) => {
                check_payload_size("tool_operation", tool.operation.len(), MAX_OPERATION_BYTES)?;
                check_payload_size("tool_output", tool.output.len(), MAX_TOOL_RESULT_BYTES)?;
                check_payload_char_count(
                    "tool_output",
                    tool.output.chars().count(),
                    MAX_TOOL_RESULT_CHARS,
                )
            }
            WorldEventKind::ToolFailed(tool) => {
                check_payload_size("tool_operation", tool.operation.len(), MAX_OPERATION_BYTES)?;
                check_payload_size(
                    "error_category",
                    tool.error_category.len(),
                    MAX_ERROR_CATEGORY_BYTES,
                )?;
                check_payload_size(
                    "tool_error_detail",
                    tool.detail.len(),
                    MAX_TOOL_ERROR_DETAIL_BYTES,
                )?;
                check_payload_char_count(
                    "tool_error_detail",
                    tool.detail.chars().count(),
                    MAX_TOOL_ERROR_DETAIL_CHARS,
                )
            }
            WorldEventKind::InteractionCuesObserved(cues) => cues.validate(),
            WorldEventKind::MessageInterpreted(interpreted) => interpreted
                .validate()
                .map_err(EventValidationError::InvalidInterpretation),
            WorldEventKind::ReminderDue(reminder) => check_payload_size(
                "reminder_reference",
                reminder.reference.len(),
                MAX_REFERENCE_BYTES,
            ),
            WorldEventKind::ActionSucceeded(action) => check_payload_size(
                "idempotency_key",
                action.idempotency_key.len(),
                MAX_IDEMPOTENCY_KEY_BYTES,
            ),
            WorldEventKind::ActionFailed(action) => {
                check_payload_size(
                    "idempotency_key",
                    action.idempotency_key.len(),
                    MAX_IDEMPOTENCY_KEY_BYTES,
                )?;
                check_payload_size(
                    "error_category",
                    action.error_category.len(),
                    MAX_ERROR_CATEGORY_BYTES,
                )
            }
            WorldEventKind::ActionRejected(action) => {
                check_payload_size(
                    "idempotency_key",
                    action.idempotency_key.len(),
                    MAX_IDEMPOTENCY_KEY_BYTES,
                )?;
                check_payload_size(
                    "action_rejection_reason",
                    action.reason.len(),
                    MAX_ERROR_CATEGORY_BYTES,
                )
            }
            WorldEventKind::HostDeclared(host) => host.validate(),
            WorldEventKind::AutonomousConversationTick(tick) => {
                if tick.claim_token == Some(0)
                    || (tick.claim_token.is_some() && tick.conversation_kind.is_none())
                {
                    return Err(EventValidationError::InvalidAutonomousTickContext);
                }
                if let Some(tuning) = tick.tuning
                    && let Err(error) = tuning.validate()
                {
                    return Err(EventValidationError::InvalidAutonomousTickTuning {
                        field: error.tuning_field(),
                    });
                }
                match (tick.conversation_kind, tick.person_id) {
                    (Some(ConversationKind::Direct), _)
                    | (Some(ConversationKind::Group), None)
                    | (None, None) => Ok(()),
                    (Some(ConversationKind::System), _)
                    | (Some(ConversationKind::Group), Some(_))
                    | (None, Some(_)) => Err(EventValidationError::InvalidAutonomousTickContext),
                }
            }
            _ => Ok(()),
        }
    }
}

fn validate_event_message_content(content: &MessageContent) -> Result<(), EventValidationError> {
    match content.validate() {
        Ok(()) => Ok(()),
        Err(MessageValidationError::TextTooLong { length, maximum }) => {
            Err(EventValidationError::PayloadTooLarge {
                field: "message_content",
                length,
                maximum,
            })
        }
        Err(MessageValidationError::TextTooManyCharacters { length, maximum }) => {
            Err(EventValidationError::PayloadTooLong {
                field: "message_content",
                length,
                maximum,
            })
        }
        Err(error) => Err(EventValidationError::InvalidMessageContent(error)),
    }
}

fn check_payload_size(
    field: &'static str,
    length: usize,
    maximum: usize,
) -> Result<(), EventValidationError> {
    if length > maximum {
        return Err(EventValidationError::PayloadTooLarge {
            field,
            length,
            maximum,
        });
    }
    Ok(())
}

fn check_payload_char_count(
    field: &'static str,
    length: usize,
    maximum: usize,
) -> Result<(), EventValidationError> {
    if length > maximum {
        return Err(EventValidationError::PayloadTooLong {
            field,
            length,
            maximum,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EventValidationError {
    /// 宿主声明的种类名就是它的键：空的或含 NUL 的名字既进不了日志也进不了
    /// 期望模式，所以在这里就挡住，而不是等到落盘。
    #[error("host-declared event kind must be non-empty and must not contain NUL")]
    InvalidHostEventKind,
    #[error("event trace depth {depth} exceeds runtime maximum {maximum}")]
    TraceDepthExceeded { depth: u8, maximum: u8 },
    #[error("event trace context is internally inconsistent")]
    InvalidTraceContext,
    #[error("event scope does not match its domain payload")]
    ScopeMismatch,
    #[error("autonomous conversation tick has an invalid routing context")]
    InvalidAutonomousTickContext,
    /// tick 上带的**宿主判据表**不合法（除零、门限越界），`field` 是出错的字段。
    ///
    /// 它在门口就被挡下，而不是等判定跑起来才失败：一张除零的判据表会让"因这条动机
    /// 开口"整支永远不成立，而那种失效是安静的。
    #[error("autonomous conversation tick carries an invalid proactive tuning field `{field}`")]
    InvalidAutonomousTickTuning { field: &'static str },
    #[error("event timestamp does not match its message payload")]
    TimestampMismatch,
    #[error("event carries an invalid interpretation: {0}")]
    InvalidInterpretation(crate::InterpretationValidationError),
    #[error("event contains invalid message content: {0}")]
    InvalidMessageContent(MessageValidationError),
    #[error("event payload `{field}` is {length} bytes, above maximum {maximum}")]
    PayloadTooLarge {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
    #[error("event payload `{field}` is {length} characters, above maximum {maximum}")]
    PayloadTooLong {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
    #[error("interaction cue `{field}` is outside its fixed-point range")]
    InteractionCueOutOfRange { field: &'static str },
}

#[cfg(test)]
mod tests {
    /// 历史与记忆里必须看得出"怎么说的"：语音/唱歌带前缀，纯文字不带。
    /// 线上 2026-09-14 19:38 她唱了一段，两分钟后却答"歌我没听到呀，你发的是
    /// 文字"——因为 `as_text()` 把表达方式抹掉了。
    /// 测试用的宿主形态声明。
    ///
    /// **它们故意长得像某个真实宿主的三种形态**，但它们住在测试里——Core 的生产代码
    /// 里没有任何一个具体形态的名字。宿主怎么声明，见
    /// `plugins/model/src/yunxi/host_mediums.rs`。
    fn voice_form() -> HostForm {
        HostForm::new("test.voice")
            .with_speech_compatible(true)
            .with_history_label("语音")
    }

    fn sing_form(template: &str) -> HostForm {
        HostForm::new("test.sing")
            .with_detail(template)
            .with_history_label("唱歌")
    }

    fn sticker_form(label: &str) -> HostForm {
        HostForm::new("test.sticker")
            .with_detail(label)
            .with_history_label("表情包")
            .with_history_detail(true)
            .with_stands_alone(true)
    }

    #[test]
    fn history_text_keeps_how_it_was_said() {
        assert_eq!(
            MessageContent::text("我在的呀。").history_text(),
            "我在的呀。"
        );
        assert_eq!(
            MessageContent::text("我在的呀。")
                .with_form(voice_form())
                .expect("form")
                .history_text(),
            "[语音] 我在的呀。"
        );
        // 唱歌的模板名是投递细节，不进历史——历史只记"她唱了"。
        assert_eq!(
            MessageContent::text("今天的风轻轻吹过")
                .with_form(sing_form("xiaoxingxing"))
                .expect("form")
                .history_text(),
            "[唱歌] 今天的风轻轻吹过"
        );
        // 三种表达方式的正文本身不受影响（投递仍然用它）。
        assert_eq!(
            MessageContent::text("词")
                .with_form(sing_form("t"))
                .expect("form")
                .as_text(),
            "词"
        );
        assert_eq!(
            MessageContent::text("词")
                .with_form(voice_form())
                .expect("form")
                .form()
                .map(HostForm::name),
            Some("test.voice")
        );
        assert_eq!(
            MessageContent::text("词")
                .with_form(sing_form("t"))
                .expect("form")
                .form()
                .and_then(HostForm::detail),
            Some("t")
        );
    }

    /// 只发表情的回合同样是"怎么说的"：没有正文时，历史里绝不能是一片空白。
    #[test]
    fn history_text_keeps_a_form_only_reply_visible() {
        assert_eq!(
            MessageContent::text("")
                .with_form(sticker_form("无语又想笑"))
                .expect("form")
                .history_text(),
            "[表情包] 无语又想笑"
        );
        assert_eq!(
            MessageContent::text("我也是")
                .with_form(sticker_form("无语又想笑"))
                .expect("form")
                .history_text(),
            "[表情包] 无语又想笑 我也是"
        );
        assert_eq!(
            MessageContent::text("")
                .with_form(sticker_form("无语又想笑"))
                .expect("form")
                .form()
                .and_then(HostForm::detail),
            Some("无语又想笑")
        );
        assert_eq!(MessageContent::text("没有形态").form(), None);
    }

    /// 只带"能独立成条"的形态才算非空；不带这个声明的形态仍然需要正文。
    /// 这条判据完全来自宿主的声明，Core 不认识任何具体形态。
    #[test]
    fn a_form_only_content_is_not_empty_when_the_host_declares_it_stands_alone() {
        assert!(MessageContent::text("   ").is_empty());
        assert!(
            !MessageContent::text("   ")
                .with_form(sticker_form("开心"))
                .expect("form")
                .is_empty()
        );
        assert!(
            MessageContent::text("   ")
                .with_form(voice_form())
                .expect("form")
                .is_empty(),
            "没有声明 stands_alone 的形态不能把空正文变成一条回复"
        );
    }

    #[test]
    fn host_form_fields_are_bounded_and_single_line() {
        assert!(
            MessageContent::text("在的")
                .with_form(sticker_form("开心"))
                .expect("form")
                .validate()
                .is_ok()
        );
        assert!(
            MessageContent::text("在的")
                .with_form(HostForm::new("test.sticker").with_detail("   "))
                .is_err(),
            "空载荷必须 fail-closed"
        );
        assert!(
            MessageContent::text("在的")
                .with_form(HostForm::new("test.sticker").with_detail("开心\n第二行"))
                .is_err(),
            "载荷必须是单行"
        );
        let too_long = "开".repeat(super::MAX_HOST_FORM_DETAIL_CHARS + 1);
        assert!(
            MessageContent::text("在的")
                .with_form(HostForm::new("test.sticker").with_detail(too_long))
                .is_err()
        );
        // 名字只能是稳定的小写点分形状。
        assert!(
            MessageContent::text("在的")
                .with_form(HostForm::new("Test.Sticker").with_detail("开心"))
                .is_err()
        );
        assert!(
            MessageContent::text("在的")
                .with_form(HostForm::new("test sticker").with_detail("开心"))
                .is_err()
        );
        // 声明了"历史里带载荷"却没给载荷，是自相矛盾的声明。
        assert!(
            MessageContent::text("在的")
                .with_form(HostForm::new("test.sticker").with_history_detail(true))
                .is_err()
        );
    }

    /// **泛化的证明**：Core 只按宿主声明的属性判，不认识任何具体形态。
    ///
    /// 一个 Core 从未听说过、也不该听说的形态，四条判据全部成立——这正是
    /// "加一个新的内容形态，Core 改动处数 = 0"那句话的可执行版本。旧实现里这三条判据
    /// 读的是 `sticker_label().is_some() || is_sing()` 这类硬编码字段，第二个宿主换个
    /// 形态就必须改 Core。
    #[test]
    fn core_reasons_about_a_form_it_has_never_heard_of() {
        let unknown = HostForm::new("somewhere.else")
            .with_detail("opaque-payload")
            .with_history_label("外面来的")
            .with_history_detail(true)
            .with_stands_alone(true);
        let content = MessageContent::text("").with_form(unknown).expect("form");

        // 1) "自己算一条完整回复"来自宿主声明。
        assert!(
            !content.is_empty(),
            "stands_alone 是宿主声明的，Core 不需要知道这个形态是什么"
        );
        // 2) 进历史与记忆的标记词也来自宿主声明。
        assert_eq!(content.history_text(), "[外面来的] opaque-payload");
        // 3) "能不能搭在只能出声的媒介上"同样来自宿主声明（默认 false）。
        let speech_only = crate::SpeakMedium::HostDeclared(
            crate::HostMedium::new("x.y", true, true).expect("medium"),
        );
        assert_eq!(
            crate::proactive::validate_speak_medium(&speech_only, &content)
                .expect_err("只能出声的媒介带不了它"),
            crate::ProactiveValidationError::SpeechOnlyMediumRequiresSpeech
        );
        // 4) 声明成说得出来之后，同一条内容就能过——Core 的判据真的只看属性。
        let speakable = MessageContent::text("")
            .with_form(
                HostForm::new("somewhere.else")
                    .with_detail("opaque-payload")
                    .with_history_label("外面来的")
                    .with_history_detail(true)
                    .with_stands_alone(true)
                    .with_speech_compatible(true),
            )
            .expect("form");
        assert!(crate::proactive::validate_speak_medium(&speech_only, &speakable).is_ok());
    }

    /// 形态是可选的：没有形态时载荷与改动前的纯文本逐字相同，且仍然能读回旧形状。
    #[test]
    fn a_declared_form_round_trips_and_stays_optional() {
        let with_form = MessageContent::text("在的")
            .with_form(sticker_form("开心"))
            .expect("form");
        let encoded = serde_json::to_value(&with_form).expect("应能序列化");
        assert_eq!(encoded["form"]["name"], serde_json::json!("test.sticker"));
        assert_eq!(encoded["form"]["detail"], serde_json::json!("开心"));
        let decoded: MessageContent = serde_json::from_value(encoded).expect("应能反序列化");
        assert_eq!(decoded, with_form);

        let plain = MessageContent::text("只有正文");
        let encoded = serde_json::to_value(&plain).expect("应能序列化");
        assert!(encoded.get("form").is_none());
        let decoded: MessageContent =
            serde_json::from_value(serde_json::json!({"text": "只有正文"}))
                .expect("不带形态的载荷应能反序列化");
        assert_eq!(decoded, plain);
    }

    use super::{
        Attachment, AttachmentKind, AutonomousConversationTickEvent, EventPriority, EventScope,
        EventType, EventValidationError, GoalCompletedEvent, GoalUpdatedEvent, HostDeclaredEvent,
        HostForm, InteractionCuesObservedEvent, MAX_HOST_EVENT_KIND_BYTES,
        MAX_HOST_EVENT_SUMMARY_BYTES, MAX_MESSAGE_ATTACHMENTS, MAX_TOOL_ERROR_DETAIL_CHARS,
        MAX_TOOL_RESULT_BYTES, Message, MessageContent, MessageInterpretedEvent,
        MessageReceivedEvent, MessageSentEvent, MessageValidationError, ToolCompletedEvent,
        ToolFailedEvent, TraceError, WorldEvent, WorldEventKind,
    };
    use crate::{
        ConversationId, ConversationKind, EventId, GoalId, InteractionCues, InterpretedMessage,
        MessageId, PersonId, ToolNotificationPolicy,
    };
    use chrono::Utc;

    #[test]
    fn derived_events_keep_trace_and_enforce_depth() {
        let root = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::HostStarted,
        );
        let child = WorldEvent::derived_from(
            &root,
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::IdleTick,
            1,
        )
        .expect("first derived event should fit");

        assert_eq!(child.trace().depth(), 1);
        assert_eq!(child.trace().trace_id(), root.trace().trace_id());
        assert_eq!(child.trace().root_event_id(), root.id());
        assert_eq!(child.trace().parent_event_id(), Some(root.id()));
        assert_eq!(
            WorldEvent::derived_from(
                &child,
                Utc::now(),
                EventScope::Global,
                EventPriority::Normal,
                WorldEventKind::IdleTick,
                1,
            ),
            Err(TraceError::DepthExceeded {
                depth: 2,
                max_depth: 1,
            })
        );
    }

    #[test]
    fn derived_events_keep_the_opaque_source_message_context() {
        let message_id = MessageId::new();
        let conversation_id = ConversationId::new();
        let root = WorldEvent::message_received(
            EventPriority::High,
            MessageReceivedEvent {
                message_id,
                conversation_id,
                sender: PersonId::new(),
                content: MessageContent::text("查资料"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Direct,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: true,
                visible_reply_allowed: true,
            },
        )
        .with_requested_message_count(Some(2));
        let child = WorldEvent::derived_from(
            &root,
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::ToolCompleted(ToolCompletedEvent {
                operation: "web.search".to_owned(),
                output: "结果".to_owned(),
                requires_follow_up: true,
            }),
            8,
        )
        .expect("derived tool event should be valid");
        assert_eq!(root.source_message_id(), Some(message_id));
        assert_eq!(child.source_message_id(), Some(message_id));
        assert_eq!(root.requested_message_count(), Some(2));
        assert_eq!(child.requested_message_count(), Some(2));
    }

    /// 作为事件的载荷**每个字段都必须写全**：没有"缺字段就按某个缺省读"这回事。
    ///
    /// **逐个字段**试，不图省事一次删两个：一次删两个字段的写法在"只加回一个缺省"时
    /// 仍然会失败（另一个字段还缺着），测试就咬不住了——这条是按字段钉的。
    ///
    /// 它挡的是"顺手给旧载荷加个缺省"：那会让宿主与 Core 的语义在升级窗口里分叉
    /// （同一个字段，一边按缺省、一边按显式值），而两边本来是同一个二进制。
    #[test]
    fn tool_events_require_every_field() {
        let completed = serde_json::json!({
            "operation": "weather.current",
            "output": "sunny",
            "requires_follow_up": false
        });
        let failed = serde_json::json!({
            "operation": "weather.current",
            "error_category": "timeout",
            "detail": "no reply",
            "requires_follow_up": true
        });
        let drop_field = |value: &serde_json::Value, field: &str| {
            let mut partial = value.clone();
            partial
                .as_object_mut()
                .expect("payload is an object")
                .remove(field);
            partial
        };
        for field in ["operation", "output", "requires_follow_up"] {
            assert!(
                serde_json::from_value::<ToolCompletedEvent>(drop_field(&completed, field))
                    .is_err(),
                "完成事件缺 {field} 必须读不出来"
            );
        }
        for field in [
            "operation",
            "error_category",
            "detail",
            "requires_follow_up",
        ] {
            assert!(
                serde_json::from_value::<ToolFailedEvent>(drop_field(&failed, field)).is_err(),
                "失败事件缺 {field} 必须读不出来"
            );
        }
        // 字段齐全时读得出来，而且值没被吞掉。
        let completed: ToolCompletedEvent =
            serde_json::from_value(completed).expect("字段齐全的完成事件该能读");
        assert_eq!(completed.output, "sunny");
        assert!(!completed.requires_follow_up);
        let failed: ToolFailedEvent =
            serde_json::from_value(failed).expect("字段齐全的失败事件该能读");
        assert_eq!(failed.detail, "no reply");
        assert!(failed.requires_follow_up);
    }

    #[test]
    fn tool_feedback_payloads_are_bounded() {
        let completed = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::High,
            WorldEventKind::ToolCompleted(ToolCompletedEvent {
                operation: "weather.current".to_string(),
                output: "x".repeat(MAX_TOOL_RESULT_BYTES + 1),
                requires_follow_up: true,
            }),
        );
        assert!(matches!(
            completed.validate(8),
            Err(EventValidationError::PayloadTooLarge {
                field: "tool_output",
                ..
            })
        ));

        let failed = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::High,
            WorldEventKind::ToolFailed(ToolFailedEvent {
                operation: "weather.current".to_string(),
                error_category: "timeout".to_string(),
                detail: "错".repeat(MAX_TOOL_ERROR_DETAIL_CHARS + 1),
                requires_follow_up: true,
            }),
        );
        assert!(matches!(
            failed.validate(8),
            Err(EventValidationError::PayloadTooLong {
                field: "tool_error_detail",
                ..
            })
        ));
    }

    #[test]
    fn deserialized_invalid_trace_is_rejected() {
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::HostStarted,
        );
        let mut value = serde_json::to_value(&event).expect("event should serialize");
        value["trace"]["depth"] = serde_json::json!(1);
        let malformed: WorldEvent =
            serde_json::from_value(value).expect("wire shape remains parseable");

        assert_eq!(
            malformed.validate(8),
            Err(super::EventValidationError::InvalidTraceContext)
        );

        let mut value = serde_json::to_value(&event).expect("event should serialize");
        value["trace"]["depth"] = serde_json::json!(1);
        value["trace"]["parent_event_id"] = serde_json::json!(EventId::new().to_string());
        let forged_child: WorldEvent =
            serde_json::from_value(value).expect("wire shape remains parseable");
        assert_eq!(
            forged_child.validate(8),
            Err(super::EventValidationError::InvalidTraceContext)
        );
    }

    #[test]
    fn lifecycle_events_require_global_scope() {
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation {
                conversation_id: ConversationId::new(),
            },
            EventPriority::Normal,
            WorldEventKind::HostStarted,
        );

        assert_eq!(event.validate(8), Err(EventValidationError::ScopeMismatch));
    }

    #[test]
    fn autonomous_conversation_ticks_allow_only_the_two_shapes_they_come_in() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let tick = |person: Option<PersonId>| AutonomousConversationTickEvent {
            conversation_kind: Some(ConversationKind::Direct),
            person_id: person,
            claim_token: None,
            ..Default::default()
        };
        let at = |scope: EventScope, event: AutonomousConversationTickEvent| {
            WorldEvent::new(
                Utc::now(),
                scope,
                EventPriority::Low,
                WorldEventKind::AutonomousConversationTick(event),
            )
        };

        // 1. 会话里的续聊：作用域是那段会话。
        assert_eq!(
            at(
                EventScope::Conversation { conversation_id },
                tick(Some(person_id))
            )
            .validate(8),
            Ok(())
        );
        // 2. 主动接触一个人：作用域就是**那个人**。
        assert_eq!(
            at(EventScope::Person { person_id }, tick(Some(person_id))).validate(8),
            Ok(())
        );
        // 3. 作用域与事件上那个人**必须是同一个人**：不一致会让判定读一个人的状态、
        //    把账记到另一个人头上（冷却、配额、记忆全按那个作用域走）。
        assert_eq!(
            at(
                EventScope::Person { person_id },
                tick(Some(PersonId::new()))
            )
            .validate(8),
            Err(EventValidationError::ScopeMismatch)
        );
        // 4. 人作用域却没有说是谁：读不出落点。
        assert_eq!(
            at(EventScope::Person { person_id }, tick(None)).validate(8),
            Err(EventValidationError::ScopeMismatch)
        );
        // 5. 既不是会话也不是人。
        for scope in [
            EventScope::Global,
            EventScope::Goal {
                goal_id: crate::GoalId::new(),
            },
        ] {
            assert_eq!(
                at(scope, tick(None)).validate(8),
                Err(EventValidationError::ScopeMismatch),
                "{scope:?}"
            );
        }
    }

    #[test]
    fn autonomous_tick_routing_context_is_backward_compatible_and_bounded() {
        let legacy: AutonomousConversationTickEvent =
            serde_json::from_value(serde_json::json!({})).expect("legacy empty payload");
        assert_eq!(legacy, AutonomousConversationTickEvent::default());

        let conversation_id = ConversationId::new();
        let direct = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(AutonomousConversationTickEvent {
                conversation_kind: Some(ConversationKind::Direct),
                person_id: Some(PersonId::new()),
                claim_token: Some(1),
                ..Default::default()
            }),
        );
        assert_eq!(direct.validate(8), Ok(()));

        let group_with_person = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(AutonomousConversationTickEvent {
                conversation_kind: Some(ConversationKind::Group),
                person_id: Some(PersonId::new()),
                claim_token: Some(1),
                ..Default::default()
            }),
        );
        assert_eq!(
            group_with_person.validate(8),
            Err(EventValidationError::InvalidAutonomousTickContext)
        );

        let serialized = serde_json::to_value(direct.kind()).expect("tick should serialize");
        assert_eq!(
            serialized["payload"]["conversation_kind"],
            serde_json::json!("direct")
        );
        // 没带读数时**一个字段都不写**：旧读到的是同一份载荷，而不是三个 `null`。
        for absent in ["context", "candidate", "tuning"] {
            assert!(
                serialized["payload"].get(absent).is_none(),
                "空读数不该出现在载荷里：{absent} => {serialized}"
            );
        }
    }

    /// **旧宿主的 `{}` 载荷仍然可读，带读数的新载荷可以原样往返。**
    ///
    /// 这条钉的是"读数上事件"这一步本身：三个字段全部 `Option` + `#[serde(default)]`。
    /// 把任何一个的 `default` 去掉，旧载荷那句就会红——而它是向后兼容的**唯一**保证
    /// （宿主升级不同步时，旧进程写的事件会被新 Core 读到）。
    #[test]
    fn autonomous_tick_readings_round_trip_and_keep_old_payloads_readable() {
        use crate::proactive::{MotiveCriterion, ProactiveCandidate, ProactiveContext};

        let legacy: AutonomousConversationTickEvent = serde_json::from_value(serde_json::json!({
            "conversation_kind": "direct",
            "claim_token": 7,
        }))
        .expect("旧载荷必须仍然可读");
        assert_eq!(legacy.context, None);
        assert_eq!(legacy.candidate, None);
        assert_eq!(legacy.tuning, None);
        assert_eq!(legacy.activity, None);

        let person_id = PersonId::new();
        let event = AutonomousConversationTickEvent {
            conversation_kind: Some(ConversationKind::Direct),
            person_id: Some(person_id),
            claim_token: Some(7),
            context: Some(
                ProactiveContext::new(70, 12, 38)
                    .expect("valid context")
                    .with_global_suppression(true, false),
            ),
            candidate: Some(
                ProactiveCandidate::new(Some(person_id), 70, 60, 80, 20, 26)
                    .expect("valid candidate")
                    .with_wellbeing_salience(55)
                    .expect("valid wellbeing salience"),
            ),
            tuning: Some(crate::proactive::ProactiveTuning::new(
                MotiveCriterion::new(80, 10),
                35,
                MotiveCriterion::new(60, 3),
                MotiveCriterion::new(75, 4),
                MotiveCriterion::new(50, 4),
                MotiveCriterion::new(75, 10),
            )),
            activity: Some("回头把那张图找给你".to_owned()),
        };
        let encoded = serde_json::to_value(&event).expect("tick with readings should serialize");
        // 读数落在**约定的键**上：读者（回合里的表达判定）按这些名字取，改错名字或把
        // 两个字段写串了，这里就红——"往返相等"本身看不出"两边一起错"。
        assert_eq!(encoded["context"]["social_energy"], serde_json::json!(70));
        assert_eq!(
            encoded["context"]["global_cooldown_active"],
            serde_json::json!(true)
        );
        assert_eq!(
            encoded["context"]["minimum_salience"],
            serde_json::json!(38)
        );
        assert_eq!(encoded["candidate"]["idle_hours"], serde_json::json!(26));
        assert_eq!(
            encoded["candidate"]["wellbeing_salience"],
            serde_json::json!(55)
        );
        assert_eq!(
            encoded["tuning"]["follow_up"]["divisor"],
            serde_json::json!(10)
        );
        assert_eq!(encoded["activity"], serde_json::json!("回头把那张图找给你"));
        // 手写的 `Deserialize` 带 `deny_unknown_fields`：往返一旦对不上（多写一个字段、
        // 少读一个字段）这里就红，而不是等到线上读事件时才炸。
        let decoded: AutonomousConversationTickEvent =
            serde_json::from_value(encoded.clone()).expect("tick with readings should be readable");
        assert_eq!(decoded, event, "读数必须原样往返：{encoded}");

        // 读数也进得了完整事件的那条路（作用域校验与载荷校验一起走一遍）。
        let world = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation {
                conversation_id: ConversationId::new(),
            },
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(event),
        );
        assert_eq!(world.validate(8), Ok(()));
        let world_encoded = serde_json::to_value(&world).expect("world event should serialize");
        let world_decoded: WorldEvent =
            serde_json::from_value(world_encoded).expect("world event should round trip");
        assert_eq!(
            world_decoded.kind(),
            world.kind(),
            "整条事件也要原样往返（读数不能在路上丢）"
        );
    }

    #[test]
    fn goal_events_require_their_goal_scope() {
        let goal_id = GoalId::new();
        let valid = WorldEvent::new(
            Utc::now(),
            EventScope::Goal { goal_id },
            EventPriority::Normal,
            WorldEventKind::GoalUpdated(GoalUpdatedEvent { goal_id }),
        );
        assert_eq!(valid.validate(8), Ok(()));

        let mismatched = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::GoalCompleted(GoalCompletedEvent { goal_id }),
        );
        assert_eq!(
            mismatched.validate(8),
            Err(EventValidationError::ScopeMismatch)
        );
    }

    #[test]
    fn interaction_cues_use_a_validated_fixed_point_wire_format() {
        let person_id = PersonId::new();
        let observed = InteractionCuesObservedEvent::new(
            person_id,
            InteractionCues {
                sentiment_valence: -0.625,
                sentiment_arousal: 0.375,
                sentiment_confidence: 0.875,
                gratitude_strength: 0.75,
            },
        )
        .expect("bounded cues");
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Person { person_id },
            EventPriority::Normal,
            WorldEventKind::InteractionCuesObserved(observed),
        );

        assert_eq!(observed.sentiment_valence_millis, -625);
        assert_eq!(observed.sentiment_arousal_millis, 375);
        assert_eq!(observed.sentiment_confidence_millis, 875);
        assert_eq!(observed.gratitude_strength_millis, 750);
        assert_eq!(event.validate(8), Ok(()));

        let encoded = serde_json::to_string(&event).expect("cue event should serialize");
        let decoded: WorldEvent =
            serde_json::from_str(&encoded).expect("cue event should deserialize");
        assert_eq!(decoded, event);
        assert_eq!(decoded.validate(8), Ok(()));
    }

    #[test]
    fn interaction_cues_reject_out_of_range_fixed_point_values() {
        let person_id = PersonId::new();
        for (observed, field) in [
            (
                InteractionCuesObservedEvent {
                    person_id,
                    sentiment_valence_millis: 1_001,
                    sentiment_arousal_millis: 0,
                    sentiment_confidence_millis: 0,
                    gratitude_strength_millis: 0,
                },
                "sentiment_valence_millis",
            ),
            (
                InteractionCuesObservedEvent {
                    person_id,
                    sentiment_valence_millis: 0,
                    sentiment_arousal_millis: -1_001,
                    sentiment_confidence_millis: 0,
                    gratitude_strength_millis: 0,
                },
                "sentiment_arousal_millis",
            ),
            (
                InteractionCuesObservedEvent {
                    person_id,
                    sentiment_valence_millis: 0,
                    sentiment_arousal_millis: 0,
                    sentiment_confidence_millis: 1_001,
                    gratitude_strength_millis: 0,
                },
                "sentiment_confidence_millis",
            ),
            (
                InteractionCuesObservedEvent {
                    person_id,
                    sentiment_valence_millis: 0,
                    sentiment_arousal_millis: 0,
                    sentiment_confidence_millis: 0,
                    gratitude_strength_millis: 1_001,
                },
                "gratitude_strength_millis",
            ),
        ] {
            let event = WorldEvent::new(
                Utc::now(),
                EventScope::Person { person_id },
                EventPriority::Normal,
                WorldEventKind::InteractionCuesObserved(observed),
            );
            assert_eq!(
                event.validate(8),
                Err(EventValidationError::InteractionCueOutOfRange { field })
            );
        }
    }

    #[test]
    fn interaction_cues_require_their_person_scope() {
        let person_id = PersonId::new();
        let observed = InteractionCuesObservedEvent::new(
            person_id,
            InteractionCues {
                sentiment_confidence: 0.8,
                ..InteractionCues::default()
            },
        )
        .expect("bounded cues");
        let mismatched = WorldEvent::new(
            Utc::now(),
            EventScope::Person {
                person_id: PersonId::new(),
            },
            EventPriority::Normal,
            WorldEventKind::InteractionCuesObserved(observed),
        );

        assert_eq!(
            mismatched.validate(8),
            Err(EventValidationError::ScopeMismatch)
        );
    }

    /// **解释结果的因果字段与信封作用域必须自洽。**
    ///
    /// 判据由 `MessageInterpretedEvent::scope()` 唯一给出：知道会话就按会话走，
    /// 否则按人走。这里三侧一起给——配对的两个都放行，错配的两个都拒——否则
    /// "只要是人作用域就放行"的旧写法也能过。
    #[test]
    fn interpreted_events_require_the_scope_their_causal_ids_imply() {
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let interpretation = InterpretedMessage::new(
            crate::perception::interpretation::SpeechAct::Correction,
            crate::perception::interpretation::InterpretationTarget::Agent,
            crate::perception::interpretation::InterpretationEvidence::HostModel,
            0.9,
        );
        let event = |message_id, scoped_conversation, scope| {
            WorldEvent::new(
                Utc::now(),
                scope,
                EventPriority::Normal,
                WorldEventKind::MessageInterpreted(MessageInterpretedEvent::new(
                    person_id,
                    message_id,
                    scoped_conversation,
                    interpretation,
                )),
            )
        };

        // 知道会话 ⇒ 会话作用域（解释才进得了那个会话的上下文）。
        assert_eq!(
            event(
                Some(MessageId::new()),
                Some(conversation_id),
                EventScope::Conversation { conversation_id },
            )
            .validate(8),
            Ok(())
        );
        // 不知道会话 ⇒ 人作用域（旧宿主的读法）。
        assert_eq!(
            event(None, None, EventScope::Person { person_id }).validate(8),
            Ok(())
        );
        // 字段说会话、信封说人（或反过来）：自相矛盾，不许进。
        assert_eq!(
            event(
                Some(MessageId::new()),
                Some(conversation_id),
                EventScope::Person { person_id },
            )
            .validate(8),
            Err(EventValidationError::ScopeMismatch)
        );
        assert_eq!(
            event(None, None, EventScope::Conversation { conversation_id }).validate(8),
            Err(EventValidationError::ScopeMismatch)
        );
        // 会话对不上号也必须拒——"有会话就行"会让解释落进别人的上下文。
        assert_eq!(
            event(
                Some(MessageId::new()),
                Some(conversation_id),
                EventScope::Conversation {
                    conversation_id: ConversationId::new(),
                },
            )
            .validate(8),
            Err(EventValidationError::ScopeMismatch)
        );
    }

    #[test]
    fn event_round_trips_and_oversized_content_is_rejected() {
        let event = WorldEvent::message_received(
            EventPriority::Normal,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id: ConversationId::new(),
                sender: PersonId::new(),
                content: MessageContent::text("hello"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Direct,
                addressed_to_agent: false,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        );
        let encoded = serde_json::to_string(&event).expect("event should serialize");
        let decoded: WorldEvent = serde_json::from_str(&encoded).expect("event should deserialize");
        assert_eq!(decoded, event);
        assert_eq!(decoded.validate(8), Ok(()));

        // 宿主与 Core 同仓同发，所以**没有"老载荷"这回事**：少一个字段就是坏载荷，
        // 当场读失败比按一个猜出来的缺省继续跑更安全（Core 只认事件，不认宿主代码）。
        for missing in ["visible_reply_allowed", "continuation_to_agent"] {
            let mut partial = serde_json::to_value(&event).expect("event should serialize");
            partial["kind"]["payload"]
                .as_object_mut()
                .expect("message payload")
                .remove(missing);
            assert!(
                serde_json::from_value::<WorldEvent>(partial).is_err(),
                "缺 {missing} 的信件必须读不出来"
            );
        }

        let oversized = match event.kind().clone() {
            WorldEventKind::MessageReceived(mut message) => {
                message.content = MessageContent::text("x".repeat(32 * 1_024 + 1));
                WorldEvent::message_received(EventPriority::Normal, message)
            }
            _ => unreachable!("fixture is a received message"),
        };
        assert_eq!(
            oversized.validate(8),
            Err(EventValidationError::PayloadTooLarge {
                field: "message_content",
                length: 32 * 1_024 + 1,
                maximum: 32 * 1_024,
            })
        );
    }

    #[test]
    fn actor_provenance_is_not_accepted_from_wire_input() {
        let actor = PersonId::new();
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation {
                conversation_id: ConversationId::new(),
            },
            EventPriority::High,
            WorldEventKind::ToolCompleted(ToolCompletedEvent {
                operation: "weather.current".to_owned(),
                output: "晴".to_owned(),
                requires_follow_up: true,
            }),
        )
        .with_actor(actor);
        let encoded = serde_json::to_value(&event).expect("event should serialize");
        let actor_wire = actor.to_string();
        assert_eq!(
            encoded.get("actor").and_then(serde_json::Value::as_str),
            Some(actor_wire.as_str())
        );
        let decoded: WorldEvent =
            serde_json::from_value(encoded).expect("event should deserialize");
        assert_eq!(decoded.actor(), None);
    }

    #[test]
    fn tool_notification_policy_is_trusted_and_propagates_to_children() {
        let root = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::High,
            WorldEventKind::HostStarted,
        )
        .with_tool_notification_policy(ToolNotificationPolicy::EachAndFinal);
        let child = WorldEvent::derived_from(
            &root,
            Utc::now(),
            EventScope::Global,
            EventPriority::High,
            WorldEventKind::IdleTick,
            8,
        )
        .expect("derived event should be valid");
        assert_eq!(
            child.tool_notification_policy(),
            Some(ToolNotificationPolicy::EachAndFinal)
        );

        let encoded = serde_json::to_value(child).expect("event should serialize");
        assert_eq!(
            encoded
                .get("tool_notification_policy")
                .and_then(serde_json::Value::as_str),
            Some("each_and_final")
        );
        let decoded: WorldEvent =
            serde_json::from_value(encoded).expect("event should deserialize");
        assert_eq!(decoded.tool_notification_policy(), None);
    }

    #[test]
    fn sent_message_content_is_bounded_and_backward_compatible() {
        let timestamp = Utc::now();
        let conversation_id = ConversationId::new();
        let event = WorldEvent::new(
            timestamp,
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::MessageSent(MessageSentEvent {
                message_id: MessageId::new(),
                conversation_id,
                timestamp,
                content: Some(MessageContent::text("已经发出的回复")),
            }),
        );
        assert_eq!(event.validate(8), Ok(()));

        let mut older = serde_json::to_value(&event).expect("sent event should serialize");
        older["kind"]["payload"]
            .as_object_mut()
            .expect("sent message payload")
            .remove("content");
        let older: WorldEvent =
            serde_json::from_value(older).expect("older sent event should deserialize");
        assert!(matches!(
            older.kind(),
            WorldEventKind::MessageSent(message) if message.content.is_none()
        ));

        let oversized = WorldEvent::new(
            timestamp,
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::MessageSent(MessageSentEvent {
                message_id: MessageId::new(),
                conversation_id,
                timestamp,
                content: Some(MessageContent::text("x".repeat(32 * 1_024 + 1))),
            }),
        );
        assert_eq!(
            oversized.validate(8),
            Err(EventValidationError::PayloadTooLarge {
                field: "message_content",
                length: 32 * 1_024 + 1,
                maximum: 32 * 1_024,
            })
        );
    }

    #[test]
    fn structured_message_content_preserves_text_compatibility() {
        let image = Attachment::new(AttachmentKind::Image, "asset:sha256:abc")
            .expect("opaque reference")
            .with_media_type(Some("image/png".to_owned()))
            .expect("media type")
            .with_file_name(Some("photo.png".to_owned()))
            .expect("file name");
        let content = MessageContent::text("")
            .with_attachments(vec![image.clone()])
            .expect("attachment-only content is valid");

        assert_eq!(content.as_text(), "");
        assert_eq!(content.attachments(), &[image]);
        assert!(!content.is_empty());

        let legacy: MessageContent =
            serde_json::from_str(r#"{"text":"legacy"}"#).expect("legacy text-only JSON");
        assert_eq!(legacy.as_text(), "legacy");
        assert!(legacy.attachments().is_empty());
        assert_eq!(
            serde_json::to_value(MessageContent::text("legacy")).expect("serialize content"),
            serde_json::json!({"text": "legacy"})
        );
    }

    #[test]
    fn voice_content_is_an_optional_delivery_hint() {
        // Typed content stays byte-identical to the pre-hint payload.
        assert_eq!(
            serde_json::to_value(MessageContent::text("你好")).expect("serialize content"),
            serde_json::json!({"text": "你好"})
        );

        let spoken = MessageContent::text("你好")
            .with_form(voice_form())
            .expect("form");
        assert_eq!(spoken.as_text(), "你好");
        assert_eq!(spoken.form().map(HostForm::name), Some("test.voice"));
        assert_eq!(
            serde_json::to_value(&spoken).expect("serialize content"),
            serde_json::json!({
                "text": "你好",
                "form": {
                    "name": "test.voice",
                    "speech_compatible": true,
                    "stands_alone": false,
                    "history_label": "语音",
                    "history_includes_detail": false,
                },
            })
        );
        let round_tripped: MessageContent =
            serde_json::from_value(serde_json::to_value(&spoken).expect("serialize content"))
                .expect("deserialize spoken content");
        assert_eq!(round_tripped, spoken);

        let sung = MessageContent::text("一闪一闪亮晶晶")
            .with_form(sing_form("xiaoxingxing"))
            .expect("form");
        assert_eq!(sung.form().map(HostForm::name), Some("test.sing"));
        assert_eq!(sung.form().and_then(HostForm::detail), Some("xiaoxingxing"));
        assert_eq!(
            serde_json::to_value(&sung).expect("serialize content"),
            serde_json::json!({
                "text": "一闪一闪亮晶晶",
                "form": {
                    "name": "test.sing",
                    "detail": "xiaoxingxing",
                    "speech_compatible": false,
                    "stands_alone": false,
                    "history_label": "唱歌",
                    "history_includes_detail": false,
                },
            })
        );
        let round_tripped: MessageContent =
            serde_json::from_value(serde_json::to_value(&sung).expect("serialize content"))
                .expect("deserialize sung content");
        assert_eq!(round_tripped, sung);

        // 没有形态的载荷既不带形态也能读回来。
        let legacy: MessageContent =
            serde_json::from_str(r#"{"text":"legacy"}"#).expect("content without a form");
        assert_eq!(legacy.form(), None);
        assert_eq!(
            MessageContent::default(),
            MessageContent::text(""),
            "the default stays typed content"
        );
    }

    #[test]
    fn attachment_and_message_deserialization_enforce_bounds() {
        let attachment =
            Attachment::new(AttachmentKind::File, "asset:document").expect("attachment");
        assert_eq!(
            MessageContent::text("body")
                .with_attachments(vec![attachment; MAX_MESSAGE_ATTACHMENTS + 1])
                .expect_err("attachment count is bounded"),
            MessageValidationError::TooManyAttachments {
                length: MAX_MESSAGE_ATTACHMENTS + 1,
                maximum: MAX_MESSAGE_ATTACHMENTS,
            }
        );
        assert!(
            serde_json::from_str::<Attachment>(
                r#"{"kind":"image","reference":"","media_type":null,"file_name":null}"#,
            )
            .is_err()
        );

        let message = Message::new(
            MessageId::new(),
            ConversationId::new(),
            PersonId::new(),
            MessageContent::text("hello"),
            Utc::now(),
        )
        .expect("valid message")
        .with_reply_to(Some(MessageId::new()));
        let encoded = serde_json::to_string(&message).expect("serialize message");
        assert_eq!(
            serde_json::from_str::<Message>(&encoded).expect("deserialize message"),
            message
        );
    }

    /// 台账 §7 第六步 / §5.2：`EventType` 的**线上取值一个没动**。
    ///
    /// 这些字符串已经在 `yunxi_expectations.expected_event` 里（而且那一列的
    /// `expires_at` 可为 NULL，老行可以长期存活），所以改名不是一次代码改动，
    /// 是一次数据库迁移。逐条钉住它们，就是为了让"顺手改个名"在这里变红。
    #[test]
    fn existing_event_type_wire_names_are_unchanged() {
        for (event_type, wire) in [
            (EventType::MessageReceived, "message_received"),
            (EventType::MessageSent, "message_sent"),
            (
                EventType::MessageCollisionDetected,
                "message_collision_detected",
            ),
            (
                EventType::InteractionCuesObserved,
                "interaction_cues_observed",
            ),
            (EventType::ToolCompleted, "tool_completed"),
            (EventType::ToolFailed, "tool_failed"),
            (EventType::ReminderDue, "reminder_due"),
            (EventType::GoalUpdated, "goal_updated"),
            (EventType::GoalCompleted, "goal_completed"),
            (EventType::ProspectiveMemoryDue, "prospective_memory_due"),
            (
                EventType::AutonomousConversationTick,
                "autonomous_conversation_tick",
            ),
            (EventType::ActionSucceeded, "action_succeeded"),
            (EventType::ActionFailed, "action_failed"),
            (EventType::ActionRejected, "action_rejected"),
            (EventType::IdleTick, "idle_tick"),
            (EventType::MaintenanceTick, "maintenance_tick"),
            (EventType::HostStarted, "host_started"),
            (EventType::HostStopping, "host_stopping"),
        ] {
            assert_eq!(
                serde_json::to_value(event_type).expect("serialize"),
                serde_json::json!(wire),
                "{event_type:?} 的线上取值变了"
            );
            assert_eq!(
                serde_json::from_value::<EventType>(serde_json::json!(wire)).expect("read back"),
                event_type
            );
        }
        // 第六步新增的那一个是**新**取值，不是改名。
        assert_eq!(
            serde_json::to_value(EventType::HostDeclared).expect("serialize"),
            serde_json::json!("host_declared")
        );
    }

    /// 宿主声明的种类自带说明，而且有界。
    #[test]
    fn host_declared_events_are_self_describing_and_bounded() {
        let event = HostDeclaredEvent::new(
            "build.failed",
            crate::AttentionDisposition::Attend,
            "CI 上第 3 个任务挂了",
        )
        .expect("valid host event");
        assert_eq!(event.kind(), "build.failed");
        assert_eq!(event.attention(), crate::AttentionDisposition::Attend);
        assert_eq!(event.summary(), "CI 上第 3 个任务挂了");
        assert_eq!(
            WorldEventKind::HostDeclared(event.clone()).event_type(),
            EventType::HostDeclared
        );

        let encoded = serde_json::to_string(&WorldEventKind::HostDeclared(event.clone()))
            .expect("serialize host event");
        assert_eq!(
            serde_json::from_str::<WorldEventKind>(&encoded).expect("read back"),
            WorldEventKind::HostDeclared(event)
        );

        // 名字就是它的键：空、纯空白、含 NUL 都进不了日志与期望模式。
        for bad in ["", "   ", "has\0nul"] {
            assert_eq!(
                HostDeclaredEvent::new(bad, crate::AttentionDisposition::Ignore, "x")
                    .expect_err("bad kind must be refused"),
                EventValidationError::InvalidHostEventKind
            );
        }
        // 摘要也有界（它会进这一轮的提示词）。
        assert!(matches!(
            HostDeclaredEvent::new(
                "build.failed",
                crate::AttentionDisposition::Ignore,
                "x".repeat(MAX_HOST_EVENT_SUMMARY_BYTES + 1),
            ),
            Err(EventValidationError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            HostDeclaredEvent::new(
                "k".repeat(MAX_HOST_EVENT_KIND_BYTES + 1),
                crate::AttentionDisposition::Ignore,
                "x",
            ),
            Err(EventValidationError::PayloadTooLarge { .. })
        ));
    }
}
