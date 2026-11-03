//! Platform-neutral long-term memory records and persistence port.
//!
//! **它是四种"未来 / 过去"的东西里唯一朝后的那一种**：Memory 是"过去发生过
//! 什么"。朝前的三种是 [`crate::Goal`]（我希望达到什么）、
//! [`crate::OpenLoop`]（我还没做完什么）与 [`crate::executive::Expectation`]
//! （我预测会发生什么）；四者界线见 crate 文档的「四种"未来 / 过去"的东西，不要混」。

pub(crate) mod attribution;
pub(crate) mod consolidation;
pub(crate) mod decay;
pub(crate) mod encoding;
pub(crate) mod promotion;
pub(crate) mod retrieval;

pub use attribution::{
    CONTEXT_DIRECT_TAG, CONTEXT_GROUP_TAG, NOTED_DURING_TAG_PREFIX, SPEAKER_TAG_PREFIX,
    UNKNOWN_CONTEXT_LABEL, UNLABELED_SPEAKER, attributed_turn_text, context_tag_for_memory_scope,
    conversation_context_from_tags, conversation_context_tag, format_memory_for_recall,
    noted_during_tag, retain_memories_for_turn, speaker_from_tags, speaker_tag,
};
pub use consolidation::{
    AgendaOperation, AgendaUpdateProposal, Consolidation, ConsolidationConfig, ConsolidationError,
    ConsolidationPlan, ConsolidationResult, InterestOperation, InterestUpdateProposal, MindUpsert,
    OpenQuestionOperation, OpenQuestionUpdateProposal, PreferenceOperation,
    PreferenceUpdateProposal, storage_validation_config,
};
pub use decay::{decayed_strength, reinforced_strength, reinforcement_gain};
pub use promotion::{
    EpisodePromotion, EpisodePromotionContext, EpisodePromotionError, MAX_EPISODE_PROMOTIONS,
    SETTLED_EPISODE_RELEVANCE, episode_evidence, episodes_since, memory_scope_of, promote_episodes,
    promote_episodes_into, promoted_memory,
};
pub use retrieval::{
    DEFAULT_EVIDENCE_MIN, DEFAULT_EXCLUDE_OWN_OUTGOING_SECS, DEFAULT_FACT_FRESHNESS_HALF_LIFE_DAYS,
    DEFAULT_FRESHNESS_HALF_LIFE_DAYS, DEFAULT_RECALL_LEDGER_MAX_ROWS, DEFAULT_RECALL_LEDGER_TOP_N,
    DEFAULT_RETRIEVAL_WINDOW_TURNS, FACT_KEY_TAG_PREFIX, FormedRetrievalQuery,
    LEGACY_RETRIEVAL_POLICY, OWN_OUTGOING_TAG, RetrievalDecision, RetrievalEvalScores,
    RetrievalPolicy, RetrievalQueryParts, SEMANTIC_RETRIEVAL_POLICY, ScoredMemory,
    apply_injection_budget, discovery_terms, eval_selection, form_retrieval_query,
    is_recent_own_outgoing, latest_by_fact_key, ledger_records_for_eval, legacy_select_memories,
    query_information, query_is_uninformative, select_memories,
};

use crate::identity::{ConversationId, MemoryId, PersonId};
use crate::mind::MindSource;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

pub const MAX_MEMORY_CONTENT_BYTES: usize = 8 * 1_024;
pub const MAX_MEMORY_CONTENT_CHARS: usize = 4_096;
/// 重要度的上界（下界恒为 0）。
///
/// 它是**持久化边界**：store 建表时的那条 CHECK 与写入时的收口必须是同一个数。以前这个
/// `100` 在 Core 里写了五遍、在 SQL 里再写一遍，谁改都只改一处。
pub const MAX_MEMORY_IMPORTANCE: u8 = 100;
pub const MAX_MEMORY_QUERY_BYTES: usize = 512;
pub const MAX_MEMORY_TAGS: usize = 16;
/// 重要度达到这一档的记忆**不会被保留期清理**（保留期只删低于它的）。
///
/// 它是一条**持久化策略**而不是某个 store 的实现细节：宿主写"永远不该忘"的东西时要照着它
/// 取值，store 清理时要照它比较。放在 Core 里，两边才是同一个数。
pub const MEMORY_PROTECTED_IMPORTANCE: u8 = 70;
/// `subject` 的字节上界。
///
/// 它是一类长期要求的稳定键（"称呼"/"群聊禁忌"），不是给人读的散文：有界才好在库里比较，
/// 也才不会把一条超长文本塞进档案的展示位。
pub const MAX_MEMORY_SUBJECT_BYTES: usize = 64;
/// 档案块里每条一行、最多这么多个字符。
///
/// 它定的是**每轮都要付的上下文成本**，所以归 Core：换一个宿主不该换一个价钱。
pub const MAX_PERSON_PROFILE_LINE_CHARS: usize = 200;
/// 模型请求写一条记忆时，正文的字符上界。
///
/// 比记忆本身的限额（[`MAX_MEMORY_CONTENT_CHARS`]）紧得多：这是**模型经工具传进来的**
/// 一句话，不是要落库的散文。收口放在 Core 而不是各宿主的工具实现里——白名单与边界属于
/// Core 的记忆语义，第二个宿主不该再抄一遍（抄的时候漏一种类别不会报错，只会安静地少一类）。
pub const MAX_MEMORY_REQUEST_CONTENT_CHARS: usize = 1_000;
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

    /// 这个作用域落库时那一列的取值。
    #[must_use]
    pub const fn kind(self) -> MemoryScopeKind {
        match self {
            Self::Person(_) => MemoryScopeKind::Person,
            Self::Conversation(_) => MemoryScopeKind::Conversation,
            Self::Global => MemoryScopeKind::Global,
        }
    }
}

/// [`MemoryScope`] 的**落库拼写**：`scope_kind` 那一列能取的值。
///
/// 与 [`MemoryKind`] 同理——白名单属于 Core 的持久化格式，store 建表时的 CHECK 与写入时的
/// 绑定值必须是同一份拼写；第二条宿主（或一次 schema 复查）不该再抄一遍。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScopeKind {
    Person,
    Conversation,
    Global,
}

impl MemoryScopeKind {
    /// 每一种作用域，供建表/迁移这类需要穷举的地方使用。
    pub const ALL: [Self; 3] = [Self::Person, Self::Conversation, Self::Global];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Conversation => "conversation",
            Self::Global => "global",
        }
    }
}

impl fmt::Display for MemoryScopeKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for MemoryScopeKind {
    type Err = MemoryValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "person" => Ok(Self::Person),
            "conversation" => Ok(Self::Conversation),
            "global" => Ok(Self::Global),
            _ => Err(Self::Err::UnknownScopeKind {
                value: value.to_owned(),
            }),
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
    /// 每一种类别。
    ///
    /// 需要**穷举**的地方（store 建表的 CHECK 白名单、迁移、按类别统计）都从这里取，
    /// 而不是各写一份字符串表：新增一种类别时，抄漏一份的后果是"第一次写入被 CHECK 拒掉"，
    /// 编译与测试都不会报错。Core 自己的测试会钉住这张表与 [`Self::as_str`] 一致且不重不漏。
    pub const ALL: [Self; 6] = [
        Self::Conversation,
        Self::Profile,
        Self::Event,
        Self::Preference,
        Self::Emotion,
        Self::Fact,
    ];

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
    #[error("memory subject must not be empty")]
    EmptySubject,
    #[error("memory subject is {length} bytes, above maximum {maximum}")]
    SubjectTooLong { length: usize, maximum: usize },
    #[error("memory subject must not contain NUL")]
    SubjectContainsNul,
    #[error("memory has too many tags")]
    TooManyTags,
    #[error("unknown memory kind `{value}`")]
    UnknownKind { value: String },
    #[error("unknown memory scope kind `{value}`")]
    UnknownScopeKind { value: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryDraft {
    scope: MemoryScope,
    kind: MemoryKind,
    content: String,
    importance: u8,
    tags: Vec<String>,
    /// 这条记忆是从哪来的。
    ///
    /// `None` = **未知**，不是某个默认档。所有 2026-09 之前写下的历史行都是它，
    /// 手工改过的行也是。消费侧必须把"未知"当未知处理（回退到最保守的那一档），
    /// 不许拿它冒充"用户明说"——那会把一条来源不明的记忆算成 0.9。
    source: Option<MindSource>,
    /// 稳定键：同一个人、同一个 subject 只保留最新的一条（见
    /// [`remember_standing_requirement`]）。只有长期要求那类会带它。
    subject: Option<String>,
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
            subject: None,
            source: None,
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
    pub fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    /// 见 [`MemoryDraft::source`] 字段说明：`None` 是未知，不是某一档。
    #[must_use]
    pub const fn source(&self) -> Option<MindSource> {
        self.source
    }

    #[must_use]
    pub const fn occurred_at(&self) -> DateTime<Utc> {
        self.occurred_at
    }

    pub fn with_subject(
        mut self,
        subject: impl Into<String>,
    ) -> Result<Self, MemoryValidationError> {
        self.subject = Some(validate_subject(subject.into())?);
        Ok(self)
    }

    /// 记下这条记忆的来源。不设就是 `None`（未知）。
    ///
    /// 做成 builder 而不是 `new()` 的第五个参数，是为了让**只有知道来源的写入点**才付
    /// 这次改动：`MemoryDraft::new` 有近四十处调用（多数是测试），它们无从判断来源，
    /// 硬塞一个参数只会逼人填一个假值——而假来源比没有来源更糟。
    #[must_use]
    pub fn with_source(mut self, source: MindSource) -> Self {
        self.source = Some(source);
        self
    }

    pub fn with_importance(mut self, importance: u8) -> Result<Self, MemoryValidationError> {
        if importance > MAX_MEMORY_IMPORTANCE {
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
        if self.importance > MAX_MEMORY_IMPORTANCE {
            return Err(MemoryValidationError::ImportanceOutOfRange);
        }
        let _ = validate_tags(self.tags.clone())?;
        if let Some(subject) = self.subject.as_ref() {
            validate_subject(subject.clone())?;
        }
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
    subject: Option<String>,
    /// 见 [`MemoryDraft::source`]：`None` 是"未知"，不是某一档。
    source: Option<MindSource>,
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
            subject: draft.subject.clone(),
            source: draft.source,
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
    pub fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    /// 这条记忆的来源；`None` = 未知（历史行、手工改过的行）。
    #[must_use]
    pub const fn source(&self) -> Option<MindSource> {
        self.source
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
            /// 旧的状态文档里没有它（2026-09-17 才加）：缺省即"没有 subject"。
            #[serde(default)]
            subject: Option<String>,
            /// 同上：旧文档没有来源，缺省即"未知"。
            #[serde(default)]
            source: Option<MindSource>,
            occurred_at: DateTime<Utc>,
            created_at: DateTime<Utc>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let mut draft = MemoryDraft::new(wire.scope, wire.kind, wire.content, wire.occurred_at)
            .map_err(serde::de::Error::custom)?
            .with_importance(wire.importance)
            .and_then(|draft| draft.with_tags(wire.tags))
            .map_err(serde::de::Error::custom)?;
        if let Some(subject) = wire.subject {
            draft = draft
                .with_subject(subject)
                .map_err(serde::de::Error::custom)?;
        }
        if let Some(source) = wire.source {
            draft = draft.with_source(source);
        }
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
    /// 只取**带 `subject` 的**档案（见 [`MemoryQuery::profile`]）。
    require_subject: bool,
    limit: usize,
    /// Skip the embedding/HTTP semantic path. Agenda refresh only needs
    /// high-importance rows; holding the shared memory lock across an
    /// embedding round-trip is what starved the 5-connection pool on inbound.
    #[serde(skip)]
    lexical_only: bool,
    /// Speakers collected from the retrieval window. Joined with tag equality
    /// (`speaker:<uuid>`), never interpolated into [`Self::text`].
    #[serde(skip)]
    speakers: Vec<PersonId>,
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
            require_subject: false,
            limit: limit.clamp(1, 32),
            lexical_only: false,
            speakers: Vec::new(),
        })
    }

    /// **这个人的常驻档案**：按类别直接取，**不按文本相似度找**。
    ///
    /// 为什么需要另一条路：普通回忆是"拿当前这句话去找"。phase 4 之前还会在候选
    /// 不足时用最近记忆补满，于是一条稳定事实只在**它还新**的时候侥幸在场；对话一
    /// 继续就滑出窗口。默认语义路径连这步补满也关了，短查询更带不上它（低于保护
    /// 阈值的还会被保留期清掉）。档案要的是"一直在场"，不是"搜得到"，所以走独立
    /// 的一取一注：类别是 [`MemoryKind::Profile`]，不看文本也不看新旧，每轮无条件
    /// 进上下文。
    ///
    /// 上限由 [`MAX_PERSON_PROFILE_FACTS`] 决定成本，而不是由检索的候选窗口决定。
    pub fn profile(scope: MemoryScope, limit: usize) -> Self {
        Self {
            scope,
            text: String::new(),
            min_importance: None,
            kinds: vec![MemoryKind::Profile],
            lexical_only: false,
            speakers: Vec::new(),
            // **"档案"这一类是"带 subject 的档案"**，不是"所有 Profile 行"。
            //
            // 为什么必须有这一条：`MemoryKind::Profile` 这个名字在库里被三样东西用过——他的
            // 长期要求（Core 现在唯一的写入者）、迁移过来的旧人物/群画像、以及宿主那种"会话
            // 摘要"。后两样**没有 subject**，却会被按类别取出来、摆在"必须一直遵守"的那一段里
            // （旧画像重要度 80 > 保护阈值，甚至排在真正的长期要求前面）。判据放在 Core：
            // 只有带 subject 的条目才是"他要求的"，其余只是背景。
            require_subject: true,
            limit: limit.clamp(1, MAX_PERSON_PROFILE_FACTS),
        }
    }

    /// 这次查询是否只要"带 subject 的档案"（见 [`MemoryQuery::profile`]）。
    ///
    /// store 必须在**每一条**取数分支上应用它：漏一处，旧画像就会混进"必须一直遵守"那一段。
    #[must_use]
    pub const fn requires_subject(&self) -> bool {
        self.require_subject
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
            require_subject: false,
            limit: limit.clamp(1, 32),
            lexical_only: false,
            speakers: Vec::new(),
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
        if importance > MAX_MEMORY_IMPORTANCE {
            return Err(MemoryValidationError::ImportanceOutOfRange);
        }
        self.min_importance = Some(importance);
        Ok(self)
    }

    /// Skip embeddings for this recall. Used by Mind agenda refresh so the
    /// shared `lock_memory_read` is not held across an HTTP round-trip.
    #[must_use]
    pub fn with_lexical_only(mut self) -> Self {
        self.lexical_only = true;
        self
    }

    /// Speakers to join by tag equality (`speaker:<uuid>`).
    ///
    /// Deduped, order preserved. Empty = no speaker-tag branch.
    #[must_use]
    pub fn with_speakers<I>(mut self, speakers: I) -> Self
    where
        I: IntoIterator<Item = PersonId>,
    {
        let mut seen = Vec::new();
        for speaker in speakers {
            if !seen.contains(&speaker) {
                seen.push(speaker);
            }
        }
        self.speakers = seen;
        self
    }

    #[must_use]
    pub fn speakers(&self) -> &[PersonId] {
        &self.speakers
    }

    #[must_use]
    pub const fn lexical_only(&self) -> bool {
        self.lexical_only
    }

    /// 只取这些类别（空 = 不限）。
    ///
    /// 这是 [`MemoryQuery::kinds`] 的写入口。以前宿主只能在**召回之后**自己按
    /// `memory.kind()` 筛，而候选窗口是先截断再筛的：库里明明有该类记忆，只因为前几条
    /// 是别的类别，模型就拿到一个空结果（审计 A8）。把类别放进查询，SQL 才有机会按它取数。
    ///
    /// 重复的类别会被去掉：它只是同一个谓词的重复，留着只会让 SQL 的参数变长。
    #[must_use]
    pub fn with_kinds<I>(mut self, kinds: I) -> Self
    where
        I: IntoIterator<Item = MemoryKind>,
    {
        let mut wanted: Vec<MemoryKind> = Vec::new();
        for kind in kinds {
            if !wanted.contains(&kind) {
                wanted.push(kind);
            }
        }
        self.kinds = wanted;
        self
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

/// `subject` 与标签同一套收口：非空、无 NUL、有界，而且是**稳定键**（trim 之后比较）。
fn validate_subject(subject: String) -> Result<String, MemoryValidationError> {
    let subject = subject.trim().to_owned();
    if subject.is_empty() {
        return Err(MemoryValidationError::EmptySubject);
    }
    if subject.contains('\0') {
        return Err(MemoryValidationError::SubjectContainsNul);
    }
    if subject.len() > MAX_MEMORY_SUBJECT_BYTES {
        return Err(MemoryValidationError::SubjectTooLong {
            length: subject.len(),
            maximum: MAX_MEMORY_SUBJECT_BYTES,
        });
    }
    Ok(subject)
}

/// 模型要求记住的一条记忆（已解析、已收口）。
///
/// 它是**不可信输入**的出口：正文必填并收口、类别只认白名单（不认识就报错，而不是猜一个
/// ——猜错了会把事件记成事实，而且模型收不到纠正信号）、重要度缺省 50 并夹到 0..=100、
/// `subject` 只为长期要求保留。
///
/// 解析放在 Core：宿主只负责把工具参数原样递进来（以及用它自己的措辞把回执讲给模型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRequest {
    content: String,
    kind: MemoryKind,
    subject: Option<String>,
}

impl MemoryRequest {
    /// 从模型的工具参数解析。参数名就是线上契约：`content` / `kind` / `importance` / `subject`。
    pub fn from_arguments(
        arguments: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Self, MemoryRequestError> {
        let content = arguments
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map(bounded_request_text)
            .filter(|content| !content.is_empty())
            .ok_or(MemoryRequestError::EmptyContent)?;
        let kind = match arguments.get("kind").and_then(serde_json::Value::as_str) {
            None => MemoryKind::Fact,
            Some("fact") => MemoryKind::Fact,
            Some("preference") => MemoryKind::Preference,
            Some("event") => MemoryKind::Event,
            // 他对她的**长期要求**：每轮无条件进上下文的那一类（见 [`MemoryQuery::profile`]）。
            Some("profile") => MemoryKind::Profile,
            Some(other) => {
                return Err(MemoryRequestError::UnknownKind {
                    value: other.to_owned(),
                });
            }
        };
        // **`importance` 不在线上契约里。** 模型给的是**内容**（记什么），
        // 记多重由 Core 的编码判据决定（见 `MemoryRequest::encoded_draft`）。
        // 以前这个键由模型填，于是"她记得住什么"实际上由语言模型说了算——
        // 那是用户 §10 明确不要的分工。多写这个键现在被当成未知键忽略，
        // 而不是"按模型说的算"。
        // `subject` 只有长期要求用得上；别的类别给了就当没给——**不报错**：模型多写一个键
        // 不该让整条记忆丢掉（工具的 schema 已经把可写字段圈住了）。
        let subject = arguments
            .get("subject")
            .and_then(serde_json::Value::as_str)
            .map(bounded_request_text)
            .map(|subject| truncate_request_to_bytes(&subject, MAX_MEMORY_SUBJECT_BYTES))
            .filter(|subject| !subject.is_empty())
            .filter(|_| kind == MemoryKind::Profile);
        Ok(Self {
            content,
            kind,
            subject,
        })
    }

    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    #[must_use]
    pub const fn kind(&self) -> MemoryKind {
        self.kind
    }

    #[must_use]
    pub fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    /// 把模型给的**内容**与 Core 的**编码判据**合成一条草稿。
    ///
    /// 这是"Core 拥有记忆编码的决策权、模型只负责组织内容"的落点：
    ///
    /// - 重要度**只**来自 `strength`（它由 [`EncodingEvidence`] 折出来，
    ///   含新颖度、注意、相关、情绪、预测误差、重复）；
    /// - `strength` 没通过门槛时返回 `Ok(None)`——**模型想记，而 Core 判不值得记，
    ///   就不记**。不是"按模型说的算"，也不是"按某个默认值算"。
    pub fn encoded_draft(
        &self,
        scope: MemoryScope,
        occurred_at: DateTime<Utc>,
        strength: EncodingStrength,
    ) -> Result<Option<MemoryDraft>, MemoryValidationError> {
        let draft = MemoryDraft::new(scope, self.kind, self.content.clone(), occurred_at)?;
        let draft = match self.subject.as_deref() {
            Some(subject) => draft.with_subject(subject)?,
            None => draft,
        };
        strength.apply(draft)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MemoryRequestError {
    #[error("content 不能为空")]
    EmptyContent,
    #[error("kind 只支持 fact / preference / event / profile，收到 {value}")]
    UnknownKind { value: String },
}

/// 模型传进来的自由文本：去两端空白、按字符截断（不劈开多字节字符）。
fn bounded_request_text(value: &str) -> String {
    value
        .trim()
        .chars()
        .take(MAX_MEMORY_REQUEST_CONTENT_CHARS)
        .collect()
}

/// 按字符边界截到字节上界。
fn truncate_request_to_bytes(value: &str, maximum: usize) -> String {
    if value.len() <= maximum {
        return value.to_owned();
    }
    let mut end = maximum;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// 他对她的**长期要求**：这一类必须一直遵守，所以"怎么写"不该由宿主各自约定。
///
/// Core 在这里固定四件事，宿主只负责把参数翻译过来（谁的、什么 subject、什么内容）：
///
/// 1. **作用域是人**：长期要求是关于一个人的，不是关于某个会话的。以前由宿主按投递目标
///    决定（群 → 会话），于是群里说的"以后叫我小明"永远不会出现在档案块里——这条规则属于
///    Core，就不能让每个宿主自己记得；
/// 2. **类别是 [`MemoryKind::Profile`]**，档案块的取数依据就是它；
/// 3. **重要度抬到 [`MEMORY_PROTECTED_IMPORTANCE`]**：低于它的会被保留期清掉，那就又变成
///    "她答应了以后又忘"；
/// 4. **同一个 subject 只留最新一条**：他改主意时旧的那条作废。
///
/// 顺序是**先写新的、再作废旧的**：两个调用之间没有事务，顺序决定失败方向——中途挂掉
/// 最多留下两条（下一次写同一 subject 时自愈），反过来会先删掉要求、新的又没写成。
///
/// **先写新的、再读回旧的**：这里读回的是"同一 subject 的其它条目"，所以一旦新条目已经
/// 落库，它自己会被排除在外。
pub async fn remember_standing_requirement(
    store: &dyn crate::MemoryStore,
    person_id: PersonId,
    subject: &str,
    content: &str,
    occurred_at: DateTime<Utc>,
) -> Result<Memory, crate::MemoryStoreError> {
    let scope = MemoryScope::Person(person_id);
    let draft = MemoryDraft::new(scope, MemoryKind::Profile, content, occurred_at)
        .and_then(|draft| draft.with_subject(subject))
        .and_then(|draft| draft.with_importance(MEMORY_PROTECTED_IMPORTANCE))
        .map_err(|error| crate::MemoryStoreError::InvalidRequest {
            reason: error.to_string(),
        })?;
    let written = store.remember(&draft).await?;
    let subject = written.subject().unwrap_or_default().to_owned();
    if let Ok(existing) = store
        .recall(&MemoryQuery::profile(scope, MAX_PERSON_PROFILE_FACTS))
        .await
    {
        for memory in existing {
            if memory.id() != written.id() && memory.subject() == Some(subject.as_str()) {
                let _ = store.forget(scope, memory.id()).await;
            }
        }
    }
    Ok(written)
}

/// 档案块的**形状**：每条一行、有界，最多 [`MAX_PERSON_PROFILE_FACTS`] 条。
///
/// 归 Core 而不是各宿主：这是每轮都要付的上下文成本，换一个宿主不该换一个价钱；而提示词
/// 的措辞（怎么向模型交代这一段）仍然归宿主。
#[must_use]
pub fn profile_lines(profile: &[Memory]) -> Vec<String> {
    retrieval::latest_by_fact_key(profile)
        .iter()
        .take(MAX_PERSON_PROFILE_FACTS)
        .map(|memory| {
            memory
                .content()
                .replace(['\n', '\r'], " ")
                .chars()
                .take(MAX_PERSON_PROFILE_LINE_CHARS)
                .collect()
        })
        .collect()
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
    draft.with_importance(importance.clamp(0, MAX_MEMORY_IMPORTANCE))
}

/// 一条经历在决定"要不要记"时提供的证据。
///
/// 每一项都在 `0..=1`，且都有明确的来源——**不是模型随手填的那个 `importance`**。
/// 这是用户 §10 那条要求的落点：
///
/// > 不是所有芸汐看到的事情都应该变成长期记忆。
///
/// 在此之前 Core 里**根本不存在编码判据**：`MemoryDraft::new` 只校验"非空、不超长"，
/// 任何一条写入都直接落库，而唯一的重要度来源是模型在 `memory.remember` 工具里
/// 自己填的数字。于是"她记得什么"实际上由模型决定，而不是由她的认知状态决定。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EncodingEvidence {
    /// 这一轮她注意到多少（知觉显著性 / 100）。
    pub attention: f32,
    /// 有多新：她原本没有预期到它。
    pub novelty: f32,
    /// 情绪强度：`|valence|` 与唤醒度的合成。
    pub emotional_intensity: f32,
    /// 与当前处境的相关性。
    pub relevance: f32,
    /// 现实与预期的差有多大（见 [`crate::PredictionError`]）。
    pub prediction_error: f32,
    /// 关系重要性：这个人对她有多要紧。
    pub relationship_weight: f32,
    /// 这件事最近已经发生过几次（同一会话里的重复）。
    pub repetition: u32,
}

impl Default for EncodingEvidence {
    /// 全零：一条"什么都没发生"的经历。
    fn default() -> Self {
        Self {
            attention: 0.0,
            novelty: 0.0,
            emotional_intensity: 0.0,
            relevance: 0.0,
            prediction_error: 0.0,
            relationship_weight: 0.0,
            repetition: 0,
        }
    }
}

impl EncodingEvidence {
    #[must_use]
    pub fn validate(self) -> bool {
        [
            self.attention,
            self.novelty,
            self.emotional_intensity,
            self.relevance,
            self.prediction_error,
            self.relationship_weight,
        ]
        .into_iter()
        .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
    }
}

/// 编码强度的判据表。和 [`crate::ProactiveTuning`] 同一个道理：阈值只有一个答案
/// （宿主的配置），而打分可以脱离配置被单测覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EncodingTuning {
    pub attention: f32,
    pub novelty: f32,
    pub emotional_intensity: f32,
    pub relevance: f32,
    /// 预测误差的权重**刻意给得高**：她会记住的，主要是那些让她意外的事。
    /// 一条"如期发生"的经历即使很相关，也不该和"我等的人没来"一样重。
    pub prediction_error: f32,
    pub relationship_weight: f32,
    /// 编码门槛：折出来的强度低于它的经历**不进入长期记忆**。
    ///
    /// 0.34 这个位置对照着两个已知点：
    ///
    /// - 一句**陌生人的**平常问候（注意高、相关高，但新颖度与情绪都为零）
    ///   折出来约 0.31，落在门槛之下——"说过话"本身还不构成记忆；
    /// - 同一句话来自一个**她熟悉的人**时，`relationship_weight` 一项就把它
    ///   抬到 0.5 以上，稳稳通过。
    ///
    /// 也就是说：决定"记不记得住"的不是发生了什么，而是**这件事对她意味着什么**。
    pub encoding_threshold: f32,
    /// 重复一次把强度打掉多少（重复的事不值得反复记）。
    pub repetition_discount: f32,
    /// 强度 1.0 对应的落库重要度。
    ///
    /// **刻意低于 [`MEMORY_PROTECTED_IMPORTANCE`]。** 那一条线是"永远不该忘"，
    /// 而**一次经历再重也不该自动变成永远不忘**——不管它当时多震撼，它仍然
    /// 应该随时间淡下去。要够到保护线只有一条路：**反复强化**
    /// （[`crate::reinforced_strength`]）。那正是"重复比单次更值得记"这条
    /// 口径在数字上的落点。
    ///
    /// 唯一的例外是 [`remember_standing_requirement`]：长期要求是**她被人明确
    /// 要求一直遵守**的事，它不走编码判据、直接取保护档，那是另一回事。
    pub max_importance: u8,
    /// 强度刚好跨过门槛时对应的落库重要度。
    pub min_importance: u8,
}

impl Default for EncodingTuning {
    /// 口径：**意外与情绪决定"记不记得住"，注意与相关性决定"值不值得记"，
    /// 关系决定"这件事对她意味着什么"。**
    ///
    /// 门槛的位置见 [`Self::encoding_threshold`]。
    fn default() -> Self {
        Self {
            attention: 0.22,
            novelty: 0.18,
            emotional_intensity: 0.2,
            relevance: 0.15,
            prediction_error: 0.15,
            relationship_weight: 0.1,
            encoding_threshold: 0.34,
            repetition_discount: 0.35,
            max_importance: 65,
            min_importance: 20,
        }
    }
}

impl EncodingTuning {
    #[must_use]
    pub fn weights_sum(self) -> f32 {
        self.attention
            + self.novelty
            + self.emotional_intensity
            + self.relevance
            + self.prediction_error
            + self.relationship_weight
    }

    pub fn validate(self) -> Result<(), EncodingTuningError> {
        for (field, value) in [
            ("attention", self.attention),
            ("novelty", self.novelty),
            ("emotional_intensity", self.emotional_intensity),
            ("relevance", self.relevance),
            ("prediction_error", self.prediction_error),
            ("relationship_weight", self.relationship_weight),
            ("encoding_threshold", self.encoding_threshold),
            ("repetition_discount", self.repetition_discount),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(EncodingTuningError::OutOfRange { field });
            }
        }
        if (self.weights_sum() - 1.0).abs() > 1e-4 {
            return Err(EncodingTuningError::WeightsNotNormalized);
        }
        if self.min_importance > self.max_importance {
            return Err(EncodingTuningError::ImportanceRangeInverted);
        }
        if self.max_importance > MAX_MEMORY_IMPORTANCE {
            return Err(EncodingTuningError::OutOfRange {
                field: "max_importance",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EncodingTuningError {
    #[error("encoding tuning `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
    #[error("encoding weights must sum to 1")]
    WeightsNotNormalized,
    #[error("encoding `min_importance` must not exceed `max_importance`")]
    ImportanceRangeInverted,
}

/// 一条经历值不值得记，以及记下来的话它有多重。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EncodingStrength {
    strength: f32,
    importance: u8,
    admits: bool,
}

impl EncodingStrength {
    /// 折出编码强度。纯函数、无 I/O：同样的证据永远给同样的结论。
    ///
    /// 重复的折扣是**乘性的**：一件事第二次发生就已经明显不值得单独记一条，
    /// 第五次基本只剩"有这么回事"。
    #[must_use]
    pub fn compute(evidence: EncodingEvidence, tuning: EncodingTuning) -> Self {
        if !evidence.validate() || tuning.validate().is_err() {
            return Self {
                strength: 0.0,
                importance: tuning.min_importance,
                admits: false,
            };
        }
        let raw = evidence.attention * tuning.attention
            + evidence.novelty * tuning.novelty
            + evidence.emotional_intensity * tuning.emotional_intensity
            + evidence.relevance * tuning.relevance
            + evidence.prediction_error * tuning.prediction_error
            + evidence.relationship_weight * tuning.relationship_weight;
        let retention = (1.0 - tuning.repetition_discount).clamp(0.0, 1.0);
        let discounted = raw.clamp(0.0, 1.0) * retention.powi(evidence.repetition.min(8) as i32);
        let strength = discounted.clamp(0.0, 1.0);
        let admits = strength >= tuning.encoding_threshold;
        let span = tuning.max_importance.saturating_sub(tuning.min_importance);
        let importance = tuning
            .min_importance
            .saturating_add((span as f32 * strength).round() as u8)
            .min(MAX_MEMORY_IMPORTANCE);
        Self {
            strength,
            importance,
            admits,
        }
    }

    /// 从落库的读数还原。
    ///
    /// 痕迹表要把它存下来（升格时长期记忆继承的就是**最强那一次**的读数），
    /// 读取时自然要能原样还原——不是"重新算一遍"，那会让存下来的那个数
    /// 与读出来的那个数成为两件事。
    ///
    /// 越界的输入被**夹回**而不是报错：它是从库里读出来的，宁可还原成一个
    /// 有界的读数，也不要让一整行痕迹因为一个坏数字消失。
    #[must_use]
    pub fn restore(strength: f32, importance: u8, admits: bool) -> Self {
        let strength = if strength.is_finite() {
            strength.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            strength,
            importance: importance.min(MAX_MEMORY_IMPORTANCE),
            admits,
        }
    }

    /// 这一次经历**不进入长期记忆**。
    #[must_use]
    pub fn rejected(tuning: EncodingTuning) -> Self {
        Self {
            strength: 0.0,
            importance: tuning.min_importance,
            admits: false,
        }
    }

    #[must_use]
    pub const fn strength(self) -> f32 {
        self.strength
    }

    #[must_use]
    pub const fn admits(self) -> bool {
        self.admits
    }

    /// 落库时该写的重要度。
    ///
    /// **`admits()` 为假时它没有意义**——调用方应当先看 `admits()`。
    #[must_use]
    pub const fn importance(self) -> u8 {
        self.importance
    }

    /// 把编码强度套到一份草稿上：重要度由 Core 的判据决定，而不是模型随手填的数字。
    ///
    /// 返回 `None` 表示"这条不该被记住"——调用方应当直接丢弃草稿。
    pub fn apply(self, draft: MemoryDraft) -> Result<Option<MemoryDraft>, MemoryValidationError> {
        if !self.admits {
            return Ok(None);
        }
        draft.with_importance(self.importance).map(Some)
    }

    /// 把编码强度套到一份草稿上，**由调用方保证这条该被记住**。
    ///
    /// 与 [`Self::apply`] 只差一件事：它不看 `admits`。痕迹那条路要用它，因为
    /// 两个门槛回答的是**两个不同的问题**：
    ///
    /// - `admits` 问的是"**单次**经历够不够重到值得单独记一条"（默认门槛 0.34）；
    /// - `TraceTuning::promotion_threshold` 问的是"**这一类事反复出现之后**攒够了
    ///   没有"（默认 0.9，且作用在累计激活上）。
    ///
    /// "轻的经历才需要攒"这条设计只有在升格时**不拿单次门槛去否累计结论**时才成立；
    /// 否则一条每次都够不着 0.34 的经历永远停在"成熟了、却写不出去"：每一拍重新进
    /// 计划、占掉一个升格名额，Group 分支还白烧一次模型调用。
    ///
    /// 重要度仍然继承那份读数（调用方给的是"最强的那一次"），所以攒出来的记忆分量
    /// 如实偏轻——这是对的：她确实没被单独打动过，只是老提这件事。
    pub fn apply_admitted(self, draft: MemoryDraft) -> Result<MemoryDraft, MemoryValidationError> {
        draft.with_importance(self.importance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // 端口方法要显式引入 trait 才能直接调（`store.remember(...)`）。
    use crate::MemoryStore as _;
    use chrono::Utc;

    /// **来源必须能原样落库、原样读回。**
    ///
    /// `Memory` 的 `Deserialize` 是自己写的，里面那个 `Wire` 结构带
    /// `deny_unknown_fields`——也就是说**加了字段却忘了往 `Wire` 里加，序列化往返会直接
    /// 失败**，而编译器不会提醒。这条是唯一能挡住它的网：store 那条真库路径在 CI 上才跑。
    #[test]
    fn a_memory_source_survives_the_serde_round_trip() {
        let draft = MemoryDraft::new(
            MemoryScope::Global,
            MemoryKind::Event,
            "他当面说过这件事",
            now_for_memory_test(),
        )
        .expect("valid draft")
        .with_source(MindSource::Conversation);
        let memory = Memory::from_draft(MemoryId::new(), &draft, now_for_memory_test())
            .expect("valid memory");
        assert_eq!(memory.source(), Some(MindSource::Conversation));

        let payload = serde_json::to_value(&memory).expect("serialize");
        assert_eq!(payload["source"], "conversation");
        let decoded: Memory = serde_json::from_value(payload).expect("deserialize");
        assert_eq!(decoded, memory, "往返之后必须逐字段相等");
        assert_eq!(decoded.source(), Some(MindSource::Conversation));
    }

    /// **旧文档没有 `source`，必须读成"未知"，而不是某一档。**
    ///
    /// 把未知读成 `Conversation` 这类默认值，等于凭空给一条来源不明的记忆贴上
    /// "用户明说"（0.9）——那是把元数据的缺失变成证据强度。
    #[test]
    fn an_old_memory_without_a_source_reads_back_as_unknown() {
        let draft = MemoryDraft::new(
            MemoryScope::Global,
            MemoryKind::Fact,
            "旧文档里的一条记忆",
            now_for_memory_test(),
        )
        .expect("valid draft");
        let memory = Memory::from_draft(MemoryId::new(), &draft, now_for_memory_test())
            .expect("valid memory");
        assert_eq!(memory.source(), None, "不设来源就是未知");

        let mut payload = serde_json::to_value(&memory).expect("serialize");
        let object = payload.as_object_mut().expect("对象");
        object.remove("source");
        assert!(!object.contains_key("source"), "这一格是用例的前提");

        let decoded: Memory = serde_json::from_value(payload).expect("旧文档仍要能解码");
        assert_eq!(decoded.source(), None, "没有 source 的旧行必须读成未知");
    }

    fn now_for_memory_test() -> DateTime<Utc> {
        use chrono::TimeZone as _;
        Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0)
            .single()
            .expect("fixed test timestamp")
    }

    /// 穷举表与拼写表必须一致：**不重、不漏、可往返**。
    ///
    /// 这是 A9 的静态那一半——store 的建表 CHECK 白名单与落库绑定值都从这两张表生成，
    /// 所以只要它们自洽，SQL 层面就不可能少一种类别。动态那半（真库上每种都能写进去）
    /// 在宿主侧：`every_core_memory_kind_and_boundary_value_is_accepted_by_the_schema`。
    #[test]
    fn every_memory_kind_and_scope_kind_is_listed_once_and_round_trips() {
        // 这两个 match 没有 `_` 分支：新增一种类别/作用域而不更新列表就编译不过。
        fn spelled(kind: MemoryKind) -> &'static str {
            match kind {
                MemoryKind::Conversation => "conversation",
                MemoryKind::Profile => "profile",
                MemoryKind::Event => "event",
                MemoryKind::Preference => "preference",
                MemoryKind::Emotion => "emotion",
                MemoryKind::Fact => "fact",
            }
        }
        fn scope_spelled(kind: MemoryScopeKind) -> &'static str {
            match kind {
                MemoryScopeKind::Person => "person",
                MemoryScopeKind::Conversation => "conversation",
                MemoryScopeKind::Global => "global",
            }
        }
        // 第二份**独立**的逐变体列表（手写字面量，不是从 `ALL` 推出来的）。
        //
        // 为什么要手写：Rust 没法在编译期证明"`ALL` 不漏变体"（它就是个数组字面量），
        // 而"从 `ALL` 映射到 `ALL` 再比一次"是**恒真**的断言，等于没有保证。这里手写一份，
        // 漏项才是红灯：新增变体会让上面两个 `spelled` 编译不过（逼你逐条更新），更新时
        // 漏了 `ALL` 或漏了这份列表，下面的比对都会红。反方向（`ALL` 里写重）由去重拦住；
        // 真库那一侧还有宿主用例把库里**既有**的约束与 Core 的穷举表对一遍。
        let by_hand = [
            MemoryKind::Conversation,
            MemoryKind::Profile,
            MemoryKind::Event,
            MemoryKind::Preference,
            MemoryKind::Emotion,
            MemoryKind::Fact,
        ];
        assert_eq!(
            by_hand.to_vec(),
            MemoryKind::ALL.to_vec(),
            "ALL 必须与逐变体列出来的那份一致"
        );
        let scope_by_hand = [
            MemoryScopeKind::Person,
            MemoryScopeKind::Conversation,
            MemoryScopeKind::Global,
        ];
        assert_eq!(
            scope_by_hand.to_vec(),
            MemoryScopeKind::ALL.to_vec(),
            "ALL 必须与逐变体列出来的那份一致"
        );
        for kind in MemoryKind::ALL {
            assert_eq!(kind.as_str(), spelled(kind));
            assert_eq!(
                kind.as_str()
                    .parse::<MemoryKind>()
                    .expect("拼写要能解析回去"),
                kind
            );
        }
        for kind in MemoryScopeKind::ALL {
            assert_eq!(kind.as_str(), scope_spelled(kind));
            assert_eq!(
                kind.as_str()
                    .parse::<MemoryScopeKind>()
                    .expect("拼写要能解析回去"),
                kind
            );
        }
        let mut kinds = MemoryKind::ALL.map(MemoryKind::as_str).to_vec();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds.len(), MemoryKind::ALL.len(), "列表里不能有重复项");
        let mut scope_kinds = MemoryScopeKind::ALL.map(MemoryScopeKind::as_str).to_vec();
        scope_kinds.sort_unstable();
        scope_kinds.dedup();
        assert_eq!(
            scope_kinds.len(),
            MemoryScopeKind::ALL.len(),
            "作用域列表里不能有重复项"
        );
        assert_eq!(MemoryScope::Global.kind(), MemoryScopeKind::Global);
        assert_eq!(
            MemoryScope::Person(PersonId::new()).kind(),
            MemoryScopeKind::Person
        );
        assert_eq!(
            MemoryScope::Conversation(ConversationId::new()).kind(),
            MemoryScopeKind::Conversation
        );
        assert!("volatile".parse::<MemoryScopeKind>().is_err());
    }

    #[test]
    fn importance_is_bounded_by_the_core_constant() {
        assert_eq!(MAX_MEMORY_IMPORTANCE, 100);
        let scope = MemoryScope::Global;
        let draft = MemoryDraft::new(scope, MemoryKind::Fact, "边界", Utc::now()).expect("草稿");
        assert!(draft.clone().with_importance(MAX_MEMORY_IMPORTANCE).is_ok());
        assert!(draft.with_importance(MAX_MEMORY_IMPORTANCE + 1).is_err());
        assert_eq!(
            world_fact_draft(scope, "边界", u8::MAX, Utc::now())
                .expect("世界事实")
                .importance(),
            MAX_MEMORY_IMPORTANCE
        );
    }

    /// 内存替身：够用来钉"长期要求怎么写、怎么覆盖"。
    #[derive(Default)]
    struct RecordingMemoryStore {
        stored: std::sync::Mutex<Vec<Memory>>,
        forgotten: std::sync::Mutex<Vec<MemoryId>>,
    }

    impl RecordingMemoryStore {
        fn stored(&self) -> Vec<Memory> {
            self.stored.lock().expect("stored lock").clone()
        }

        fn forgotten(&self) -> Vec<MemoryId> {
            self.forgotten.lock().expect("forgotten lock").clone()
        }
    }

    impl crate::MemoryStore for RecordingMemoryStore {
        fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> crate::MemoryStoreFuture<'a, Memory> {
            Box::pin(async move {
                let record =
                    Memory::from_draft(MemoryId::new(), draft, Utc::now()).map_err(|error| {
                        crate::MemoryStoreError::InvalidRequest {
                            reason: error.to_string(),
                        }
                    })?;
                self.stored
                    .lock()
                    .expect("stored lock")
                    .push(record.clone());
                Ok(record)
            })
        }

        fn recall<'a>(
            &'a self,
            query: &'a MemoryQuery,
        ) -> crate::MemoryStoreFuture<'a, Vec<Memory>> {
            Box::pin(async move {
                Ok(self
                    .stored
                    .lock()
                    .expect("stored lock")
                    .iter()
                    .filter(|memory| memory.scope() == query.scope())
                    .filter(|memory| {
                        query.kinds().is_empty() || query.kinds().contains(&memory.kind())
                    })
                    .filter(|memory| !query.requires_subject() || memory.subject().is_some())
                    .cloned()
                    .collect())
            })
        }

        fn forget(&self, _scope: MemoryScope, id: MemoryId) -> crate::MemoryStoreFuture<'_, bool> {
            Box::pin(async move {
                self.forgotten.lock().expect("forgotten lock").push(id);
                let mut stored = self.stored.lock().expect("stored lock");
                let before = stored.len();
                stored.retain(|memory| memory.id() != id);
                Ok(stored.len() != before)
            })
        }
    }

    fn model_args(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().cloned().expect("参数应是对象")
    }

    /// 模型工具参数 → Core 记忆请求：这是**不可信输入**的收口，所以白名单与边界钉在 Core。
    ///
    /// 为什么放 Core：类别白名单是 Core 的记忆语义。以前它在宿主里，第二个宿主必须原样抄
    /// 一遍——抄的时候漏一种类别不会报错，只会安静地少一类（和"群里作用域"是同一类失败）。
    #[test]
    fn memory_requests_parse_the_documented_shape_and_default_values() {
        // `importance` **不在线上契约里**：模型给的是内容，记多重由 Core 判。
        // 多写这个键被当成未知键忽略，而不是"按模型说的算"。
        let request = MemoryRequest::from_arguments(&model_args(serde_json::json!({
            "content": " 她不吃香菜 ",
            "kind": "preference",
            "importance": 80
        })))
        .expect("应能解析");
        assert_eq!(request.content(), "她不吃香菜");
        assert_eq!(request.kind(), MemoryKind::Preference);
        assert_eq!(request.subject(), None, "非 profile 不带 subject");

        let default = MemoryRequest::from_arguments(&model_args(
            serde_json::json!({"content": "他养了一只叫团子的猫"}),
        ))
        .expect("应能解析");
        assert_eq!(default.kind(), MemoryKind::Fact, "缺省是事实");
    }

    /// **模型想记，而 Core 判不值得记，就不记。**
    ///
    /// 这是"Core 拥有记忆编码的决策权"最直接的一条：内容由模型组织，要不要留、
    /// 留多重由 Core 的编码判据说。不是"按模型说的算"，也不是"按某个默认值算"。
    #[test]
    fn the_model_proposes_content_and_core_decides_whether_it_is_kept() {
        let request = MemoryRequest::from_arguments(&model_args(serde_json::json!({
            "content": "他随口说了一句今天天气不错",
            "kind": "event"
        })))
        .expect("应能解析");
        let scope = MemoryScope::Global;
        let tuning = EncodingTuning::default();

        // 平铺直叙：Core 判不值得记 → 不写。
        let dull = EncodingStrength::compute(
            EncodingEvidence {
                attention: 0.2,
                relevance: 0.2,
                ..EncodingEvidence::default()
            },
            tuning,
        );
        assert!(
            request
                .encoded_draft(scope, Utc::now(), dull)
                .expect("valid draft")
                .is_none(),
            "Core 判不值得记时，模型提的内容不该落库"
        );

        // 同一句话，但它是一次有分量的经历 → 记，而且重要度是 Core 算的。
        let weighty = EncodingStrength::compute(
            EncodingEvidence {
                attention: 0.9,
                novelty: 0.9,
                emotional_intensity: 0.9,
                relevance: 0.9,
                prediction_error: 0.9,
                relationship_weight: 0.9,
                repetition: 0,
            },
            tuning,
        );
        let draft = request
            .encoded_draft(scope, Utc::now(), weighty)
            .expect("valid draft")
            .expect("通过的判据必须产出草稿");
        assert_eq!(draft.importance(), weighty.importance());
        assert_eq!(draft.content(), "他随口说了一句今天天气不错");
        assert_eq!(draft.kind(), MemoryKind::Event);
    }

    /// 长期要求：`subject` 只为 profile 保留，且收口到稳定键的字节上界。
    #[test]
    fn profile_requests_carry_a_bounded_subject_and_other_kinds_ignore_it() {
        let request = MemoryRequest::from_arguments(&model_args(serde_json::json!({
            "content": "以后叫我小明",
            "kind": "profile",
            "subject": "  称呼  "
        })))
        .expect("应能解析");
        assert_eq!(request.kind(), MemoryKind::Profile);
        assert_eq!(request.subject(), Some("称呼"), "键要裁掉两端空白");

        // 没给 subject 也合法：那时不覆盖任何旧条目，而不是把所有档案当成同一类互相顶掉。
        let bare = MemoryRequest::from_arguments(&model_args(
            serde_json::json!({"content": "以后叫我小明", "kind": "profile"}),
        ))
        .expect("应能解析");
        assert_eq!(bare.subject(), None);

        // subject 会落成稳定键（限额 64 字节）：截断，而不是让整条记忆被拒。
        let long = MemoryRequest::from_arguments(&model_args(serde_json::json!({
            "content": "以后叫我小明",
            "kind": "profile",
            "subject": "称".repeat(200)
        })))
        .expect("应能解析");
        let subject = long.subject().expect("长 subject 应被截断保留");
        assert!(
            subject.len() <= MAX_MEMORY_SUBJECT_BYTES,
            "subject 必须落在稳定键的限额内，实际 {}",
            subject.len()
        );

        // 非 profile 给了 subject：当没给（不报错——模型多写一个键不该丢整条记忆）。
        let fact = MemoryRequest::from_arguments(&model_args(serde_json::json!({
            "content": "他养了一只叫团子的猫",
            "kind": "fact",
            "subject": "称呼"
        })))
        .expect("应能解析");
        assert_eq!(fact.subject(), None);
    }

    /// 坏参数要给回**明确错误**（模型看得到回执，下次才知道怎么改），而不是猜一个值。
    #[test]
    fn memory_requests_reject_or_clamp_untrusted_arguments() {
        for arguments in [
            serde_json::json!({}),
            serde_json::json!({"content": "   "}),
            serde_json::json!({"content": 42}),
        ] {
            assert_eq!(
                MemoryRequest::from_arguments(&model_args(arguments)).unwrap_err(),
                MemoryRequestError::EmptyContent,
                "空正文或非字符串正文必须报错"
            );
        }

        let unknown = MemoryRequest::from_arguments(&model_args(
            serde_json::json!({"content": "x", "kind": "rumor"}),
        ))
        .expect_err("未知 kind 必须报错而不是猜一个");
        assert!(
            unknown
                .to_string()
                .contains("fact / preference / event / profile"),
            "{unknown}"
        );

        // 模型写什么类型的 importance 都不再影响结果——这个键根本不在契约里。
        for importance in [
            serde_json::json!(250),
            serde_json::json!(-5),
            serde_json::json!("很高"),
            serde_json::json!(null),
        ] {
            let parsed = MemoryRequest::from_arguments(&model_args(
                serde_json::json!({"content": "x", "importance": importance}),
            ))
            .expect("importance 不再参与解析，任何取值都不该让整条记忆丢掉");
            assert_eq!(parsed.content(), "x");
        }

        // 正文按字符收口（不劈开多字节字符）。
        let long = "长".repeat(MAX_MEMORY_REQUEST_CONTENT_CHARS + 500);
        let bounded =
            MemoryRequest::from_arguments(&model_args(serde_json::json!({ "content": long })))
                .expect("应能解析");
        assert_eq!(
            bounded.content().chars().count(),
            MAX_MEMORY_REQUEST_CONTENT_CHARS
        );
    }

    /// 长期要求的形状由 Core 定：作用域是**人**、类别是 profile、重要度不可低于保护阈值。
    ///
    /// 作用域必须是人不只是风格问题：宿主按**投递目标**决定作用域（群 → 会话），而档案块读的
    /// 是人作用域——群里说的"以后叫我小明"因此永远进不了档案。这条规则属于 Core，就不能让每个
    /// 宿主自己记得。
    #[tokio::test]
    async fn standing_requirements_are_person_scoped_and_protected() {
        let store = RecordingMemoryStore::default();
        let person = PersonId::new();
        let written =
            remember_standing_requirement(&store, person, "称呼", "他让我以后叫他小明", Utc::now())
                .await
                .expect("应能写下这条长期要求");

        assert_eq!(written.scope(), MemoryScope::Person(person));
        assert_eq!(written.kind(), MemoryKind::Profile);
        assert_eq!(written.subject(), Some("称呼"));
        assert!(
            written.importance() >= MEMORY_PROTECTED_IMPORTANCE,
            "低于保护阈值的长期要求会随保留期消失"
        );
    }

    /// **只有带 subject 的 profile 才算"他要求的"**：旧画像/会话摘要也是 profile 行。
    ///
    /// 这条挡的是"必须一直遵守"那一段被别的东西污染：迁移过来的旧人物画像重要度 80
    /// （高于保护阈值），排在真正的长期要求前面；宿主写的会话摘要同样没有 subject。
    /// 它们该留在库里当背景，但不该被当成命令每轮摆在她面前。
    #[tokio::test]
    async fn only_subject_keyed_profiles_are_standing_requirements() {
        let store = RecordingMemoryStore::default();
        let person = PersonId::new();
        let scope = MemoryScope::Person(person);
        let legacy = store
            .remember(
                &MemoryDraft::new(scope, MemoryKind::Profile, "旧人物画像", Utc::now())
                    .expect("valid draft")
                    .with_importance(80)
                    .expect("valid importance"),
            )
            .await
            .expect("旧画像");
        let requirement =
            remember_standing_requirement(&store, person, "称呼", "他让我以后叫他小明", Utc::now())
                .await
                .expect("长期要求");

        let facts = store
            .recall(&MemoryQuery::profile(scope, MAX_PERSON_PROFILE_FACTS))
            .await
            .expect("应能取档案");
        assert_eq!(
            facts.iter().map(|memory| memory.id()).collect::<Vec<_>>(),
            vec![requirement.id()],
            "没有 subject 的 profile 行不该进档案"
        );

        // 它仍然在库里、仍然能被普通回忆找到——只是不再冒充"他要求的"。
        let ordinary = store
            .recall(&MemoryQuery::new_truncating(scope, "", 32))
            .await
            .expect("应能普通回忆");
        assert!(
            ordinary.iter().any(|memory| memory.id() == legacy.id()),
            "旧画像该留在库里当背景"
        );
    }

    /// 同一个 subject 只留最新一条：他改主意时旧的那条作废；别的 subject 一条都不动。
    #[tokio::test]
    async fn a_standing_requirement_replaces_the_older_one_for_the_same_subject() {
        let store = RecordingMemoryStore::default();
        let person = PersonId::new();
        let first =
            remember_standing_requirement(&store, person, "称呼", "他让我以后叫他小明", Utc::now())
                .await
                .expect("第一条");
        let other = remember_standing_requirement(
            &store,
            person,
            "群聊禁忌",
            "别在群里提他的工作",
            Utc::now(),
        )
        .await
        .expect("另一类");
        let second = remember_standing_requirement(
            &store,
            person,
            "称呼",
            "他改主意了，叫他小刚",
            Utc::now(),
        )
        .await
        .expect("改口");

        let remaining = store.stored();
        assert!(
            !remaining.iter().any(|memory| memory.id() == first.id()),
            "同一 subject 的旧条目应当作废"
        );
        assert!(remaining.iter().any(|memory| memory.id() == second.id()));
        assert!(
            remaining.iter().any(|memory| memory.id() == other.id()),
            "别的 subject 不该被牵连"
        );
        assert_eq!(store.forgotten(), vec![first.id()]);
    }

    /// 档案块的形状归 Core：每条一行、有界、最多 [`MAX_PERSON_PROFILE_FACTS`] 条。
    ///
    /// 它是**每轮都要付的上下文成本**，所以钉死；提示词的措辞仍然归宿主。
    #[test]
    fn profile_lines_are_bounded_and_line_wise() {
        assert!(profile_lines(&[]).is_empty());

        let scope = MemoryScope::Person(PersonId::new());
        let memory = |content: &str| {
            let draft = MemoryDraft::new(scope, MemoryKind::Profile, content, Utc::now())
                .expect("valid draft");
            Memory::from_draft(MemoryId::new(), &draft, Utc::now()).expect("valid memory")
        };
        let mut profile = (0..MAX_PERSON_PROFILE_FACTS + 3)
            .map(|index| memory(&format!("第 {index} 条")))
            .collect::<Vec<_>>();
        profile.push(memory(&"长".repeat(MAX_PERSON_PROFILE_LINE_CHARS + 50)));
        profile.push(memory("带\n换行\r的\n事实"));

        let lines = profile_lines(&profile);
        assert_eq!(
            lines.len(),
            MAX_PERSON_PROFILE_FACTS,
            "条数上限就是它的价钱"
        );
        assert!(
            lines
                .iter()
                .all(|line| line.chars().count() <= MAX_PERSON_PROFILE_LINE_CHARS),
            "每条必须有界"
        );
        assert!(
            lines
                .iter()
                .all(|line| !line.contains('\n') && !line.contains('\r')),
            "换行必须压平，否则一条事实会占好几行、把别的挤出去"
        );
    }

    /// subject 是**稳定键**：非空、无 NUL、有界；旧的状态文档里没有它也必须能读回来。
    #[test]
    fn subjects_are_bounded_and_older_documents_still_read() {
        let scope = MemoryScope::Person(PersonId::new());
        let draft = || MemoryDraft::new(scope, MemoryKind::Profile, "他让我叫他小明", Utc::now());
        assert_eq!(
            draft().unwrap().with_subject("   ").unwrap_err(),
            MemoryValidationError::EmptySubject
        );
        assert_eq!(
            draft()
                .unwrap()
                .with_subject("称".repeat(MAX_MEMORY_SUBJECT_BYTES))
                .unwrap_err(),
            MemoryValidationError::SubjectTooLong {
                length: MAX_MEMORY_SUBJECT_BYTES * 3,
                maximum: MAX_MEMORY_SUBJECT_BYTES,
            }
        );
        assert_eq!(
            draft().unwrap().with_subject("称\0呼").unwrap_err(),
            MemoryValidationError::SubjectContainsNul
        );
        assert_eq!(
            draft()
                .unwrap()
                .with_subject(" 称呼 ")
                .expect("应能收口")
                .subject(),
            Some("称呼"),
            "两端空白要裁掉：它是键，不是散文"
        );

        // 落盘兼容：2026-09-17 之前写下的 `Memory` 文档里没有 `subject` 字段。
        let mut legacy = serde_json::to_value(
            Memory::from_draft(MemoryId::new(), &draft().unwrap(), Utc::now()).expect("valid"),
        )
        .expect("serialize");
        legacy.as_object_mut().expect("object").remove("subject");
        let decoded: Memory = serde_json::from_value(legacy).expect("旧文档必须读得回来");
        assert_eq!(decoded.subject(), None);
    }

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
        assert!(
            profile.requires_subject(),
            "档案这一类是'带 subject 的档案'：旧画像/会话摘要也是 profile 行，但不是他要求的"
        );

        // 普通回忆不受影响：类别不限、文本照旧。
        let ordinary = MemoryQuery::new_truncating(scope, "在吗", 32);
        assert!(ordinary.kinds().is_empty(), "普通回忆不按类别过滤");
        assert!(
            !ordinary.requires_subject(),
            "普通回忆不该被 subject 谓词限制"
        );
        assert_eq!(ordinary.text(), "在吗");
    }

    /// 类别过滤是**查询的一部分**，不是召回之后的筛选（审计 A8）。
    #[test]
    fn recall_can_be_scoped_to_kinds() {
        let scope = MemoryScope::Global;
        let query = MemoryQuery::new_truncating(scope, "在吗", 8).with_kinds([
            MemoryKind::Preference,
            MemoryKind::Fact,
            MemoryKind::Preference,
        ]);
        assert_eq!(
            query.kinds(),
            [MemoryKind::Preference, MemoryKind::Fact],
            "重复的类别只留一份，顺序保持调用方给的顺序"
        );
        // 空迭代器 = 不限，不是"什么都不要"。
        assert!(
            MemoryQuery::new_truncating(scope, "在吗", 8)
                .with_kinds([])
                .kinds()
                .is_empty()
        );
        // 档案查询的 subject 谓词不会被类别写入口清掉。
        let profile = MemoryQuery::profile(scope, 4).with_kinds([MemoryKind::Profile]);
        assert!(profile.requires_subject());
        assert_eq!(profile.kinds(), [MemoryKind::Profile]);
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

    #[test]
    fn lexical_only_recall_is_opt_in() {
        let query = MemoryQuery::new_truncating(MemoryScope::Global, "议程", 8);
        assert!(!query.lexical_only());
        assert!(query.with_lexical_only().lexical_only());
    }

    #[test]
    fn retrieval_speakers_stay_structured_and_off_the_query_text() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(1));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(2));
        let query = MemoryQuery::new_truncating(MemoryScope::Global, "差一点", 8)
            .with_speakers([alice, bob, alice]);
        assert_eq!(query.text(), "差一点");
        assert_eq!(query.speakers(), &[alice, bob]);
        assert!(!query.text().contains("speaker"));
        assert!(!query.text().contains(&alice.to_string()));
    }

    /// 编码强度必须**分辨得出**"值得记"与"不值得记"，而不是把所有事情
    /// 一律收下——那正是这条判据存在的理由。
    ///
    /// 三档对照讲的是同一件事：**决定她记不记得住的不是"发生了什么"，
    /// 而是"这件事对她意味着什么"。**
    #[test]
    fn encoding_is_decided_by_what_it_means_to_her() {
        let tuning = EncodingTuning::default();

        // 群里一句没点她名的闲话：注意到了，但仅此而已。
        let ambient = EncodingEvidence {
            attention: 0.2,
            novelty: 0.0,
            emotional_intensity: 0.0,
            relevance: 0.15,
            prediction_error: 0.0,
            relationship_weight: 0.2,
            repetition: 0,
        };
        // 一个陌生人平平常常地跟她打了个招呼。
        let stranger = EncodingEvidence {
            attention: 0.7,
            novelty: 0.0,
            emotional_intensity: 0.0,
            relevance: 0.9,
            prediction_error: 0.0,
            relationship_weight: 0.2,
            repetition: 0,
        };
        // 同一句话，来自一个她在意的人。
        let close = EncodingEvidence {
            attention: 0.9,
            relationship_weight: 1.0,
            ..stranger
        };
        // 她等了一整天的人回来了，而且现实与预期差得很远。
        let surprising = EncodingEvidence {
            novelty: 0.9,
            emotional_intensity: 0.9,
            prediction_error: 0.9,
            ..close
        };

        let ambient = EncodingStrength::compute(ambient, tuning);
        let stranger = EncodingStrength::compute(stranger, tuning);
        let close = EncodingStrength::compute(close, tuning);
        let surprising = EncodingStrength::compute(surprising, tuning);

        assert!(!ambient.admits(), "旁听的闲话不该成为记忆");
        assert!(
            !stranger.admits(),
            "陌生人一句平常的问候还不构成记忆（strength={}）",
            stranger.strength()
        );
        assert!(
            close.admits(),
            "同样一句问候，来自她在意的人就该被记住（strength={}）",
            close.strength()
        );
        assert!(surprising.admits());
        assert!(surprising.importance() > close.importance());
        assert!(close.importance() > stranger.importance());
    }

    /// 重复的事不该被反复记成新的一条。
    #[test]
    fn repetition_makes_an_experience_less_worth_encoding() {
        let tuning = EncodingTuning::default();
        let base = EncodingEvidence {
            attention: 0.8,
            novelty: 0.9,
            emotional_intensity: 0.5,
            relevance: 0.8,
            prediction_error: 0.2,
            relationship_weight: 0.6,
            repetition: 0,
        };
        let first = EncodingStrength::compute(base, tuning);
        let fourth = EncodingStrength::compute(
            EncodingEvidence {
                repetition: 4,
                ..base
            },
            tuning,
        );
        assert!(first.admits());
        assert!(fourth.strength() < first.strength());
        assert!(
            !fourth.admits(),
            "同一件事说到第五遍不该再单独记一条（strength={}）",
            fourth.strength()
        );
    }

    /// 被否决的经历不会产出草稿；通过的才带上 Core 算的重要度。
    #[test]
    fn only_admitted_experiences_produce_a_draft() {
        let tuning = EncodingTuning::default();
        let draft = MemoryDraft::new(
            MemoryScope::Global,
            MemoryKind::Event,
            "她在门口站了很久",
            Utc::now(),
        )
        .expect("valid draft");
        let rejected = EncodingStrength::rejected(tuning);
        assert!(
            rejected
                .apply(draft.clone())
                .expect("apply never fails on a valid draft")
                .is_none()
        );

        let admitted = EncodingStrength::compute(
            EncodingEvidence {
                attention: 0.9,
                novelty: 0.9,
                emotional_intensity: 0.9,
                relevance: 0.9,
                prediction_error: 0.9,
                relationship_weight: 0.9,
                repetition: 0,
            },
            tuning,
        );
        let applied = admitted
            .apply(draft)
            .expect("apply never fails on a valid draft")
            .expect("通过的判据必须产出草稿");
        assert_eq!(applied.importance(), admitted.importance());
        assert!(applied.importance() > 0);
    }

    /// 判据表必须自洽：权重归一、重要度区间不反、越界要被拒。
    #[test]
    fn encoding_tuning_is_validated_instead_of_trusted() {
        assert!(EncodingTuning::default().validate().is_ok());
        assert!(matches!(
            EncodingTuning {
                attention: 0.9,
                ..EncodingTuning::default()
            }
            .validate(),
            Err(EncodingTuningError::WeightsNotNormalized)
        ));
        assert!(matches!(
            EncodingTuning {
                min_importance: 90,
                max_importance: 10,
                ..EncodingTuning::default()
            }
            .validate(),
            Err(EncodingTuningError::ImportanceRangeInverted)
        ));
        assert!(matches!(
            EncodingTuning {
                encoding_threshold: f32::NAN,
                ..EncodingTuning::default()
            }
            .validate(),
            Err(EncodingTuningError::OutOfRange { .. })
        ));
    }
}
