//! Platform-neutral "unfinished business" (open loop) domain types.
//!
//! **它不是记忆条目**："前瞻记忆"这个旧称容易让人以为它属于 `crate::Memory`，
//! 实际上它只影响 attention / 表达 / 召回，不进"她记得什么"。
//!
//! An open loop is an internal future attention point.  It is deliberately
//! separate from reminders: a reminder is a user-mandated delivery task,
//! while an open loop only creates a future observation for the Core.
//!
//! **它是四种"未来 / 过去"的东西之一**：OpenLoop 是"我已经开始、但还没做完的
//! 事"——重点在**它现在仍占着认知资源**，而不是"我预测什么会发生"（那是
//! [`crate::executive::Expectation`]）、也不是"我希望达到什么"（那是
//! [`crate::Goal`]）。四者界线见 crate 文档的「四种"未来 / 过去"的东西，不要混」。
//!
//! 两条它自己的红线：
//!
//! - **未结之事不等于必须回复。** 它最多把一条事件的知觉抬到 `Attend`
//!   （见 [`OpenLoop::lifecycle_at`] 的产物如何被消费），永远不会抬到
//!   `MustHandle`——那一路是"这话是冲她说的"独占的。
//! - **它不是记忆条目。** 它影响 attention / 表达 / 召回，但不进"她记得什么"；
//!   做完了才可能变成一条记忆。

use crate::identity::{MessageId, OpenLoopId, Owner};
use crate::motivation::goal::{Goal, GoalKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;

pub const MAX_OPEN_LOOP_SUMMARY_BYTES: usize = 4 * 1_024;
pub const MAX_OPEN_LOOP_SUMMARY_CHARS: usize = 1_024;
pub const MAX_OPEN_LOOP_DEDUPE_KEY_BYTES: usize = 512;
pub const MAX_OPEN_LOOP_SALIENCE: u8 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenLoopKind {
    FollowUp,
    AwaitingOutcome,
    FutureEvent,
    Promise,
    PendingQuestion,
}

impl OpenLoopKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowUp => "follow_up",
            Self::AwaitingOutcome => "awaiting_outcome",
            Self::FutureEvent => "future_event",
            Self::Promise => "promise",
            Self::PendingQuestion => "pending_question",
        }
    }
}

impl fmt::Display for OpenLoopKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for OpenLoopKind {
    type Err = OpenLoopValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "follow_up" => Ok(Self::FollowUp),
            "awaiting_outcome" => Ok(Self::AwaitingOutcome),
            "future_event" => Ok(Self::FutureEvent),
            "promise" => Ok(Self::Promise),
            "pending_question" => Ok(Self::PendingQuestion),
            _ => Err(Self::Err::UnknownKind {
                value: value.to_owned(),
            }),
        }
    }
}

/// 一次 `defer` 的结果（判据在 [`OpenLoop::deferred`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferOutcome {
    /// 重新打开：清掉认领时间，状态回到 `Open`，按新的 `due_at` 再排一次。
    Reopened,
    /// 它已经过期了：**不复活**，如实标成 `Expired`。
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenLoopStatus {
    Open,
    Triggered,
    Resolved,
    Expired,
    Cancelled,
}

impl OpenLoopStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Triggered => "triggered",
            Self::Resolved => "resolved",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Resolved | Self::Expired | Self::Cancelled)
    }
}

/// 未结之事把知觉抬起来所需要的激活度。
///
/// 它管的是"这件事此刻是否真的抓她"：`activation` 把到点、词面相关、等了多久、
/// 她给这件事的显著度合成一个数，这一条就是"够重了"的下限。这样"她手上有一堆事"
/// 本身不会让每条群聊都进规划——还得这一轮的话真去勾它，或者它本来就到点了。
pub const ATTENTION_ESCALATION_ACTIVATION: f32 = 0.6;

/// 被抬起来的那一档的显著性，与 [`crate::attention`] 里 `Attend` 的取值一致。
const ESCALATED_ATTENTION_SALIENCE: u8 = 70;

/// **未结之事把这一轮的知觉抬一档。**
///
/// 用途只有一条：一条本身不够扎眼的消息，如果跟她手上某件没做完的事有关，
/// 不该在注意力闸门处被丢掉。这是"未完成的事会提高 attention"的落点。
///
/// 判据是两条腿，满足一条即可，**两条都要求这件事此刻确实抓她**
/// （`activation >= ` [`ATTENTION_ESCALATION_ACTIVATION`]）：
///
/// - **到点了**：她本来就该开口提这件事；
/// - **这一轮的话正说到它**（`topical > 0.0`，判据与 `mind` 里"问的是不是同一件事"
///   同源）：别人把话头递到了这件事上。
///
/// 只有"到点"那一条腿是不够的——**没有截止时间的未结之事永远不会 `due`**
/// （`due_at` 为空时 `activation_of` 里 `due` 为假），而"辞职那件事后来怎么样了"
/// 这类事恰恰大多没有截止时间。少掉第二条腿，它们就永远抬不起知觉，正好在最该
/// 被想起来的时候被丢掉。
///
/// 三条不许越过的界线：
///
/// - **只抬不压**：本来就已经 `Attend` / `MustHandle` 的原样返回。
/// - **最多抬到 `Attend`**：永远不会产出 `MustHandle`。"她有件没做完的事"不是
///   "这话是冲她说的"，把它升格成必须处理，等于让任何一条提到旧事的群聊都
///   逼她开口。
/// - **光有词面重合也不算**：`topical` 只要求"沾到边"，真正的闸门是那个激活度
///   下限。词面判据本身很粗（"他答应今晚回话"与"今晚吃什么"就有 0.33），单靠它
///   会让每条带"今晚"的群聊都进规划；合成之后，要么这话几乎就是在说它、要么
///   它已经在她脑子里挂了几小时、要么它到点了。
#[must_use]
pub fn escalate_attention(
    base: crate::perception::attention::AttentionResult,
    activations: &[OpenLoopActivation],
) -> crate::perception::attention::AttentionResult {
    use crate::perception::attention::{AttentionDisposition, AttentionReason};
    if !matches!(
        base.disposition,
        AttentionDisposition::Ignore | AttentionDisposition::ObserveOnly
    ) {
        return base;
    }
    let unfinished = activations.iter().any(|activation| {
        activation.activation() >= ATTENTION_ESCALATION_ACTIVATION
            && (activation.due() || activation.topical() > 0.0)
    });
    if !unfinished {
        return base;
    }
    crate::perception::attention::AttentionResult {
        disposition: AttentionDisposition::Attend,
        reason: AttentionReason::RelevantEvent,
        salience: base.salience.max(ESCALATED_ATTENTION_SALIENCE),
    }
}

/// 一件未结之事的**生命周期阶段**（[`OpenLoop::lifecycle_at`] 的产物）。
///
/// 它把"这件事现在算哪一段"说清楚，好让 attention / 表达 / 召回各自按阶段取用，
/// 而不是各自去解释 `status` 加 `due_at` 的组合。**它不是持久化状态**：
/// 落库的仍然只有 [`OpenLoopStatus`] 那五个值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenLoopLifecycle {
    /// 到点了（或本就没有时点），现在占着认知资源。
    Active,
    /// 在等一个尚未到来的时点。
    Waiting,
    /// 了结了。
    Completed,
    /// 她（或宿主）主动放弃。
    Abandoned,
    /// 错过了，且不再复活。
    Expired,
}

impl OpenLoopLifecycle {
    /// 还在跑吗（
    /// [`Active`](Self::Active) 或 [`Waiting`](Self::Waiting)）。
    #[must_use]
    pub const fn is_unfinished(self) -> bool {
        matches!(self, Self::Active | Self::Waiting)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Abandoned => "abandoned",
            Self::Expired => "expired",
        }
    }
}

impl fmt::Display for OpenLoopStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for OpenLoopStatus {
    type Err = OpenLoopValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "open" => Ok(Self::Open),
            "triggered" => Ok(Self::Triggered),
            "resolved" => Ok(Self::Resolved),
            "expired" => Ok(Self::Expired),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(Self::Err::UnknownStatus {
                value: value.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OpenLoopValidationError {
    #[error("open-loop summary must not be empty")]
    EmptySummary,
    #[error("open-loop summary is {length} bytes, above maximum {maximum}")]
    SummaryTooLong { length: usize, maximum: usize },
    #[error("open-loop summary is {length} characters, above maximum {maximum}")]
    SummaryTooManyCharacters { length: usize, maximum: usize },
    #[error("open-loop summary must not contain NUL")]
    SummaryContainsNul,
    #[error("open-loop dedupe key is {length} bytes, above maximum {maximum}")]
    DedupeKeyTooLong { length: usize, maximum: usize },
    #[error("open-loop dedupe key must not contain NUL")]
    DedupeKeyContainsNul,
    #[error("open-loop dedupe key must not be empty")]
    EmptyDedupeKey,
    #[error("open-loop salience {value} is above maximum {maximum}")]
    SalienceTooLarge { value: u8, maximum: u8 },
    #[error("open-loop expiry must be at or after its due time")]
    ExpiryBeforeDue,
    #[error("unknown open-loop kind `{value}`")]
    UnknownKind { value: String },
    #[error("unknown open-loop status `{value}`")]
    UnknownStatus { value: String },
    #[error("invalid open-loop status transition from {from} to {to}")]
    InvalidTransition {
        from: OpenLoopStatus,
        to: OpenLoopStatus,
    },
    #[error("open-loop persisted state is inconsistent for status {status}: {reason}")]
    InvalidPersistedState {
        status: OpenLoopStatus,
        reason: &'static str,
    },
    #[error("open-loop version exhausted")]
    VersionExhausted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenLoopDraft {
    owner: Owner,
    kind: OpenLoopKind,
    summary: String,
    source_message_id: Option<MessageId>,
    due_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    salience: u8,
    dedupe_key: Option<String>,
}

impl OpenLoopDraft {
    pub fn new(
        owner: Owner,
        kind: OpenLoopKind,
        summary: impl Into<String>,
    ) -> Result<Self, OpenLoopValidationError> {
        let summary = validate_summary(summary.into())?;
        Ok(Self {
            owner,
            kind,
            summary,
            source_message_id: None,
            due_at: None,
            expires_at: None,
            salience: 50,
            dedupe_key: None,
        })
    }

    #[must_use]
    pub const fn owner(&self) -> Owner {
        self.owner
    }

    #[must_use]
    pub const fn kind(&self) -> OpenLoopKind {
        self.kind
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    #[must_use]
    pub const fn source_message_id(&self) -> Option<MessageId> {
        self.source_message_id
    }

    #[must_use]
    pub const fn due_at(&self) -> Option<DateTime<Utc>> {
        self.due_at
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.expires_at
    }

    #[must_use]
    pub const fn salience(&self) -> u8 {
        self.salience
    }

    #[must_use]
    pub fn dedupe_key(&self) -> Option<&str> {
        self.dedupe_key.as_deref()
    }

    #[must_use]
    pub fn with_source_message_id(mut self, source_message_id: Option<MessageId>) -> Self {
        self.source_message_id = source_message_id;
        self
    }

    #[must_use]
    pub fn with_due_at(mut self, due_at: Option<DateTime<Utc>>) -> Self {
        self.due_at = due_at;
        self
    }

    #[must_use]
    pub fn with_expires_at(mut self, expires_at: Option<DateTime<Utc>>) -> Self {
        self.expires_at = expires_at;
        self
    }

    pub fn with_salience(mut self, salience: u8) -> Result<Self, OpenLoopValidationError> {
        if salience > MAX_OPEN_LOOP_SALIENCE {
            return Err(OpenLoopValidationError::SalienceTooLarge {
                value: salience,
                maximum: MAX_OPEN_LOOP_SALIENCE,
            });
        }
        self.salience = salience;
        Ok(self)
    }

    pub fn with_dedupe_key(
        mut self,
        dedupe_key: Option<String>,
    ) -> Result<Self, OpenLoopValidationError> {
        self.dedupe_key = dedupe_key.map(validate_dedupe_key).transpose()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), OpenLoopValidationError> {
        let _ = validate_summary(self.summary.clone())?;
        if let Some(key) = &self.dedupe_key {
            validate_dedupe_key(key.clone())?;
        }
        if self.salience > MAX_OPEN_LOOP_SALIENCE {
            return Err(OpenLoopValidationError::SalienceTooLarge {
                value: self.salience,
                maximum: MAX_OPEN_LOOP_SALIENCE,
            });
        }
        if let (Some(due_at), Some(expires_at)) = (self.due_at, self.expires_at)
            && expires_at < due_at
        {
            return Err(OpenLoopValidationError::ExpiryBeforeDue);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenLoop {
    id: OpenLoopId,
    owner: Owner,
    kind: OpenLoopKind,
    summary: String,
    source_message_id: Option<MessageId>,
    due_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    salience: u8,
    status: OpenLoopStatus,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    resolved_at: Option<DateTime<Utc>>,
    triggered_at: Option<DateTime<Utc>>,
    version: u64,
    dedupe_key: Option<String>,
}

impl OpenLoop {
    /// Creates a new open item with the default draft options.
    pub fn new(
        id: OpenLoopId,
        owner: Owner,
        kind: OpenLoopKind,
        summary: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<Self, OpenLoopValidationError> {
        Self::from_draft(id, &OpenLoopDraft::new(owner, kind, summary)?, now)
    }

    pub fn from_draft(
        id: OpenLoopId,
        draft: &OpenLoopDraft,
        now: DateTime<Utc>,
    ) -> Result<Self, OpenLoopValidationError> {
        draft.validate()?;
        Ok(Self {
            id,
            owner: draft.owner,
            kind: draft.kind,
            summary: draft.summary.clone(),
            source_message_id: draft.source_message_id,
            due_at: draft.due_at,
            expires_at: draft.expires_at,
            salience: draft.salience,
            status: OpenLoopStatus::Open,
            created_at: now,
            updated_at: now,
            resolved_at: None,
            triggered_at: None,
            version: 0,
            dedupe_key: draft.dedupe_key.clone(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        id: OpenLoopId,
        owner: Owner,
        kind: OpenLoopKind,
        summary: impl Into<String>,
        source_message_id: Option<MessageId>,
        due_at: Option<DateTime<Utc>>,
        expires_at: Option<DateTime<Utc>>,
        salience: u8,
        status: OpenLoopStatus,
        created_at: DateTime<Utc>,
        updated_at: DateTime<Utc>,
        resolved_at: Option<DateTime<Utc>>,
        triggered_at: Option<DateTime<Utc>>,
        version: u64,
        dedupe_key: Option<String>,
    ) -> Result<Self, OpenLoopValidationError> {
        let draft = OpenLoopDraft::new(owner, kind, summary)?
            .with_source_message_id(source_message_id)
            .with_due_at(due_at)
            .with_expires_at(expires_at)
            .with_dedupe_key(dedupe_key)?
            .with_salience(salience)?;
        match status {
            OpenLoopStatus::Open if resolved_at.is_some() || triggered_at.is_some() => {
                return Err(OpenLoopValidationError::InvalidPersistedState {
                    status,
                    reason: "open loops cannot have terminal or lease timestamps",
                });
            }
            OpenLoopStatus::Triggered if resolved_at.is_some() || triggered_at.is_none() => {
                return Err(OpenLoopValidationError::InvalidPersistedState {
                    status,
                    reason: "triggered loops require a lease timestamp and no resolved timestamp",
                });
            }
            status if status.is_terminal() && resolved_at.is_none() => {
                return Err(OpenLoopValidationError::InvalidPersistedState {
                    status,
                    reason: "terminal loops require a resolved timestamp",
                });
            }
            status if status.is_terminal() && triggered_at.is_some() => {
                return Err(OpenLoopValidationError::InvalidPersistedState {
                    status,
                    reason: "terminal loops cannot retain a lease timestamp",
                });
            }
            _ => {}
        }
        Ok(Self {
            id,
            owner: draft.owner,
            kind: draft.kind,
            summary: draft.summary,
            source_message_id: draft.source_message_id,
            due_at: draft.due_at,
            expires_at: draft.expires_at,
            salience: draft.salience,
            status,
            created_at,
            updated_at,
            resolved_at,
            triggered_at,
            version,
            dedupe_key: draft.dedupe_key,
        })
    }

    #[must_use]
    pub const fn id(&self) -> OpenLoopId {
        self.id
    }

    #[must_use]
    pub const fn owner(&self) -> Owner {
        self.owner
    }

    #[must_use]
    pub const fn kind(&self) -> OpenLoopKind {
        self.kind
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    #[must_use]
    pub const fn source_message_id(&self) -> Option<MessageId> {
        self.source_message_id
    }

    #[must_use]
    pub const fn due_at(&self) -> Option<DateTime<Utc>> {
        self.due_at
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.expires_at
    }

    #[must_use]
    pub const fn salience(&self) -> u8 {
        self.salience
    }

    #[must_use]
    pub const fn status(&self) -> OpenLoopStatus {
        self.status
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    #[must_use]
    pub const fn resolved_at(&self) -> Option<DateTime<Utc>> {
        self.resolved_at
    }

    #[must_use]
    pub const fn triggered_at(&self) -> Option<DateTime<Utc>> {
        self.triggered_at
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub fn dedupe_key(&self) -> Option<&str> {
        self.dedupe_key.as_deref()
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(
            self.status,
            OpenLoopStatus::Open | OpenLoopStatus::Triggered
        )
    }

    /// **推迟（defer）的判据**：一件未结之事被推迟到某个时间点会发生什么。
    ///
    /// 这是 Core 的领域规则——"已经错过的未结之事不能被复活"——但以前它写在**每个 store** 里
    /// （Postgres 一份、CLI 一份，逐字重复）。漏掉"已过期"那一条的 store 会把错过的承诺重新打开
    /// 并让它再次触发：她会去办一件早就错过的事。
    ///
    /// store 只负责 I/O：拿到行（行锁在手）→ 调这里 → 按结果写回。
    pub fn deferred(
        &self,
        due_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<DeferOutcome, OpenLoopValidationError> {
        if self.status.is_terminal() {
            return Err(OpenLoopValidationError::InvalidTransition {
                from: self.status,
                to: OpenLoopStatus::Open,
            });
        }
        if self.is_expired_at(now) {
            return Ok(DeferOutcome::Expired);
        }
        if let (Some(due_at), Some(expires_at)) = (due_at, self.expires_at)
            && expires_at < due_at
        {
            return Err(OpenLoopValidationError::ExpiryBeforeDue);
        }
        Ok(DeferOutcome::Reopened)
    }

    /// **卡住的认领（stale claim）怎么收**：`None` 表示它不卡（还没到租约，或已经不在触发态）。
    ///
    /// 与 [`Self::deferred`] 同一个道理：这条规则以前在每个 store 里各写一遍。
    #[must_use]
    pub fn stale_recovery(
        &self,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
    ) -> Option<OpenLoopStatus> {
        if self.status != OpenLoopStatus::Triggered {
            return None;
        }
        if self
            .triggered_at
            .is_none_or(|triggered_at| triggered_at > stale_before)
        {
            return None;
        }
        Some(if self.is_expired_at(now) {
            OpenLoopStatus::Expired
        } else {
            OpenLoopStatus::Open
        })
    }

    /// **这件未结之事现在处在生命周期的哪一段。**
    ///
    /// 它是 `(status, due_at, now)` 的一个**投影**，不是第六个持久化状态：库里的
    /// `status` 列只有 `open/triggered/resolved/expired/cancelled` 五个取值（宿主
    /// 那份 DDL 的 CHECK 就是照它写的），再加一个状态要迁移一遍数据。
    ///
    /// 六种语义落成五段，外加一条说明：
    ///
    /// | 语义 | 这里的表达 |
    /// |---|---|
    /// | Created | **不是一个独立阶段**：一件未结之事被记下的那一刻就在跑。落库之前
    /// |         | 的形态是 [`OpenLoopDraft`]，那才是"创建"。硬造一个"已创建但未生效"
    /// |         | 的状态只会让每个读它的人多问一句"那它到底算不算数" |
    /// | Active | 到点了（或本来就没有时点），现在占着认知资源 |
    /// | Waiting | 在等一个**尚未到来**的时点（`defer` 之后就是这一段） |
    /// | Completed | 了结了 |
    /// | Abandoned | 她（或宿主）主动放弃 |
    /// | Expired | 错过了，且不再复活 |
    ///
    /// `Waiting` 与 `Active` 的区别就是 `due_at` 在不在未来——这正是
    /// [`Self::deferred`] 与 `activate_open_loops` 各自读的那个字段，所以这条投影
    /// 与判定用的是同一份真相，不是另写一套。
    #[must_use]
    pub fn lifecycle_at(&self, now: DateTime<Utc>) -> OpenLoopLifecycle {
        match self.status {
            OpenLoopStatus::Resolved => OpenLoopLifecycle::Completed,
            OpenLoopStatus::Cancelled => OpenLoopLifecycle::Abandoned,
            OpenLoopStatus::Expired => OpenLoopLifecycle::Expired,
            OpenLoopStatus::Open | OpenLoopStatus::Triggered => match self.due_at {
                Some(due_at) if due_at > now => OpenLoopLifecycle::Waiting,
                _ => OpenLoopLifecycle::Active,
            },
        }
    }

    /// 还在等她做点什么吗（即"活跃或等待"，未终结）。
    #[must_use]
    pub fn is_unfinished(&self) -> bool {
        !self.status.is_terminal()
    }

    pub fn is_expired_at(&self, now: DateTime<Utc>) -> bool {
        self.is_active() && self.expires_at.is_some_and(|expires_at| expires_at <= now)
    }

    pub fn transition(
        mut self,
        status: OpenLoopStatus,
        now: DateTime<Utc>,
    ) -> Result<Self, OpenLoopValidationError> {
        if self.status != status
            && !matches!(
                (self.status, status),
                (OpenLoopStatus::Open, OpenLoopStatus::Triggered)
                    | (OpenLoopStatus::Open, OpenLoopStatus::Resolved)
                    | (OpenLoopStatus::Open, OpenLoopStatus::Expired)
                    | (OpenLoopStatus::Open, OpenLoopStatus::Cancelled)
                    | (OpenLoopStatus::Triggered, OpenLoopStatus::Open)
                    | (OpenLoopStatus::Triggered, OpenLoopStatus::Resolved)
                    | (OpenLoopStatus::Triggered, OpenLoopStatus::Expired)
                    | (OpenLoopStatus::Triggered, OpenLoopStatus::Cancelled)
            )
        {
            return Err(OpenLoopValidationError::InvalidTransition {
                from: self.status,
                to: status,
            });
        }
        self.status = status;
        self.updated_at = now;
        if status == OpenLoopStatus::Triggered {
            self.triggered_at = Some(now);
        } else {
            self.triggered_at = None;
        }
        if status.is_terminal() {
            self.resolved_at = Some(now);
        } else {
            self.resolved_at = None;
        }
        self.version = self
            .version
            .checked_add(1)
            .ok_or(OpenLoopValidationError::VersionExhausted)?;
        Ok(self)
    }
}

/// 一次判定里最多带回几条被激活的未结之事。
///
/// 它每轮都在场（进 `PlannerInput`、进表达判定），所以条数就是它的价钱。
pub const MAX_OPEN_LOOP_ACTIVATIONS: usize = 8;

/// 未结之事"重新回到她眼前"的判据。
///
/// 这一层此前完全不存在：`OpenLoop` 只是一张带 `due_at` 的待办表，唯一能让它
/// 重新被注意到的通道是宿主主动投一条 `ProspectiveMemoryDue`。于是"她脑子里那件
/// 还没闭合的事"与"她此刻正在听的这句话"之间没有任何联系——**这正是跨时间连续性
/// 断掉的地方**。补上它之后，同一个人隔几小时重新开口，那件旧事会自己浮上来。
///
/// 有界、纯计算、不认识宿主；数字都有名字，口径见各自文档。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OpenLoopTuning {
    /// 已经到点（或早该到点）的未结之事额外抬多少。
    pub due_boost: f32,
    /// 这一轮的话正好说到它头上时额外抬多少。
    ///
    /// 这是"用户重新出现 → 她那件没做完的事被激活"的主通道：他回来说的第一句
    /// 话不必与那件事字面相同，只要够相关（`lexical_relevance`）就会被拽起来。
    pub topic_boost: f32,
    /// 等了多久之后她开始反复想起它。
    ///
    /// 低于它的未结之事是"刚记下的"，她还没有开始等——所以它**不**贡献激活度。
    /// 没有这个下限，任何一条刚落库的未结之事都会立刻给每次判定加噪声。
    pub age_floor: Duration,
    /// 等了多久算"等了很久"，超过它的不再继续加码。
    pub age_full_scale: Duration,
    /// "等了很久"最多额外抬多少。
    pub age_gain: f32,
    /// 她自己给这件事的显著度占多大比重。
    pub salience_weight: f32,
}

impl Default for OpenLoopTuning {
    /// 口径：**"到点了"最要紧，"这话正好说到它"次之，"放了很久"再次之。**
    ///
    /// 半小时起步、12 小时封顶：一条搁了几小时的未结之事已经有分量，但不会
    /// 压过一件真正到期的事。`salience_weight` 0.45 让宿主写下的显著度决定
    /// 它的底子，三项加成决定它此刻有多容易被想起来。
    fn default() -> Self {
        Self {
            due_boost: 0.55,
            topic_boost: 0.35,
            age_floor: Duration::from_secs(30 * 60),
            age_full_scale: Duration::from_secs(12 * 60 * 60),
            age_gain: 0.35,
            salience_weight: 0.45,
        }
    }
}

impl OpenLoopTuning {
    pub fn validate(self) -> Result<(), OpenLoopTuningError> {
        for (field, value) in [
            ("due_boost", self.due_boost),
            ("topic_boost", self.topic_boost),
            ("age_gain", self.age_gain),
            ("salience_weight", self.salience_weight),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(OpenLoopTuningError::OutOfRange { field });
            }
        }
        if self.age_full_scale.is_zero() {
            return Err(OpenLoopTuningError::ZeroDuration {
                field: "age_full_scale",
            });
        }
        if self.age_floor >= self.age_full_scale {
            return Err(OpenLoopTuningError::FloorAboveScale);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum OpenLoopTuningError {
    #[error("open-loop tuning `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
    #[error("open-loop tuning `{field}` must be greater than zero")]
    ZeroDuration { field: &'static str },
    #[error("open-loop tuning `age_floor` must be below `age_full_scale`")]
    FloorAboveScale,
}

/// 一件此刻重新回到她眼前的未结之事。
///
/// 它**不是**未结之事本身，也不是一个决定：它只回答"这件事现在有多抓她"。
/// 表达判定拿它当六项冲动因子里的 `unresolved`，并把它抬进 `PlannerInput`，
/// 让模型知道她本来就想提这件事。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OpenLoopActivation {
    open_loop_id: OpenLoopId,
    activation: f32,
    due: bool,
    until: Option<DateTime<Utc>>,
    summary: String,
    age_secs: u64,
    /// 这一轮的话在**词面上**有多贴近它（`lexical_relevance(summary, 当前正文)`）。
    ///
    /// 它不跟着载荷走（`#[serde(skip)]`）：模型看到的仍然是那五个字段，而它是
    /// Core 自己的判据——[`escalate_attention`] 要靠它区分"她手上有事"与
    /// "这一轮的话正说到这件事头上"，后者才配把知觉抬一档。
    #[serde(skip)]
    topical: f32,
}

impl OpenLoopActivation {
    /// 唯一的失败来源是摘要本身（空、超长、含 NUL）。
    ///
    /// 激活度**夹取而不报错**：它是浮点运算的产物，不是调用方的输入判断，
    /// 而调用方（[`activate_open_loops`]）已经在自己的表达式里夹过一次。
    pub fn new(
        open_loop_id: OpenLoopId,
        activation: f32,
        due: bool,
        until: Option<DateTime<Utc>>,
        summary: impl Into<String>,
    ) -> Result<Self, OpenLoopValidationError> {
        let activation = if activation.is_finite() {
            activation.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Ok(Self {
            open_loop_id,
            activation,
            due,
            until,
            summary: validate_summary(summary.into())?,
            age_secs: 0,
            topical: 0.0,
        })
    }

    #[must_use]
    pub const fn open_loop_id(&self) -> OpenLoopId {
        self.open_loop_id
    }

    /// 此刻它有多抓她，`0..=1`。
    #[must_use]
    pub const fn activation(&self) -> f32 {
        self.activation
    }

    /// 它已经到点了。
    #[must_use]
    pub const fn due(&self) -> bool {
        self.due
    }

    /// 她自己给这件事定的时间点（如果有）。
    #[must_use]
    pub const fn until(&self) -> Option<DateTime<Utc>> {
        self.until
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// 这件事在她脑子里挂了多久。
    #[must_use]
    pub const fn age_secs(&self) -> u64 {
        self.age_secs
    }

    #[must_use]
    pub const fn with_age_secs(mut self, age_secs: u64) -> Self {
        self.age_secs = age_secs;
        self
    }

    /// 这一轮的话在词面上有多贴近它，`0..=1`（见字段文档）。
    #[must_use]
    pub const fn topical(&self) -> f32 {
        self.topical
    }

    /// 只有 [`activate_open_loops`] 会写它——词面相关度是在那里算出来的，
    /// 别处重新算一遍就是第二个真相。反序列化回来的激活（模型那份载荷）没有
    /// 这一项，取默认的 `0.0`：它本来就不是给载荷用的。
    #[must_use]
    const fn with_topical(mut self, topical: f32) -> Self {
        self.topical = if topical.is_finite() {
            topical.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self
    }
}

impl<'de> Deserialize<'de> for OpenLoopActivation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            open_loop_id: OpenLoopId,
            activation: f32,
            due: bool,
            until: Option<DateTime<Utc>>,
            summary: String,
            #[serde(default)]
            age_secs: u64,
        }
        let wire = Wire::deserialize(deserializer)?;
        Self::new(
            wire.open_loop_id,
            wire.activation,
            wire.due,
            wire.until,
            wire.summary,
        )
        .map(|activation| activation.with_age_secs(wire.age_secs))
        .map_err(serde::de::Error::custom)
    }
}

/// 把**当前这一轮的话**与**她脑子里还没闭合的事**接上。
///
/// 判据只有三条，全部有名字、可配置，且都单调：
///
/// 1. **到点了**（`due_at <= now`）——最重的一条；
/// 2. **这话正好说到它**（`lexical_relevance(summary, current_text)`）——
///    "用户重新出现"这条通道；
/// 3. **已经等了很久**（超过 `age_floor` 之后按 `age_full_scale` 爬满）；
///
/// 三条都没有理由的未结之事**不会被激活**——它还在她脑子里，但此刻没有
/// 任何东西把它拽出来。这就是"不是所有没做完的事都该随时被想起"。
///
/// 已经过期（`expires_at <= now`）或已终结的不再参与：错过的承诺不该复活，
/// 这是 [`OpenLoop::deferred`] 已经定下的同一条口径。
#[must_use]
pub fn activate_open_loops(
    open_loops: &[OpenLoop],
    current_text: &str,
    now: DateTime<Utc>,
    tuning: OpenLoopTuning,
) -> Vec<OpenLoopActivation> {
    let mut activations = open_loops
        .iter()
        .filter(|open_loop| open_loop.is_active() && !open_loop.is_expired_at(now))
        .filter_map(|open_loop| activation_of(open_loop, current_text, now, tuning))
        .collect::<Vec<_>>();
    activations.sort_by(|left, right| {
        right
            .activation
            .total_cmp(&left.activation)
            // 同分时按 id 定序，让结果可复现（和 `ProactiveSystem` 选人同一条规矩）。
            .then_with(|| left.open_loop_id.cmp(&right.open_loop_id))
    });
    activations.truncate(MAX_OPEN_LOOP_ACTIVATIONS);
    activations
}

fn activation_of(
    open_loop: &OpenLoop,
    current_text: &str,
    now: DateTime<Utc>,
    tuning: OpenLoopTuning,
) -> Option<OpenLoopActivation> {
    let due = open_loop.due_at.is_some_and(|due_at| due_at <= now);
    let topical = if current_text.trim().is_empty() {
        0.0
    } else {
        crate::mind::lexical_relevance(open_loop.summary(), current_text).clamp(0.0, 1.0)
    };
    let age = now
        .signed_duration_since(open_loop.created_at())
        .to_std()
        .unwrap_or_default();
    let waited = age.saturating_sub(tuning.age_floor);
    let wait_span = tuning
        .age_full_scale
        .saturating_sub(tuning.age_floor)
        .as_secs_f32();
    let aged = if wait_span <= 0.0 {
        0.0
    } else {
        (waited.as_secs_f32() / wait_span).clamp(0.0, 1.0)
    };

    let signal = if due { tuning.due_boost } else { 0.0 }
        + topical * tuning.topic_boost
        + aged * tuning.age_gain;
    if signal <= 0.0 {
        return None;
    }
    let base = tuning.salience_weight * (f32::from(open_loop.salience()) / 100.0);
    let activation = (base + signal).clamp(0.0, 1.0);
    OpenLoopActivation::new(
        open_loop.id(),
        activation,
        due,
        open_loop.due_at(),
        open_loop.summary(),
    )
    .ok()
    .map(|activation| {
        activation
            .with_age_secs(age.as_secs())
            .with_topical(topical)
    })
}

impl<'de> Deserialize<'de> for OpenLoopDraft {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            owner: Owner,
            kind: OpenLoopKind,
            summary: String,
            source_message_id: Option<MessageId>,
            due_at: Option<DateTime<Utc>>,
            expires_at: Option<DateTime<Utc>>,
            salience: u8,
            dedupe_key: Option<String>,
        }
        let wire = Wire::deserialize(deserializer)?;
        OpenLoopDraft::new(wire.owner, wire.kind, wire.summary)
            .map_err(serde::de::Error::custom)?
            .with_source_message_id(wire.source_message_id)
            .with_due_at(wire.due_at)
            .with_expires_at(wire.expires_at)
            .with_salience(wire.salience)
            .and_then(|draft| draft.with_dedupe_key(wire.dedupe_key))
            .and_then(|draft| draft.validate().map(|()| draft))
            .map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for OpenLoop {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            id: OpenLoopId,
            owner: Owner,
            kind: OpenLoopKind,
            summary: String,
            source_message_id: Option<MessageId>,
            due_at: Option<DateTime<Utc>>,
            expires_at: Option<DateTime<Utc>>,
            salience: u8,
            status: OpenLoopStatus,
            created_at: DateTime<Utc>,
            updated_at: DateTime<Utc>,
            resolved_at: Option<DateTime<Utc>>,
            triggered_at: Option<DateTime<Utc>>,
            version: u64,
            dedupe_key: Option<String>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Self::restore(
            wire.id,
            wire.owner,
            wire.kind,
            wire.summary,
            wire.source_message_id,
            wire.due_at,
            wire.expires_at,
            wire.salience,
            wire.status,
            wire.created_at,
            wire.updated_at,
            wire.resolved_at,
            wire.triggered_at,
            wire.version,
            wire.dedupe_key,
        )
        .map_err(serde::de::Error::custom)
    }
}

fn validate_summary(value: String) -> Result<String, OpenLoopValidationError> {
    if value.trim().is_empty() {
        return Err(OpenLoopValidationError::EmptySummary);
    }
    if value.contains('\0') {
        return Err(OpenLoopValidationError::SummaryContainsNul);
    }
    if value.len() > MAX_OPEN_LOOP_SUMMARY_BYTES {
        return Err(OpenLoopValidationError::SummaryTooLong {
            length: value.len(),
            maximum: MAX_OPEN_LOOP_SUMMARY_BYTES,
        });
    }
    let length = value.chars().count();
    if length > MAX_OPEN_LOOP_SUMMARY_CHARS {
        return Err(OpenLoopValidationError::SummaryTooManyCharacters {
            length,
            maximum: MAX_OPEN_LOOP_SUMMARY_CHARS,
        });
    }
    Ok(value)
}

fn validate_dedupe_key(value: String) -> Result<String, OpenLoopValidationError> {
    if value.is_empty() {
        return Err(OpenLoopValidationError::EmptyDedupeKey);
    }
    if value.contains('\0') {
        return Err(OpenLoopValidationError::DedupeKeyContainsNul);
    }
    if value.len() > MAX_OPEN_LOOP_DEDUPE_KEY_BYTES {
        return Err(OpenLoopValidationError::DedupeKeyTooLong {
            length: value.len(),
            maximum: MAX_OPEN_LOOP_DEDUPE_KEY_BYTES,
        });
    }
    Ok(value)
}

/// Build a bounded, low-salience "world follow-up" open loop. Hosts use this
/// so a durable fact about the owner-world (a project, a task, a build state)
/// can later surface as a proactive reach-out — the scheduler picks up due
/// follow-ups and turns them into an opportunity to say something useful. The
/// summary is bounded, salience is clamped, and a dedupe key keeps repeats from
/// piling up the same loop.
pub fn world_loop_draft(
    owner: Owner,
    summary: &str,
    salience: u8,
    due_at: Option<DateTime<Utc>>,
    dedupe_key: &str,
) -> Result<OpenLoopDraft, OpenLoopValidationError> {
    OpenLoopDraft::new(owner, OpenLoopKind::FollowUp, summary)?
        .with_salience(salience.clamp(1, MAX_OPEN_LOOP_SALIENCE))?
        .with_due_at(due_at)
        .with_dedupe_key(Some(dedupe_key.to_owned()))
}

/// 一个目标派生出的跟踪用未结之事（v2 的链：`goal → open_loop`）。
///
/// 目标说"她想达成什么"，未结之事说"她还欠着一个交代"——所以派生只在目标**还没了结**
/// 时有意义：完成或取消的目标不欠任何交代，返回 `Ok(None)`。
///
/// 两处刻意的地方：
/// - `dedupe_key` 取 `goal:<id>`。未结之事这一侧没有 goal 字段（加字段是持久化契约变更，
///   要宿主一起改），这是"同一个目标反复派生只会得到同一条交代"的办法。
/// - 到期时间原样带过去：目标的截止时间就是这条交代的截止时间。
pub fn open_loop_draft_for_goal(
    goal: &Goal,
) -> Result<Option<OpenLoopDraft>, OpenLoopValidationError> {
    if goal.state().is_terminal() {
        return Ok(None);
    }
    // 目标种类与未结之事种类的对应：只有"跟进"那条是同一个意思；其余目标等的都是
    // "这件事的结果"，所以落成 `AwaitingOutcome`。
    let kind = match goal.kind() {
        GoalKind::FollowUp => OpenLoopKind::FollowUp,
        GoalKind::Personal | GoalKind::Conversation | GoalKind::Project | GoalKind::System => {
            OpenLoopKind::AwaitingOutcome
        }
    };
    let draft = OpenLoopDraft::new(goal.owner(), kind, goal.title())?
        .with_due_at(goal.due_at())
        .with_dedupe_key(Some(format!("goal:{}", goal.id())))?;
    Ok(Some(draft))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GoalId;
    use crate::identity::{ConversationId, PersonId};
    use crate::motivation::goal::{GoalDraft, GoalState};
    use chrono::{DateTime, Duration, Utc};

    /// 推迟与回收的判据归 Core：两个 store 以前各写一遍，漏掉"已过期"就会让错过的承诺复活。
    #[test]
    fn defer_and_recovery_decisions_are_core_rules() {
        let now = Utc::now();
        let loop_with = |status: OpenLoopStatus,
                         due_at: Option<DateTime<Utc>>,
                         expires_at: Option<DateTime<Utc>>,
                         triggered_at: Option<DateTime<Utc>>| {
            OpenLoop::restore(
                OpenLoopId::new(),
                Owner::Global,
                OpenLoopKind::Promise,
                "提醒她喝水",
                None,
                due_at,
                expires_at,
                50,
                status,
                now,
                now,
                None,
                triggered_at,
                1,
                None,
            )
            .expect("valid open loop")
        };

        // 正常推迟：重新打开。
        let item = loop_with(
            OpenLoopStatus::Open,
            Some(now + chrono::Duration::hours(1)),
            None,
            None,
        );
        assert_eq!(
            item.deferred(Some(now + chrono::Duration::hours(2)), now),
            Ok(DeferOutcome::Reopened)
        );
        // 已经过期：不复活。
        let expired = loop_with(
            OpenLoopStatus::Open,
            None,
            Some(now - chrono::Duration::minutes(1)),
            None,
        );
        assert_eq!(
            expired.deferred(None, now),
            Ok(DeferOutcome::Expired),
            "错过的未结之事不能被推迟复活"
        );
        // 推迟到过期之后：报错，而不是悄悄接受一个永远不会触发的安排。
        let bounded = loop_with(
            OpenLoopStatus::Open,
            None,
            Some(now + chrono::Duration::minutes(10)),
            None,
        );
        assert_eq!(
            bounded.deferred(Some(now + chrono::Duration::hours(1)), now),
            Err(OpenLoopValidationError::ExpiryBeforeDue)
        );
        // 终态不能推迟（终态行必须带 resolved_at，否则连构造都不合法）。
        let done = OpenLoop::restore(
            OpenLoopId::new(),
            Owner::Global,
            OpenLoopKind::Promise,
            "提醒她喝水",
            None,
            None,
            None,
            50,
            OpenLoopStatus::Resolved,
            now,
            now,
            Some(now),
            None,
            1,
            None,
        )
        .expect("valid resolved loop");
        assert!(matches!(
            done.deferred(None, now),
            Err(OpenLoopValidationError::InvalidTransition { .. })
        ));

        // 回收：不在触发态 / 没到租约 → 不动；到了 → 过期就 Expired，否则回 Open。
        let stale_before = now - chrono::Duration::minutes(15);
        assert_eq!(
            loop_with(OpenLoopStatus::Open, None, None, None).stale_recovery(now, stale_before),
            None,
            "没被认领"
        );
        let fresh = loop_with(
            OpenLoopStatus::Triggered,
            None,
            None,
            Some(now - chrono::Duration::minutes(1)),
        );
        assert_eq!(fresh.stale_recovery(now, stale_before), None, "还没到租约");
        let stale = loop_with(
            OpenLoopStatus::Triggered,
            None,
            None,
            Some(now - chrono::Duration::minutes(30)),
        );
        assert_eq!(
            stale.stale_recovery(now, stale_before),
            Some(OpenLoopStatus::Open)
        );
        let stale_expired = loop_with(
            OpenLoopStatus::Triggered,
            None,
            Some(now - chrono::Duration::minutes(1)),
            Some(now - chrono::Duration::minutes(30)),
        );
        assert_eq!(
            stale_expired.stale_recovery(now, stale_before),
            Some(OpenLoopStatus::Expired)
        );
    }

    #[test]
    fn world_loop_draft_is_bounded_dedupable_and_low_salience() {
        let now = Utc::now();
        let loop_draft = world_loop_draft(
            Owner::Person(PersonId::new()),
            "kovi-bot 构建在 main 上通过",
            200,
            Some(now + Duration::hours(1)),
            "world:build:kovi-bot:main",
        )
        .expect("world loop draft is valid");
        assert_eq!(loop_draft.kind(), OpenLoopKind::FollowUp);
        // Salience is clamped into the valid range.
        assert_eq!(loop_draft.salience(), MAX_OPEN_LOOP_SALIENCE);
        assert_eq!(loop_draft.dedupe_key(), Some("world:build:kovi-bot:main"));
        // An over-long summary is rejected.
        let too_long = "x".repeat(MAX_OPEN_LOOP_SUMMARY_CHARS + 1);
        assert!(world_loop_draft(Owner::Global, &too_long, 50, None, "world:too-long",).is_err());
    }

    #[test]
    fn draft_bounds_and_expiry_are_validated() {
        assert!(matches!(
            OpenLoopDraft::new(Owner::Global, OpenLoopKind::FollowUp, "  "),
            Err(OpenLoopValidationError::EmptySummary)
        ));
        assert!(matches!(
            OpenLoopDraft::new(
                Owner::Global,
                OpenLoopKind::FollowUp,
                "x".repeat(MAX_OPEN_LOOP_SUMMARY_CHARS + 1)
            ),
            Err(OpenLoopValidationError::SummaryTooManyCharacters { .. })
        ));
        let now = Utc::now();
        let draft = OpenLoopDraft::new(
            Owner::Person(PersonId::new()),
            OpenLoopKind::AwaitingOutcome,
            "interview",
        )
        .expect("valid draft")
        .with_due_at(Some(now + Duration::hours(2)))
        .with_expires_at(Some(now + Duration::hours(1)));
        assert!(matches!(
            draft.validate(),
            Err(OpenLoopValidationError::ExpiryBeforeDue)
        ));
    }

    #[test]
    fn lifecycle_rejects_terminal_resurrection() {
        let now = Utc::now();
        let loop_item = OpenLoop::from_draft(
            OpenLoopId::new(),
            &OpenLoopDraft::new(
                Owner::Conversation(ConversationId::new()),
                OpenLoopKind::PendingQuestion,
                "answer",
            )
            .expect("valid draft"),
            now,
        )
        .expect("valid open loop");
        let resolved = loop_item
            .transition(OpenLoopStatus::Resolved, now)
            .expect("resolve should be legal");
        assert!(matches!(
            resolved.transition(OpenLoopStatus::Open, now),
            Err(OpenLoopValidationError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn serde_round_trip_uses_validated_constructors() {
        let now = Utc::now();
        let draft = OpenLoopDraft::new(Owner::Global, OpenLoopKind::FutureEvent, "event")
            .expect("valid draft")
            .with_dedupe_key(Some("source".to_string()))
            .expect("valid key");
        let encoded = serde_json::to_string(&draft).expect("serialize");
        assert_eq!(
            serde_json::from_str::<OpenLoopDraft>(&encoded).expect("deserialize"),
            draft
        );

        let item = OpenLoop::from_draft(OpenLoopId::new(), &draft, now).expect("open loop");
        let encoded = serde_json::to_string(&item).expect("serialize");
        assert_eq!(
            serde_json::from_str::<OpenLoop>(&encoded).expect("deserialize"),
            item
        );
    }
    /// **一件未结之事的生命周期：创建 → 等待 → 活跃 → 了结 / 放弃 / 过期。**
    ///
    /// 六种语义落成五段（`Created` 不是独立阶段，见 [`OpenLoop::lifecycle_at`]），
    /// 这一条把它们逐段走一遍。
    #[test]
    fn the_lifecycle_covers_waiting_completion_abandonment_and_expiry() {
        let now = Utc::now();
        let owner = Owner::Conversation(crate::ConversationId::new());
        let draft = OpenLoopDraft::new(owner, OpenLoopKind::FollowUp, "他答应今晚回话")
            .expect("valid draft")
            .with_due_at(Some(now + Duration::hours(3)));
        let loop_ = OpenLoop::from_draft(OpenLoopId::new(), &draft, now).expect("valid loop");

        // ① 创建即活跃？不——它有一个**尚未到来**的时点，所以是"等待中"。
        assert_eq!(loop_.lifecycle_at(now), OpenLoopLifecycle::Waiting);
        assert!(loop_.lifecycle_at(now).is_unfinished());
        assert!(loop_.is_active(), "等待中仍然是活跃的未结之事");

        // ② 到点了：同一件未结之事转入 Active，不需要任何写入。
        assert_eq!(
            loop_.lifecycle_at(now + Duration::hours(4)),
            OpenLoopLifecycle::Active
        );

        // ③ 没有时点的那种（"等他回话"没有截止）一直是 Active。
        let waiting_forever =
            OpenLoop::from_draft(OpenLoopId::new(), &draft.clone().with_due_at(None), now)
                .expect("valid loop");
        assert_eq!(waiting_forever.lifecycle_at(now), OpenLoopLifecycle::Active);

        // ④ 持续存在：判定是纯函数，读多少次都一样，也不会把它读掉。
        assert_eq!(
            loop_.lifecycle_at(now + Duration::hours(4)),
            loop_.lifecycle_at(now + Duration::hours(5))
        );
        assert!(loop_.is_unfinished(), "没有谁碰它，它就一直在");

        // ⑤ 了结 / ⑥ 放弃 / ⑦ 过期：三个终态各有自己的名字。
        assert_eq!(
            loop_
                .clone()
                .transition(OpenLoopStatus::Resolved, now)
                .expect("resolvable")
                .lifecycle_at(now),
            OpenLoopLifecycle::Completed
        );
        assert_eq!(
            loop_
                .clone()
                .transition(OpenLoopStatus::Cancelled, now)
                .expect("cancellable")
                .lifecycle_at(now),
            OpenLoopLifecycle::Abandoned
        );
        assert_eq!(
            loop_
                .clone()
                .transition(OpenLoopStatus::Expired, now)
                .expect("expirable")
                .lifecycle_at(now),
            OpenLoopLifecycle::Expired
        );
        // 三个终态都不再"没做完"。
        for status in [
            OpenLoopStatus::Resolved,
            OpenLoopStatus::Cancelled,
            OpenLoopStatus::Expired,
        ] {
            let settled = loop_.clone().transition(status, now).expect("terminal");
            assert!(!settled.is_unfinished(), "{status:?} 不该还算没做完");
            assert!(!settled.lifecycle_at(now).is_unfinished());
        }
    }

    fn activation_of(due: bool, activation: f32) -> OpenLoopActivation {
        activation_with(due, activation, 0.0)
    }

    /// 词面相关度单独给的那种（两条腿里的第二条要用它）。
    fn activation_with(due: bool, activation: f32, topical: f32) -> OpenLoopActivation {
        OpenLoopActivation::new(OpenLoopId::new(), activation, due, None, "那件事")
            .expect("valid activation")
            .with_topical(topical)
    }

    /// **未结之事能把这一轮的知觉抬一档——但永远抬不到"必须处理"。**
    ///
    /// 这是要求里那条红线的落点：她有件没做完的事，不等于任何提到旧事的群聊都
    /// 逼她开口。
    #[test]
    fn unfinished_business_lifts_attention_but_never_to_must_handle() {
        use crate::perception::attention::{AttentionDisposition, AttentionReason};
        let background = crate::perception::attention::AttentionResult {
            disposition: AttentionDisposition::ObserveOnly,
            reason: AttentionReason::BackgroundObservation,
            salience: 20,
        };

        // 到点、而且确实扎眼 → 抬到 Attend。
        let lifted = escalate_attention(
            background,
            &[activation_of(true, ATTENTION_ESCALATION_ACTIVATION)],
        );
        assert_eq!(lifted.disposition, AttentionDisposition::Attend);
        assert!(lifted.salience >= 70, "抬起来那一档的显著度该跟着上去");
        assert_ne!(lifted.disposition, AttentionDisposition::MustHandle);

        // **没到点也一样能抬**：这一轮的话正说到它头上，而且这件事确实抓她。
        // 没有这一条，"没有截止时间的未结之事"（它们永远不会 `due`）就永远抬不
        // 起知觉——而那恰恰是最常见的一种。
        assert_eq!(
            escalate_attention(
                background,
                &[activation_with(
                    false,
                    ATTENTION_ESCALATION_ACTIVATION,
                    0.125
                )]
            )
            .disposition,
            AttentionDisposition::Attend
        );

        // 但**光沾到一个词不算**：这件事此刻得真的有分量。
        assert_eq!(
            escalate_attention(
                background,
                &[activation_with(
                    false,
                    ATTENTION_ESCALATION_ACTIVATION - 0.01,
                    0.9
                )]
            )
            .disposition,
            AttentionDisposition::ObserveOnly
        );
        // 没到点、没有词面重合、或不够扎眼 → 一点都不动。
        // "她手上有事"本身不是被打扰的理由。
        assert_eq!(
            escalate_attention(background, &[activation_of(false, 1.0)]).disposition,
            AttentionDisposition::ObserveOnly
        );
        assert_eq!(
            escalate_attention(
                background,
                &[activation_of(true, ATTENTION_ESCALATION_ACTIVATION - 0.01)]
            )
            .disposition,
            AttentionDisposition::ObserveOnly
        );
        assert_eq!(
            escalate_attention(background, &[]).disposition,
            AttentionDisposition::ObserveOnly
        );

        // 只抬不压：本来就在更高档的原样返回。
        for disposition in [
            AttentionDisposition::Attend,
            AttentionDisposition::MustHandle,
        ] {
            let base = crate::perception::attention::AttentionResult {
                disposition,
                reason: AttentionReason::DirectConversation,
                salience: 100,
            };
            assert_eq!(
                escalate_attention(base, &[activation_of(true, 1.0)]),
                base,
                "{disposition:?} 不该被未结之事改动"
            );
        }
        // 无论怎么组合，产出里都不会出现 MustHandle。
        for activation in [0.0, 0.5, 0.6, 1.0] {
            for due in [true, false] {
                for topical in [0.0, 0.5, 1.0] {
                    assert_ne!(
                        escalate_attention(
                            background,
                            &[activation_with(due, activation, topical)]
                        )
                        .disposition,
                        AttentionDisposition::MustHandle
                    );
                }
            }
        }
    }

    /// **旧事被这一轮的话说到 → 抬；刚记下的事被说到 → 不抬。**
    ///
    /// 上面那条钉的是判据本身，这条钉的是它与 [`activate_open_loops`] 的**接法**：
    /// 激活度与词面相关度是同一个函数算出来的，不是两处各算一份。
    #[test]
    fn an_aged_loop_the_message_touches_lifts_attention_but_a_fresh_one_does_not() {
        use crate::perception::attention::{AttentionDisposition, AttentionReason};
        let now = Utc::now();
        let background = crate::perception::attention::AttentionResult {
            disposition: AttentionDisposition::ObserveOnly,
            reason: AttentionReason::BackgroundObservation,
            salience: 20,
        };
        let owner = Owner::Conversation(crate::ConversationId::new());
        let loop_at = |created_at| {
            OpenLoop::from_draft(
                OpenLoopId::new(),
                &OpenLoopDraft::new(owner, OpenLoopKind::FollowUp, "辞职那件事后来怎么样了")
                    .expect("valid draft"),
                created_at,
            )
            .expect("valid loop")
        };
        let lifting = |loop_: &OpenLoop, text: &str| {
            escalate_attention(
                background,
                &activate_open_loops(
                    std::slice::from_ref(loop_),
                    text,
                    now,
                    OpenLoopTuning::default(),
                ),
            )
            .disposition
        };

        // 昨天那件事，今天有人接上了话头：抬。哪怕只擦到一个词（"辞职"）。
        let aged = loop_at(now - Duration::hours(20));
        assert_eq!(
            lifting(&aged, "辞职的手续办完了吗"),
            AttentionDisposition::Attend
        );
        // 同一句话，但那件事五分钟前才记下：她还没开始等它，不抬。
        let fresh = loop_at(now - Duration::minutes(5));
        assert_eq!(
            lifting(&fresh, "辞职的手续办完了吗"),
            AttentionDisposition::ObserveOnly
        );
        // 还是那件旧事，但这一轮的话跟它毫无字面关系：不抬。
        assert_eq!(
            lifting(&aged, "今晚吃什么"),
            AttentionDisposition::ObserveOnly
        );
    }

    /// **一条被兑现的预期不会了结一件未结之事。**
    ///
    /// 这是 `Expectation` 与 `OpenLoop` 最容易混的一处：现实答应了她猜的那件事
    /// （预期 `Satisfied`），但那件"我在等他回话"的事仍然在她手上——了结它需要
    /// 有人做决定，不是现实替她做。
    #[test]
    fn a_satisfied_expectation_does_not_finish_an_open_loop() {
        use crate::executive::{Expectation, ExpectationStatus, ExpectedEventPattern};
        let now = Utc::now();
        let conversation_id = crate::ConversationId::new();
        let owner = Owner::Conversation(conversation_id);

        // 同一件现实的事，两本账各记一份。
        let mut expectation = Expectation::new(
            crate::ActionId::new(),
            ExpectedEventPattern::MessageContains("我回来了".to_owned()),
            0.8,
            Some(now + Duration::hours(1)),
        );
        let loop_ = OpenLoop::from_draft(
            OpenLoopId::new(),
            &OpenLoopDraft::new(owner, OpenLoopKind::AwaitingOutcome, "等他回话")
                .expect("valid draft"),
            now,
        )
        .expect("valid loop");

        // 现实来了：预期被兑现。
        let arrived = crate::WorldEvent::message_received(
            crate::EventPriority::High,
            crate::MessageReceivedEvent {
                message_id: crate::MessageId::new(),
                conversation_id,
                sender: crate::PersonId::new(),
                content: crate::perception::event::MessageContent::text("我回来了"),
                reply_to: None,
                timestamp: now,
                conversation_kind: crate::identity::ConversationKind::Direct,
                addressed_to_agent: false,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        );
        assert_eq!(
            expectation.observe(&arrived, now),
            ExpectationStatus::Satisfied
        );

        // 未结之事一点没动：它只有"有人决定它了结了"才会了结。
        assert_eq!(loop_.status(), OpenLoopStatus::Open);
        assert!(loop_.is_unfinished());
        assert_eq!(loop_.lifecycle_at(now), OpenLoopLifecycle::Active);
        // 反过来，了结未结之事也不改那条预期的状态——两个类型之间没有通路。
        let settled = loop_
            .clone()
            .transition(OpenLoopStatus::Resolved, now)
            .expect("resolvable");
        assert_eq!(expectation.status, ExpectationStatus::Satisfied);
        assert_eq!(settled.lifecycle_at(now), OpenLoopLifecycle::Completed);
    }

    /// v2 的链：目标派生一条跟踪用未结之事，带过来主人、种类与截止时间。
    #[test]
    fn an_active_goal_derives_one_open_loop_carrying_owner_and_due_date() {
        let owner = Owner::Person(PersonId::new());
        let now = Utc::now();
        let due = now + Duration::hours(3);
        let draft = GoalDraft::new(owner, GoalKind::FollowUp, "问她体检结果")
            .expect("bounded goal draft")
            .with_due_at(Some(due));
        let goal = Goal::from_draft(GoalId::new(), &draft, now).expect("bounded goal");

        let loop_draft = open_loop_draft_for_goal(&goal)
            .expect("derivation is total for a valid goal")
            .expect("an active goal owes an answer");
        assert_eq!(loop_draft.owner(), owner);
        assert_eq!(loop_draft.kind(), OpenLoopKind::FollowUp);
        assert_eq!(loop_draft.summary(), "问她体检结果");
        assert_eq!(loop_draft.due_at(), Some(due));
    }

    /// 完成或取消的目标不欠任何交代——派生应当如实返回"没有"。
    #[test]
    fn a_finished_goal_owes_nothing() {
        let owner = Owner::Person(PersonId::new());
        let now = Utc::now();
        let draft = GoalDraft::new(owner, GoalKind::Project, "把海报画完").expect("bounded draft");
        let mut goal = Goal::from_draft(GoalId::new(), &draft, now).expect("bounded goal");
        goal.transition(GoalState::Cancelled, now)
            .expect("valid transition");

        assert!(
            open_loop_draft_for_goal(&goal)
                .expect("derivation is total")
                .is_none()
        );
    }

    /// 同一个目标反复派生只该得到同一条交代：宿主按 `dedupe_key` 去重，这里钉住那把 key。
    #[test]
    fn deriving_twice_yields_the_same_dedupe_key() {
        let owner = Owner::Person(PersonId::new());
        let now = Utc::now();
        let draft = GoalDraft::new(owner, GoalKind::Conversation, "解释昨天为什么没回")
            .expect("bounded draft");
        let goal = Goal::from_draft(GoalId::new(), &draft, now).expect("bounded goal");
        let id = goal.id();

        let first = open_loop_draft_for_goal(&goal)
            .expect("total")
            .expect("active goal owes");
        let second = open_loop_draft_for_goal(&goal)
            .expect("total")
            .expect("active goal owes");
        assert_eq!(first.dedupe_key(), Some(format!("goal:{id}").as_str()));
        assert_eq!(first.dedupe_key(), second.dedupe_key());
    }
}
