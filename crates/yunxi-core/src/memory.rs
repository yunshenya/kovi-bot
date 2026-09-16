//! Platform-neutral long-term memory records and persistence port.

use crate::identity::{ConversationId, MemoryId, PersonId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

pub const MAX_MEMORY_CONTENT_BYTES: usize = 8 * 1_024;
pub const MAX_MEMORY_CONTENT_CHARS: usize = 4_096;
pub const MAX_MEMORY_QUERY_BYTES: usize = 512;
pub const MAX_MEMORY_TAGS: usize = 16;
/// 重要度达到这一档的记忆**不会被保留期清理**（保留期只删低于它的）。
///
/// 它是一条**持久化策略**而不是某个 store 的实现细节：宿主写"永远不该忘"的东西时要照着它
/// 取值，store 清理时要照它比较。放在 Core 里，两边才是同一个数。
pub const MEMORY_PROTECTED_IMPORTANCE: u8 = 70;
/// 一轮最多带多少条"关于这个人"的常驻档案（见 [`MemoryQuery::profile`]）。
///
/// 档案块**不参与相似度排名**，所以它的成本是恒定的：每轮都在提示词里。上限就是它的价钱。
pub const MAX_PERSON_PROFILE_FACTS: usize = 12;
pub const MAX_MEMORY_TAG_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Person(PersonId),
    Conversation(ConversationId),
    Global,
}

impl MemoryScope {
    #[must_use]
    pub const fn person_id(self) -> Option<PersonId> {
        match self {
            Self::Person(id) => Some(id),
            Self::Conversation(_) | Self::Global => None,
        }
    }

    #[must_use]
    pub const fn conversation_id(self) -> Option<ConversationId> {
        match self {
            Self::Conversation(id) => Some(id),
            Self::Person(_) | Self::Global => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Conversation,
    Profile,
    Event,
    Preference,
    Emotion,
    Fact,
}

impl MemoryKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Profile => "profile",
            Self::Event => "event",
            Self::Preference => "preference",
            Self::Emotion => "emotion",
            Self::Fact => "fact",
        }
    }
}

impl fmt::Display for MemoryKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for MemoryKind {
    type Err = MemoryValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "conversation" => Ok(Self::Conversation),
            "profile" => Ok(Self::Profile),
            "event" => Ok(Self::Event),
            "preference" => Ok(Self::Preference),
            "emotion" => Ok(Self::Emotion),
            "fact" => Ok(Self::Fact),
            _ => Err(Self::Err::UnknownKind {
                value: value.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MemoryValidationError {
    #[error("memory content must not be empty")]
    EmptyContent,
    #[error("memory content is {length} bytes, above maximum {maximum}")]
    ContentTooLong { length: usize, maximum: usize },
    #[error("memory content is {length} characters, above maximum {maximum}")]
    ContentTooManyCharacters { length: usize, maximum: usize },
    #[error("memory content must not contain NUL")]
    ContentContainsNul,
    #[error("memory importance must be between 0 and 100")]
    ImportanceOutOfRange,
    #[error("memory query is {length} bytes, above maximum {maximum}")]
    QueryTooLong { length: usize, maximum: usize },
    #[error("memory query must not contain NUL")]
    QueryContainsNul,
    #[error("memory tag is empty")]
    EmptyTag,
    #[error("memory tag is {length} bytes, above maximum {maximum}")]
    TagTooLong { length: usize, maximum: usize },
    #[error("memory tag must not contain NUL")]
    TagContainsNul,
    #[error("memory has too many tags")]
    TooManyTags,
    #[error("unknown memory kind `{value}`")]
    UnknownKind { value: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryDraft {
    scope: MemoryScope,
    kind: MemoryKind,
    content: String,
    importance: u8,
    tags: Vec<String>,
    occurred_at: DateTime<Utc>,
}

impl MemoryDraft {
    pub fn new(
        scope: MemoryScope,
        kind: MemoryKind,
        content: impl Into<String>,
        occurred_at: DateTime<Utc>,
    ) -> Result<Self, MemoryValidationError> {
        Ok(Self {
            scope,
            kind,
            content: validate_content(content.into())?,
            importance: 50,
            tags: Vec::new(),
            occurred_at,
        })
    }

    #[must_use]
    pub const fn scope(&self) -> MemoryScope {
        self.scope
    }

    #[must_use]
    pub const fn kind(&self) -> MemoryKind {
        self.kind
    }

    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    #[must_use]
    pub const fn importance(&self) -> u8 {
        self.importance
    }

    #[must_use]
    pub fn tags(&self) -> &[String] {
        &self.tags
    }

    #[must_use]
    pub const fn occurred_at(&self) -> DateTime<Utc> {
        self.occurred_at
    }

    pub fn with_importance(mut self, importance: u8) -> Result<Self, MemoryValidationError> {
        if importance > 100 {
            return Err(MemoryValidationError::ImportanceOutOfRange);
        }
        self.importance = importance;
        Ok(self)
    }

    pub fn with_tags<I, S>(mut self, tags: I) -> Result<Self, MemoryValidationError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = validate_tags(tags)?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), MemoryValidationError> {
        validate_content(self.content.clone())?;
        if self.importance > 100 {
            return Err(MemoryValidationError::ImportanceOutOfRange);
        }
        let _ = validate_tags(self.tags.clone())?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Memory {
    id: MemoryId,
    scope: MemoryScope,
    kind: MemoryKind,
    content: String,
    importance: u8,
    tags: Vec<String>,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
}

impl Memory {
    pub fn from_draft(
        id: MemoryId,
        draft: &MemoryDraft,
        created_at: DateTime<Utc>,
    ) -> Result<Self, MemoryValidationError> {
        draft.validate()?;
        Ok(Self {
            id,
            scope: draft.scope,
            kind: draft.kind,
            content: draft.content.clone(),
            importance: draft.importance,
            tags: draft.tags.clone(),
            occurred_at: draft.occurred_at,
            created_at,
        })
    }

    #[must_use]
    pub const fn id(&self) -> MemoryId {
        self.id
    }

    #[must_use]
    pub const fn scope(&self) -> MemoryScope {
        self.scope
    }

    #[must_use]
    pub const fn kind(&self) -> MemoryKind {
        self.kind
    }

    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    #[must_use]
    pub const fn importance(&self) -> u8 {
        self.importance
    }

    #[must_use]
    pub fn tags(&self) -> &[String] {
        &self.tags
    }

    #[must_use]
    pub const fn occurred_at(&self) -> DateTime<Utc> {
        self.occurred_at
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }
}

impl<'de> Deserialize<'de> for Memory {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            id: MemoryId,
            scope: MemoryScope,
            kind: MemoryKind,
            content: String,
            importance: u8,
            tags: Vec<String>,
            occurred_at: DateTime<Utc>,
            created_at: DateTime<Utc>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let draft = MemoryDraft::new(wire.scope, wire.kind, wire.content, wire.occurred_at)
            .map_err(serde::de::Error::custom)?
            .with_importance(wire.importance)
            .and_then(|draft| draft.with_tags(wire.tags))
            .map_err(serde::de::Error::custom)?;
        Self::from_draft(wire.id, &draft, wire.created_at).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryQuery {
    scope: MemoryScope,
    text: String,
    min_importance: Option<u8>,
    /// 只取这些类别；空 = 不限。
    kinds: Vec<MemoryKind>,
    limit: usize,
}

impl MemoryQuery {
    pub fn new(
        scope: MemoryScope,
        text: impl Into<String>,
        limit: usize,
    ) -> Result<Self, MemoryValidationError> {
        let text = validate_query(text.into())?;
        Ok(Self {
            scope,
            text,
            min_importance: None,
            kinds: Vec::new(),
            limit: limit.clamp(1, 32),
        })
    }

    /// **这个人的常驻档案**：按类别直接取，**不按文本相似度找**。
    ///
    /// 为什么需要另一条路：普通回忆是"拿当前这句话去找"（词面命中，或语义相似度过阈值），
    /// 再加一路"候选不足时用**最近的**记忆补满"（`backfill_recall_pool`，为的是背景管够）。
    /// 于是一条稳定事实——"他让我叫他小明"、"别在群里提他工作"——只在**它还新**的时候
    /// 靠补满侥幸在场；对话一继续、它滑出最近窗口，就再也进不了上下文（低于保护阈值的
    /// 还会被保留期清掉）。档案要的是"一直在场"，不是"搜得到"，所以它走独立的一取一注：
    /// 类别是 [`MemoryKind::Profile`]，不看文本也不看新旧，每轮无条件进上下文。
    ///
    /// 上限由 [`MAX_PERSON_PROFILE_FACTS`] 决定成本，而不是由检索的候选窗口决定。
    pub fn profile(scope: MemoryScope, limit: usize) -> Self {
        Self {
            scope,
            text: String::new(),
            min_importance: None,
            kinds: vec![MemoryKind::Profile],
            limit: limit.clamp(1, MAX_PERSON_PROFILE_FACTS),
        }
    }

    /// 用任意文本构造查询：超长时按字符边界截断，而不是让整次回忆失败。
    ///
    /// 查询文本常常直接来自消息正文；粘贴长文、长转发很容易超过
    /// [`MAX_MEMORY_QUERY_BYTES`]，而超出部分对检索毫无帮助。上线表现是
    /// "memory query rejected" 加一层 "context degraded" 两级 WARN，那一轮回忆
    /// 整批丢失。NUL 也一并剔掉（严格构造会因此报错）。
    #[must_use]
    pub fn new_truncating(scope: MemoryScope, text: impl Into<String>, limit: usize) -> Self {
        let mut text = text.into();
        if text.contains('\0') {
            text = text.replace('\0', "");
        }
        if text.len() > MAX_MEMORY_QUERY_BYTES {
            let mut end = MAX_MEMORY_QUERY_BYTES;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        Self {
            scope,
            text,
            min_importance: None,
            kinds: Vec::new(),
            limit: limit.clamp(1, 32),
        }
    }

    #[must_use]
    pub const fn scope(&self) -> MemoryScope {
        self.scope
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub const fn min_importance(&self) -> Option<u8> {
        self.min_importance
    }

    /// 只取这些类别；空切片 = 不限。store 必须在**每一条**取数分支上都应用它。
    #[must_use]
    pub fn kinds(&self) -> &[MemoryKind] {
        &self.kinds
    }

    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    pub fn with_min_importance(mut self, importance: u8) -> Result<Self, MemoryValidationError> {
        if importance > 100 {
            return Err(MemoryValidationError::ImportanceOutOfRange);
        }
        self.min_importance = Some(importance);
        Ok(self)
    }
}

impl<'de> Deserialize<'de> for MemoryQuery {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            scope: MemoryScope,
            text: String,
            min_importance: Option<u8>,
            limit: usize,
        }
        let wire = Wire::deserialize(deserializer)?;
        let query = MemoryQuery::new(wire.scope, wire.text, wire.limit)
            .map_err(serde::de::Error::custom)?;
        wire.min_importance
            .map_or(Ok(query.clone()), |importance| {
                query.with_min_importance(importance)
            })
            .map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for MemoryDraft {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            scope: MemoryScope,
            kind: MemoryKind,
            content: String,
            importance: u8,
            tags: Vec<String>,
            occurred_at: DateTime<Utc>,
        }
        let wire = Wire::deserialize(deserializer)?;
        MemoryDraft::new(wire.scope, wire.kind, wire.content, wire.occurred_at)
            .map_err(serde::de::Error::custom)?
            .with_importance(wire.importance)
            .and_then(|draft| draft.with_tags(wire.tags))
            .map_err(serde::de::Error::custom)
    }
}

fn validate_content(value: String) -> Result<String, MemoryValidationError> {
    if value.trim().is_empty() {
        return Err(MemoryValidationError::EmptyContent);
    }
    if value.contains('\0') {
        return Err(MemoryValidationError::ContentContainsNul);
    }
    if value.len() > MAX_MEMORY_CONTENT_BYTES {
        return Err(MemoryValidationError::ContentTooLong {
            length: value.len(),
            maximum: MAX_MEMORY_CONTENT_BYTES,
        });
    }
    let chars = value.chars().count();
    if chars > MAX_MEMORY_CONTENT_CHARS {
        return Err(MemoryValidationError::ContentTooManyCharacters {
            length: chars,
            maximum: MAX_MEMORY_CONTENT_CHARS,
        });
    }
    Ok(value)
}

fn validate_query(value: String) -> Result<String, MemoryValidationError> {
    if value.contains('\0') {
        return Err(MemoryValidationError::QueryContainsNul);
    }
    if value.len() > MAX_MEMORY_QUERY_BYTES {
        return Err(MemoryValidationError::QueryTooLong {
            length: value.len(),
            maximum: MAX_MEMORY_QUERY_BYTES,
        });
    }
    Ok(value)
}

fn validate_tags<I, S>(tags: I) -> Result<Vec<String>, MemoryValidationError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut result = Vec::new();
    for raw in tags {
        let tag = raw.into();
        if tag.trim().is_empty() {
            return Err(MemoryValidationError::EmptyTag);
        }
        if tag.contains('\0') {
            return Err(MemoryValidationError::TagContainsNul);
        }
        if tag.len() > MAX_MEMORY_TAG_BYTES {
            return Err(MemoryValidationError::TagTooLong {
                length: tag.len(),
                maximum: MAX_MEMORY_TAG_BYTES,
            });
        }
        if !result.contains(&tag) {
            result.push(tag);
        }
        if result.len() > MAX_MEMORY_TAGS {
            return Err(MemoryValidationError::TooManyTags);
        }
    }
    Ok(result)
}

/// Build a bounded, durable "world fact" memory draft. This is the
/// platform-neutral way for any host (QQ, desktop, CLI) to teach the core a
/// durable, retrievable fact about the owner's world (a project, a task, a
/// build state, a recurring thing) that the core recalls and injects like any
/// other memory, rather than only being derived from chat. Content is bounded
/// and importance is clamped.
pub fn world_fact_draft(
    scope: MemoryScope,
    summary: &str,
    importance: u8,
    occurred_at: DateTime<Utc>,
) -> Result<MemoryDraft, MemoryValidationError> {
    let draft = MemoryDraft::new(scope, MemoryKind::Fact, summary, occurred_at)?;
    draft.with_importance(importance.clamp(0, 100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    /// 档案查询与普通回忆是**两条路**：一条按类别直接取，一条按文本相似度找。
    #[test]
    fn profile_queries_are_kind_scoped_and_never_text_matched() {
        let scope = MemoryScope::Person(PersonId::new());
        let profile = MemoryQuery::profile(scope, 100);
        assert_eq!(profile.scope(), scope);
        assert_eq!(profile.kinds(), [MemoryKind::Profile]);
        assert!(
            profile.text().is_empty(),
            "档案不看这一轮说了什么：查询文本必须为空"
        );
        assert_eq!(
            profile.limit(),
            MAX_PERSON_PROFILE_FACTS,
            "档案的上限是它的成本，不能由调用方放大"
        );

        // 普通回忆不受影响：类别不限、文本照旧。
        let ordinary = MemoryQuery::new_truncating(scope, "在吗", 32);
        assert!(ordinary.kinds().is_empty(), "普通回忆不按类别过滤");
        assert_eq!(ordinary.text(), "在吗");
    }

    #[test]
    fn scopes_are_platform_neutral_and_records_are_bounded() {
        let draft = MemoryDraft::new(
            MemoryScope::Person(PersonId::new()),
            MemoryKind::Preference,
            "likes tea",
            Utc::now(),
        )
        .expect("valid draft")
        .with_tags(["drink", "drink"])
        .expect("valid tags");
        assert_eq!(draft.tags().len(), 1);
        let record = Memory::from_draft(MemoryId::new(), &draft, Utc::now()).expect("record");
        assert_eq!(record.scope(), draft.scope());
    }

    #[test]
    fn serde_cannot_bypass_content_validation() {
        let encoded = format!(
            "{{\"scope\":{{\"global\":null}},\"kind\":\"fact\",\"content\":\"{}\",\"importance\":50,\"tags\":[],\"occurred_at\":\"{}\"}}",
            "x".repeat(MAX_MEMORY_CONTENT_CHARS + 1),
            Utc::now().to_rfc3339()
        );
        assert!(serde_json::from_str::<MemoryDraft>(&encoded).is_err());
    }

    #[test]
    fn world_fact_draft_is_bounded_and_clamps_importance() {
        let draft = world_fact_draft(
            MemoryScope::Global,
            "kovi-bot 构建在 main 上通过",
            200,
            Utc::now(),
        )
        .expect("world fact draft is valid");
        assert_eq!(draft.kind(), MemoryKind::Fact);
        assert_eq!(draft.importance(), 100);
        assert_eq!(draft.scope(), MemoryScope::Global);
        // An over-long summary is rejected at the boundary.
        let too_long = "x".repeat(MAX_MEMORY_CONTENT_CHARS + 1);
        assert!(world_fact_draft(MemoryScope::Global, &too_long, 80, Utc::now()).is_err());
    }

    #[test]
    fn overlong_queries_are_truncated_instead_of_rejected() {
        let scope = MemoryScope::Global;
        let overlong = "好".repeat(MAX_MEMORY_QUERY_BYTES); // 每个字 3 字节，远超上限
        // 严格构造会整批拒绝，宽松构造按字符边界截断。
        assert!(MemoryQuery::new(scope, overlong.clone(), 8).is_err());
        let query = MemoryQuery::new_truncating(scope, overlong, 8);
        assert!(query.text().len() <= MAX_MEMORY_QUERY_BYTES);
        assert!(query.text().chars().all(|character| character == '好'));
        // NUL 会剔除，而不是报错。
        assert_eq!(MemoryQuery::new_truncating(scope, "a\0b", 4).text(), "ab");
    }
}
