use crate::identity::{
    ConversationId, ConversationKind, EventId, GoalId, MessageId, OpenLoopId, PersonId,
};
use crate::intent::ToolNotificationPolicy;
use crate::planner::{InteractionCueValidationError, InteractionCues};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

pub const MAX_MESSAGE_CONTENT_BYTES: usize = 32 * 1_024;
pub const MAX_MESSAGE_CONTENT_CHARS: usize = 8_192;
pub const MAX_MESSAGE_ATTACHMENTS: usize = 16;
/// 表情包标签是素材库的键，不是路径也不是 URL；这个上限只用来挡住模型胡写。
pub const MAX_STICKER_LABEL_CHARS: usize = 64;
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

/// Keeps the optional delivery hint out of serialized content when unset, so
/// payloads written before the hint existed round-trip unchanged.
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MessageContent {
    text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<Attachment>,
    /// Delivery hint: this content should be spoken rather than typed.
    ///
    /// The core owns *what* is said, the host owns *how* it reaches the
    /// platform. A host without a voice channel simply ignores the hint and
    /// sends `text`, so the flag stays optional and backwards compatible.
    #[serde(default, skip_serializing_if = "is_false")]
    voice: bool,
    /// Delivery hint: sing `text` to the named melody template.
    ///
    /// Only set when the host has a singing channel *and* advertised the
    /// template; a host without one ignores the hint and speaks or types the
    /// text instead. Singing implies spoken delivery, so `voice` stays false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sing: Option<String>,
    /// Delivery hint: attach a sticker from the host's own asset library,
    /// identified by its label (e.g. `无语又想笑`).
    ///
    /// The core owns *what* to express, the host owns *which* file that label
    /// maps to and how the platform carries it. A host without a sticker
    /// library ignores the hint and sends `text` alone, so the field stays
    /// optional and backwards compatible. The label is a reference, never a
    /// path or a URL: the library is host-owned and never accepts model-chosen
    /// files. `text` may be empty — a sticker on its own is a complete reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sticker: Option<String>,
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
            voice: false,
            sing: None,
            sticker: None,
        }
    }

    /// Same as [`Self::text`], but asks the host to speak it instead of typing
    /// it. Hosts without a voice channel fall back to sending the text.
    #[must_use]
    pub fn voice(value: impl Into<String>) -> Self {
        Self {
            text: value.into(),
            attachments: Vec::new(),
            voice: true,
            sing: None,
            sticker: None,
        }
    }

    /// Same as [`Self::text`], but asks the host to *sing* it to a melody
    /// template it advertised. Hosts without a singing channel fall back to
    /// speaking or typing the text.
    #[must_use]
    pub fn sing(value: impl Into<String>, template: impl Into<String>) -> Self {
        Self {
            text: value.into(),
            attachments: Vec::new(),
            voice: false,
            sing: Some(template.into()),
            sticker: None,
        }
    }

    /// Same as [`Self::text`], but asks the host to attach the sticker it
    /// keeps under `label`. Hosts without a sticker library fall back to
    /// sending the text alone; `value` may be empty for a sticker-only reply.
    #[must_use]
    pub fn sticker(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            text: value.into(),
            attachments: Vec::new(),
            voice: false,
            sing: None,
            sticker: Some(label.into()),
        }
    }

    /// The melody template this content should be sung to, when singing.
    #[must_use]
    pub fn sing_template(&self) -> Option<&str> {
        self.sing.as_deref()
    }

    /// The host-side sticker label this content asks for, when it asks for one.
    #[must_use]
    pub fn sticker_label(&self) -> Option<&str> {
        self.sticker.as_deref()
    }

    #[must_use]
    pub fn is_sing(&self) -> bool {
        self.sing.is_some()
    }

    #[must_use]
    pub fn as_text(&self) -> &str {
        &self.text
    }

    /// Whether this content should be delivered as speech when the host can.
    #[must_use]
    pub fn is_voice(&self) -> bool {
        self.voice
    }

    /// 这条内容在**短期上下文与长期记忆**里怎么描述：语音与唱歌带上表达方式前缀，
    /// 其余只写正文。
    ///
    /// 为什么不能只用 [`Self::as_text`]：那会把"怎么说的"抹掉，于是历史里她唱的
    /// 那首歌看起来像她打了一段歌词。线上 2026-09-14 19:38 就是这么翻车的——她按
    /// 要求唱了一段（QQ 语音），两分钟后有人回她"这是什么歌"，她答"歌我没听到呀，
    /// 你发的是文字"。带前缀之后，短期上下文、群/私聊历史与长期记忆都看得出"这条
    /// 是唱出来的/说出来的"。前缀只进历史与记忆，不参与投递。
    #[must_use]
    pub fn history_text(&self) -> String {
        let text = self.as_text();
        if self.is_sing() {
            return format!("[唱歌] {text}");
        }
        if self.voice {
            return format!("[语音] {text}");
        }
        if let Some(label) = &self.sticker {
            // 只带表情包、没有正文的回合最容易被记成"她什么都没说"：这里必须留下
            // 痕迹，否则下一轮她会以为上一个回合是空的。
            let marker = format!("[表情包] {label}");
            return if text.trim().is_empty() {
                marker
            } else {
                format!("{marker} {text}")
            };
        }
        text.to_owned()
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

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty() && self.sticker.is_none()
    }

    pub fn validate(&self) -> Result<(), MessageValidationError> {
        if let Some(label) = &self.sticker {
            validate_sticker_label(label)?;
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
            voice: bool,
            #[serde(default)]
            sing: Option<String>,
            #[serde(default)]
            sticker: Option<String>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let mut content = MessageContent::text(wire.text)
            .with_attachments(wire.attachments)
            .map_err(serde::de::Error::custom)?;
        content.voice = wire.voice;
        content.sing = wire.sing;
        content.sticker = wire.sticker;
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
    #[error("sticker label is invalid: {reason}")]
    InvalidStickerLabel { reason: &'static str },
}

/// 标签必须是宿主素材库里真实存在的键的形状：非空、单行、有界。
///
/// 这里不做"标签是否真的存在"的判断——那是宿主的素材库说了算；core 只保证不会把
/// 一个畸形字符串（换行、控制字符、超长文本）当成投递提示传下去。
fn validate_sticker_label(label: &str) -> Result<(), MessageValidationError> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return Err(MessageValidationError::InvalidStickerLabel { reason: "empty" });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(MessageValidationError::InvalidStickerLabel {
            reason: "control_character",
        });
    }
    let chars = trimmed.chars().count();
    if chars > MAX_STICKER_LABEL_CHARS {
        return Err(MessageValidationError::InvalidStickerLabel { reason: "too_long" });
    }
    Ok(())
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
    /// 老载荷没有这个字段，按 false 反序列化。
    #[serde(default)]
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
    #[serde(default = "default_visible_reply_allowed")]
    pub visible_reply_allowed: bool,
}

const fn default_visible_reply_allowed() -> bool {
    true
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
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub requires_follow_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFailedEvent {
    pub operation: String,
    pub error_category: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AutonomousConversationTickEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<ConversationKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<PersonId>,
    /// Host-side claim token. Older hosts may omit it; current schedulers use
    /// it to ensure a stale tick cannot finish a newer claim for the same
    /// conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_token: Option<u64>,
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

/// 一通 QQ 语音电话结束了。
///
/// 为什么这件事必须成为 Core 的事件、而不是只留在宿主日志里：它是**她自己做过的事**，
/// 而她之后要能拿它推理——"半小时前刚打给他、没接，先别再打""昨天电话里答应了他"。
/// 没有事件，这些推理在认知层无从发生，通话就只是一段谁也不记得的插曲。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallEndedEvent {
    /// 通话对端。
    pub peer: PersonId,
    /// 这通是不是**我们**拨出去的。
    ///
    /// 区分它是因为两者的收尾不同：外呼没人接，她该考虑改发一条消息；别人打来的
    /// 电话结束了，记下来就够了。
    pub initiated_by_self: bool,
    pub outcome: CallOutcome,
    /// 通话时长（秒）。没接通就是 0。
    pub duration_secs: u64,
}

/// 一通电话是怎么结束的。
///
/// 只分三种是有意的：桥对**外呼**一律回 `ended`，它自己也分不出"对方拒接"和
/// "接通后很快挂断"（见 `docs/qq-call.md`）。编一个更细的枚举会把猜测说成事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallOutcome {
    /// 真的通了话。
    Completed,
    /// 没接通：外呼没等到回执，或来电漏接。
    Unanswered,
    /// 通话名单外，根本没进入对话。
    Refused,
}

impl CallOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Unanswered => "unanswered",
            Self::Refused => "refused",
        }
    }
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
/// declaration plus one event. Compare `CallEnded`, which cost 6–8 Core edits
/// (`WorldEventKind` variant + `EventType` variant + `event_type()` mapping +
/// attention tier + `baseline_disposition` + prompt branch + persisted value).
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
    CallEnded(CallEndedEvent),
    /// 宿主声明的种类（台账 §1.3）。Core 不认识它，只按声明的属性对待它。
    HostDeclared(HostDeclaredEvent),
    IdleTick,
    MaintenanceTick,
    HostStarted,
    HostStopping,
}

impl WorldEventKind {
    #[must_use]
    pub const fn event_type(&self) -> EventType {
        match self {
            Self::MessageReceived(_) => EventType::MessageReceived,
            Self::MessageSent(_) => EventType::MessageSent,
            Self::MessageCollisionDetected(_) => EventType::MessageCollisionDetected,
            Self::InteractionCuesObserved(_) => EventType::InteractionCuesObserved,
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
            Self::CallEnded(_) => EventType::CallEnded,
            Self::HostDeclared(_) => EventType::HostDeclared,
            Self::IdleTick => EventType::IdleTick,
            Self::MaintenanceTick => EventType::MaintenanceTick,
            Self::HostStarted => EventType::HostStarted,
            Self::HostStopping => EventType::HostStopping,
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
    /// 一通语音电话结束（来电或外呼）。
    CallEnded,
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
    /// Trusted request-level preference for how tool result follow-ups should
    /// be delivered. It follows the causal chain but cannot be set by wire
    /// input.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    tool_notification_policy: Option<ToolNotificationPolicy>,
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
            requested_message_count: None,
            tool_notification_policy: None,
        }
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
            requested_message_count: parent.requested_message_count,
            tool_notification_policy: parent.tool_notification_policy(),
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
    /// The upper bound is the host's per-turn deliverable batch
    /// (`MAX_PENDING_OUTGOING_PER_SCOPE` in `plugins/model/src/model/interrupt.rs`
    /// and `MAX_DELIVERABLE_BUBBLES_PER_TURN` in its `core_model.rs`). It was 8
    /// until an explicit "连续给我发10条消息" was silently dropped here, which
    /// made the model fall back to writing its own numbered list and get cut off
    /// mid-list. Keep the three values in sync.
    #[must_use]
    pub fn with_requested_message_count(mut self, count: Option<usize>) -> Self {
        self.requested_message_count = count
            .and_then(|count| u8::try_from(count).ok())
            .filter(|count| (2..=16).contains(count));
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
        if matches!(self.kind, WorldEventKind::AutonomousConversationTick(_))
            && !matches!(self.scope, EventScope::Conversation { .. })
        {
            return Err(EventValidationError::ScopeMismatch);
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
    #[error("event timestamp does not match its message payload")]
    TimestampMismatch,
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
    #[test]
    fn history_text_keeps_how_it_was_said() {
        assert_eq!(
            MessageContent::text("我在的呀。").history_text(),
            "我在的呀。"
        );
        assert_eq!(
            MessageContent::voice("我在的呀。").history_text(),
            "[语音] 我在的呀。"
        );
        assert_eq!(
            MessageContent::sing("今天的风轻轻吹过", "xiaoxingxing").history_text(),
            "[唱歌] 今天的风轻轻吹过"
        );
        // 三种表达方式的正文本身不受影响（投递仍然用它）。
        assert_eq!(MessageContent::sing("词", "t").as_text(), "词");
        assert!(MessageContent::voice("词").is_voice());
        assert!(MessageContent::sing("词", "t").is_sing());
    }

    /// 表情包同样是"怎么说的"：只发一张表情、没有正文时，历史里绝不能是一片空白。
    #[test]
    fn history_text_keeps_a_sticker_only_reply_visible() {
        assert_eq!(
            MessageContent::sticker("", "无语又想笑").history_text(),
            "[表情包] 无语又想笑"
        );
        assert_eq!(
            MessageContent::sticker("我也是", "无语又想笑").history_text(),
            "[表情包] 无语又想笑 我也是"
        );
        assert_eq!(
            MessageContent::sticker("", "无语又想笑").sticker_label(),
            Some("无语又想笑")
        );
        assert_eq!(MessageContent::text("没有表情").sticker_label(), None);
    }

    /// 只带表情包的内容不是空内容，否则宿主会把它当成"没有可见回复"整轮丢掉。
    #[test]
    fn sticker_only_content_is_not_empty() {
        assert!(MessageContent::text("   ").is_empty());
        assert!(!MessageContent::sticker("   ", "开心").is_empty());
    }

    #[test]
    fn sticker_labels_are_bounded_and_single_line() {
        assert!(MessageContent::sticker("", "开心").validate().is_ok());
        assert!(MessageContent::sticker("", "   ").validate().is_err());
        assert!(
            MessageContent::sticker("", "开心\n第二行")
                .validate()
                .is_err()
        );
        let too_long = "开".repeat(super::MAX_STICKER_LABEL_CHARS + 1);
        assert!(MessageContent::sticker("", too_long).validate().is_err());
    }

    /// 旧版宿主写下的、没有 sticker 字段的载荷必须照旧读得进来。
    #[test]
    fn sticker_hint_round_trips_and_stays_optional() {
        let with_sticker = MessageContent::sticker("在的", "开心");
        let encoded = serde_json::to_value(&with_sticker).expect("应能序列化");
        assert_eq!(encoded["sticker"], serde_json::json!("开心"));
        let decoded: MessageContent = serde_json::from_value(encoded).expect("应能反序列化");
        assert_eq!(decoded, with_sticker);

        let plain = MessageContent::text("只有正文");
        let encoded = serde_json::to_value(&plain).expect("应能序列化");
        assert!(encoded.get("sticker").is_none());
        let decoded: MessageContent =
            serde_json::from_value(serde_json::json!({"text": "只有正文"}))
                .expect("旧载荷应能反序列化");
        assert_eq!(decoded, plain);
    }

    use super::{
        Attachment, AttachmentKind, AutonomousConversationTickEvent, EventPriority, EventScope,
        EventType, EventValidationError, GoalCompletedEvent, GoalUpdatedEvent, HostDeclaredEvent,
        InteractionCuesObservedEvent, MAX_HOST_EVENT_KIND_BYTES, MAX_HOST_EVENT_SUMMARY_BYTES,
        MAX_MESSAGE_ATTACHMENTS, MAX_TOOL_ERROR_DETAIL_CHARS, MAX_TOOL_RESULT_BYTES, Message,
        MessageContent, MessageReceivedEvent, MessageSentEvent, MessageValidationError,
        ToolCompletedEvent, ToolFailedEvent, TraceError, WorldEvent, WorldEventKind,
    };
    use crate::{
        ConversationId, ConversationKind, EventId, GoalId, InteractionCues, MessageId, PersonId,
        ToolNotificationPolicy,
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

    #[test]
    fn legacy_tool_events_default_to_observation_only() {
        let completed: ToolCompletedEvent = serde_json::from_value(serde_json::json!({
            "operation": "weather.current"
        }))
        .expect("legacy completed event");
        let failed: ToolFailedEvent = serde_json::from_value(serde_json::json!({
            "operation": "weather.current",
            "error_category": "timeout"
        }))
        .expect("legacy failed event");

        assert!(completed.output.is_empty());
        assert!(!completed.requires_follow_up);
        assert!(failed.detail.is_empty());
        assert!(!failed.requires_follow_up);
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
    fn autonomous_conversation_ticks_require_conversation_scope() {
        let valid = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation {
                conversation_id: ConversationId::new(),
            },
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(AutonomousConversationTickEvent::default()),
        );
        assert_eq!(valid.validate(8), Ok(()));

        let invalid = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(AutonomousConversationTickEvent::default()),
        );
        assert_eq!(
            invalid.validate(8),
            Err(EventValidationError::ScopeMismatch)
        );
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

        let mut legacy = serde_json::to_value(&event).expect("event should serialize");
        legacy["kind"]["payload"]
            .as_object_mut()
            .expect("message payload")
            .remove("visible_reply_allowed");
        let legacy: WorldEvent =
            serde_json::from_value(legacy).expect("older message event should deserialize");
        assert!(matches!(
            legacy.kind(),
            WorldEventKind::MessageReceived(message) if message.visible_reply_allowed
        ));

        // 接续标记同样是可选字段：老载荷里没有它，必须按"不是接续"读，
        // 否则宿主升级前后的语义会分叉（Core 只认事件，不认宿主代码）。
        let mut continuations = serde_json::to_value(&event).expect("event should serialize");
        continuations["kind"]["payload"]
            .as_object_mut()
            .expect("message payload")
            .remove("continuation_to_agent");
        let continuations: WorldEvent =
            serde_json::from_value(continuations).expect("older message event should deserialize");
        assert!(matches!(
            continuations.kind(),
            WorldEventKind::MessageReceived(message) if !message.continuation_to_agent
        ));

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

        let spoken = MessageContent::voice("你好");
        assert!(spoken.is_voice());
        assert_eq!(spoken.as_text(), "你好");
        assert_eq!(
            serde_json::to_value(&spoken).expect("serialize content"),
            serde_json::json!({"text": "你好", "voice": true})
        );
        assert_eq!(
            serde_json::from_value::<MessageContent>(
                serde_json::json!({"text": "你好", "voice": true})
            )
            .expect("deserialize spoken content"),
            spoken
        );

        let sung = MessageContent::sing("一闪一闪亮晶晶", "xiaoxingxing");
        assert!(sung.is_sing() && !sung.is_voice());
        assert_eq!(sung.sing_template(), Some("xiaoxingxing"));
        assert_eq!(
            serde_json::to_value(&sung).expect("serialize content"),
            serde_json::json!({"text": "一闪一闪亮晶晶", "sing": "xiaoxingxing"})
        );
        assert_eq!(
            serde_json::from_value::<MessageContent>(
                serde_json::json!({"text": "一闪一闪亮晶晶", "sing": "xiaoxingxing"})
            )
            .expect("deserialize sung content"),
            sung
        );

        // A host that predates the hint neither sends nor requires it.
        let legacy: MessageContent =
            serde_json::from_str(r#"{"text":"legacy"}"#).expect("legacy content without the hint");
        assert!(!legacy.is_voice());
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
            (EventType::CallEnded, "call_ended"),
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
