//! Behavioral memory: typed items that change whether she speaks.
//!
//! Long-term `yunxi_memories` rows are retrieval labels. They do not enter the
//! speak gate. This module is the opposite: a bounded, synchronously readable
//! index of **commitments and boundaries**. Quiet-commitment is the first
//! kind pair (`Boundary` from the user, `Promise` from her honoring it).
//! Own-reply **promises** (`key = own`) are the second: they do not quiet the
//! speak gate; they surface to planning/generation and can come due as follow-ups.
//! **Open threads** (`kind = open_thread`) are the third: unfinished topics a
//! later follow-up can bring back. They never quiet the speak gate.
//! Later kinds (`Fact`, `Episode`, `Preference`, `Feeling`) share the same
//! record shape so the gate does not grow a second ledger.
//!
//! Persistence lives in the host (`CREATE TABLE IF NOT EXISTS`). Core owns the
//! types, validation, and the in-process index.

use crate::{BehavioralItemId, ConversationId, PersonId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;

/// Hard cap on active items kept in the process-local index.
pub const MAX_BEHAVIORAL_INDEX: usize = 256;
/// Hard cap on own-promise briefs one planner turn may see.
pub const MAX_PLANNER_OWN_PROMISES: usize = 8;
/// Hard cap on open-thread briefs one planner turn may see.
pub const MAX_PLANNER_OPEN_THREADS: usize = 4;
/// Hard cap on due own-promises returned by one follow-up scan.
pub const MAX_FOLLOWUPS_DUE: usize = 4;
/// Hard cap on due open-threads returned by one follow-up scan.
pub const MAX_OPEN_THREAD_FOLLOWUPS_DUE: usize = 2;
const MAX_ITEM_KEY_CHARS: usize = 32;
const MAX_OWN_PROMISE_SUMMARY_CHARS: usize = 120;
const MAX_OWN_PROMISE_SOURCE_CHARS: usize = 200;
const MAX_WHY_IT_MATTERS_CHARS: usize = 160;
const QUIET_KEY: &str = "quiet";
const OWN_PROMISE_KEY: &str = "own";

/// What kind of living constraint this row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BehavioralKind {
    Boundary,
    Promise,
    Fact,
    Episode,
    Preference,
    OpenThread,
    Feeling,
}

impl BehavioralKind {
    pub const ALL: [Self; 7] = [
        Self::Boundary,
        Self::Promise,
        Self::Fact,
        Self::Episode,
        Self::Preference,
        Self::OpenThread,
        Self::Feeling,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Boundary => "boundary",
            Self::Promise => "promise",
            Self::Fact => "fact",
            Self::Episode => "episode",
            Self::Preference => "preference",
            Self::OpenThread => "open_thread",
            Self::Feeling => "feeling",
        }
    }

    #[must_use]
    pub const fn quiets_speak(self) -> bool {
        matches!(self, Self::Boundary | Self::Promise)
    }
}

impl std::str::FromStr for BehavioralKind {
    type Err = BehavioralError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "boundary" => Ok(Self::Boundary),
            "promise" => Ok(Self::Promise),
            "fact" => Ok(Self::Fact),
            "episode" => Ok(Self::Episode),
            "preference" => Ok(Self::Preference),
            "open_thread" => Ok(Self::OpenThread),
            "feeling" => Ok(Self::Feeling),
            _ => Err(BehavioralError::UnknownKind {
                value: value.to_owned(),
            }),
        }
    }
}

/// Person / group / global — the three scopes the speak gate understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuietScopeKind {
    Person,
    Group,
    Global,
}

impl QuietScopeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Group => "group",
            Self::Global => "global",
        }
    }
}

impl std::str::FromStr for QuietScopeKind {
    type Err = BehavioralError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "person" | "self" => Ok(Self::Person),
            "group" | "conversation" => Ok(Self::Group),
            "global" => Ok(Self::Global),
            _ => Err(BehavioralError::UnknownScope {
                value: value.to_owned(),
            }),
        }
    }
}

/// Where the item came from. Never an LLM on the speak-gate hot path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BehavioralSource {
    UserUtterance,
    OwnReply,
    EvidenceModel,
    Reflection,
    Tool,
}

impl BehavioralSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserUtterance => "user_utterance",
            Self::OwnReply => "own_reply",
            Self::EvidenceModel => "evidence_model",
            Self::Reflection => "reflection",
            Self::Tool => "tool",
        }
    }
}

impl std::str::FromStr for BehavioralSource {
    type Err = BehavioralError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "user_utterance" => Ok(Self::UserUtterance),
            "own_reply" => Ok(Self::OwnReply),
            "evidence_model" => Ok(Self::EvidenceModel),
            "reflection" => Ok(Self::Reflection),
            "tool" => Ok(Self::Tool),
            _ => Err(BehavioralError::UnknownSource {
                value: value.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BehavioralStatus {
    Active,
    Superseded,
    Expired,
    Cancelled,
}

impl BehavioralStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }
}

impl std::str::FromStr for BehavioralStatus {
    type Err = BehavioralError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "active" => Ok(Self::Active),
            "superseded" => Ok(Self::Superseded),
            "expired" => Ok(Self::Expired),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(BehavioralError::UnknownStatus {
                value: value.to_owned(),
            }),
        }
    }
}

/// Why an active item stopped applying.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiftedReason {
    Reengaged,
    Expired,
    Cancelled,
    Superseded,
    Erased,
    /// She did the thing she promised, or the other person released her.
    Fulfilled,
}

impl LiftedReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reengaged => "reengaged",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Superseded => "superseded",
            Self::Erased => "erased",
            Self::Fulfilled => "fulfilled",
        }
    }
}

impl std::str::FromStr for LiftedReason {
    type Err = BehavioralError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "reengaged" => Ok(Self::Reengaged),
            "expired" => Ok(Self::Expired),
            "cancelled" => Ok(Self::Cancelled),
            "superseded" => Ok(Self::Superseded),
            "erased" => Ok(Self::Erased),
            "fulfilled" => Ok(Self::Fulfilled),
            _ => Err(BehavioralError::UnknownLiftedReason {
                value: value.to_owned(),
            }),
        }
    }
}

/// One typed behavioral record. The index stores these; the speak gate only
/// reads kind/scope/expiry, never the original utterance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BehavioralItem {
    pub id: BehavioralItemId,
    pub kind: BehavioralKind,
    pub scope: QuietScopeKind,
    pub person_id: Option<PersonId>,
    pub conversation_id: Option<ConversationId>,
    pub source: BehavioralSource,
    pub salience: f32,
    pub confidence: f32,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub lifted_reason: Option<LiftedReason>,
    pub status: BehavioralStatus,
    /// Short machine key (`quiet`, `own`, …). Never the raw user text.
    pub key: String,
    /// Bounded summary of an own-reply promise. Empty on quiet items.
    #[serde(default)]
    pub summary: String,
    /// Bounded source utterance she actually sent. Empty on quiet items.
    #[serde(default)]
    pub source_line: String,
    /// When a follow-up is due. Distinct from [`Self::expires_at`].
    #[serde(default)]
    pub due_at: Option<DateTime<Utc>>,
    /// Why an open thread is worth a later follow-up. Empty on quiet / own-promise items.
    #[serde(default)]
    pub why_it_matters: String,
}

impl BehavioralItem {
    #[must_use]
    pub fn quiet_boundary(
        scope: QuietScopeKind,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        source: BehavioralSource,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        confidence: f32,
    ) -> Self {
        Self {
            id: BehavioralItemId::new(),
            kind: BehavioralKind::Boundary,
            scope,
            person_id,
            conversation_id,
            source,
            salience: 1.0,
            confidence: confidence.clamp(0.0, 1.0),
            created_at,
            expires_at: Some(expires_at),
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: QUIET_KEY.to_owned(),
            summary: String::new(),
            source_line: String::new(),
            due_at: None,
            why_it_matters: String::new(),
        }
    }

    #[must_use]
    pub fn quiet_promise(
        scope: QuietScopeKind,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        confidence: f32,
    ) -> Self {
        Self {
            id: BehavioralItemId::new(),
            kind: BehavioralKind::Promise,
            scope,
            person_id,
            conversation_id,
            source: BehavioralSource::OwnReply,
            salience: 1.0,
            confidence: confidence.clamp(0.0, 1.0),
            created_at,
            expires_at: Some(expires_at),
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: QUIET_KEY.to_owned(),
            summary: String::new(),
            source_line: String::new(),
            due_at: None,
            why_it_matters: String::new(),
        }
    }

    /// A promise extracted from her own reply. Never quiets the speak gate.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn own_promise(
        scope: QuietScopeKind,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        summary: String,
        source_line: String,
        created_at: DateTime<Utc>,
        due_at: Option<DateTime<Utc>>,
        expires_at: Option<DateTime<Utc>>,
        confidence: f32,
    ) -> Self {
        Self {
            id: BehavioralItemId::new(),
            kind: BehavioralKind::Promise,
            scope,
            person_id,
            conversation_id,
            source: BehavioralSource::OwnReply,
            salience: 0.8,
            confidence: confidence.clamp(0.0, 1.0),
            created_at,
            expires_at,
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: OWN_PROMISE_KEY.to_owned(),
            summary: truncate_chars(&summary, MAX_OWN_PROMISE_SUMMARY_CHARS),
            source_line: truncate_chars(&source_line, MAX_OWN_PROMISE_SOURCE_CHARS),
            due_at,
            why_it_matters: String::new(),
        }
    }

    /// An unfinished topic extracted from the turn. Never quiets the speak gate.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn open_thread(
        scope: QuietScopeKind,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        key: String,
        summary: String,
        why_it_matters: String,
        source_line: String,
        created_at: DateTime<Utc>,
        due_at: Option<DateTime<Utc>>,
        expires_at: Option<DateTime<Utc>>,
        confidence: f32,
    ) -> Self {
        Self {
            id: BehavioralItemId::new(),
            kind: BehavioralKind::OpenThread,
            scope,
            person_id,
            conversation_id,
            source: BehavioralSource::EvidenceModel,
            salience: 0.55,
            confidence: confidence.clamp(0.0, 1.0),
            created_at,
            expires_at,
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: truncate_chars(&key, MAX_ITEM_KEY_CHARS),
            summary: truncate_chars(&summary, MAX_OWN_PROMISE_SUMMARY_CHARS),
            source_line: truncate_chars(&source_line, MAX_OWN_PROMISE_SOURCE_CHARS),
            due_at,
            why_it_matters: truncate_chars(&why_it_matters, MAX_WHY_IT_MATTERS_CHARS),
        }
    }

    #[must_use]
    pub fn is_active_now(&self, now: DateTime<Utc>) -> bool {
        self.status.is_active() && self.expires_at.is_none_or(|expires| expires > now)
    }

    #[must_use]
    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.is_active_now(now) && self.key == QUIET_KEY && self.kind.quiets_speak()
    }

    #[must_use]
    pub fn is_own_promise(&self, now: DateTime<Utc>) -> bool {
        self.is_active_now(now)
            && self.key == OWN_PROMISE_KEY
            && self.kind == BehavioralKind::Promise
    }

    #[must_use]
    pub fn is_open_thread(&self, now: DateTime<Utc>) -> bool {
        self.is_active_now(now)
            && self.kind == BehavioralKind::OpenThread
            && valid_open_thread_key(&self.key)
    }

    #[must_use]
    pub fn as_brief(&self) -> OwnPromiseBrief {
        OwnPromiseBrief {
            id: self.id,
            summary: self.summary.clone(),
            source_line: self.source_line.clone(),
            due_at: self.due_at,
            expires_at: self.expires_at,
            scope: self.scope,
            person_id: self.person_id,
            conversation_id: self.conversation_id,
        }
    }

    #[must_use]
    pub fn as_open_thread_brief(&self) -> OpenThreadBrief {
        OpenThreadBrief {
            id: self.id,
            key: self.key.clone(),
            summary: self.summary.clone(),
            why_it_matters: self.why_it_matters.clone(),
            source_line: self.source_line.clone(),
            due_at: self.due_at,
            expires_at: self.expires_at,
            scope: self.scope,
            person_id: self.person_id,
            conversation_id: self.conversation_id,
        }
    }

    pub fn lift(&mut self, reason: LiftedReason, now: DateTime<Utc>) {
        self.status = match reason {
            LiftedReason::Expired => BehavioralStatus::Expired,
            LiftedReason::Superseded => BehavioralStatus::Superseded,
            LiftedReason::Reengaged
            | LiftedReason::Cancelled
            | LiftedReason::Erased
            | LiftedReason::Fulfilled => BehavioralStatus::Cancelled,
        };
        self.lifted_reason = Some(reason);
        if matches!(reason, LiftedReason::Expired) {
            self.expires_at = Some(self.expires_at.unwrap_or(now).min(now));
        }
    }

    pub fn validate(&self) -> Result<(), BehavioralError> {
        if !self.salience.is_finite() || !(0.0..=1.0).contains(&self.salience) {
            return Err(BehavioralError::OutOfRange { field: "salience" });
        }
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err(BehavioralError::OutOfRange {
                field: "confidence",
            });
        }
        if self.key.is_empty() || self.key.chars().count() > MAX_ITEM_KEY_CHARS {
            return Err(BehavioralError::InvalidKey);
        }
        if self.key.contains('\0') {
            return Err(BehavioralError::InvalidKey);
        }
        if self.summary.chars().count() > MAX_OWN_PROMISE_SUMMARY_CHARS
            || self.summary.contains('\0')
        {
            return Err(BehavioralError::InvalidSummary);
        }
        if self.source_line.chars().count() > MAX_OWN_PROMISE_SOURCE_CHARS
            || self.source_line.contains('\0')
        {
            return Err(BehavioralError::InvalidSourceLine);
        }
        if self.why_it_matters.chars().count() > MAX_WHY_IT_MATTERS_CHARS
            || self.why_it_matters.contains('\0')
        {
            return Err(BehavioralError::InvalidWhyItMatters);
        }
        if self.key == OWN_PROMISE_KEY {
            if self.kind != BehavioralKind::Promise {
                return Err(BehavioralError::InvalidKey);
            }
            if self.summary.trim().is_empty() || self.source_line.trim().is_empty() {
                return Err(BehavioralError::InvalidSummary);
            }
        }
        if self.kind == BehavioralKind::OpenThread {
            if !valid_open_thread_key(&self.key) {
                return Err(BehavioralError::InvalidKey);
            }
            if self.summary.trim().is_empty() || self.source_line.trim().is_empty() {
                return Err(BehavioralError::InvalidSummary);
            }
            if self.why_it_matters.trim().is_empty() {
                return Err(BehavioralError::InvalidWhyItMatters);
            }
        }
        match self.scope {
            QuietScopeKind::Person if self.person_id.is_none() => {
                Err(BehavioralError::MissingPerson)
            }
            QuietScopeKind::Group if self.conversation_id.is_none() => {
                Err(BehavioralError::MissingConversation)
            }
            _ => Ok(()),
        }
    }
}

/// Why the speak gate is dropping a turn. Logged as `decision_reason=quiet_commitment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietReason {
    pub scope: QuietScopeKind,
    pub person_id: Option<PersonId>,
    pub conversation_id: Option<ConversationId>,
}

/// Planner/generation view of an own-reply promise. Bounded; never quiets speak.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnPromiseBrief {
    pub id: BehavioralItemId,
    pub summary: String,
    pub source_line: String,
    pub due_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub scope: QuietScopeKind,
    pub person_id: Option<PersonId>,
    pub conversation_id: Option<ConversationId>,
}

impl OwnPromiseBrief {
    #[must_use]
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.due_at.is_some_and(|due| due <= now)
    }
}

/// Planner/generation view of an unfinished topic. Bounded; never quiets speak.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenThreadBrief {
    pub id: BehavioralItemId,
    pub key: String,
    pub summary: String,
    pub why_it_matters: String,
    pub source_line: String,
    pub due_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub scope: QuietScopeKind,
    pub person_id: Option<PersonId>,
    pub conversation_id: Option<ConversationId>,
}

impl OpenThreadBrief {
    #[must_use]
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.due_at.is_some_and(|due| due <= now)
    }
}

/// Synchronous, no-IO view used by the speak gate, planner, and follow-ups.
pub trait BehavioralView: Send + Sync {
    fn quiet_reason(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Option<QuietReason>;

    fn open_promises(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Vec<OwnPromiseBrief>;

    fn open_threads(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Vec<OpenThreadBrief>;

    fn followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<OwnPromiseBrief>;

    fn open_thread_followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<OpenThreadBrief>;
}

/// Bounded in-process index. Host loads active rows at boot and upserts on write.
#[derive(Debug, Default)]
pub struct BehavioralIndex {
    items: HashMap<BehavioralItemId, BehavioralItem>,
}

impl BehavioralIndex {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn upsert(&mut self, item: BehavioralItem) -> Result<(), BehavioralError> {
        item.validate()?;
        if !self.items.contains_key(&item.id) && self.items.len() >= MAX_BEHAVIORAL_INDEX {
            self.evict_one();
        }
        self.items.insert(item.id, item);
        Ok(())
    }

    pub fn expire(&mut self, now: DateTime<Utc>) {
        for item in self.items.values_mut() {
            if item.status.is_active() && item.expires_at.is_some_and(|expires| expires <= now) {
                item.lift(LiftedReason::Expired, now);
            }
        }
    }

    pub fn lift_matching(
        &mut self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        reason: LiftedReason,
        now: DateTime<Utc>,
    ) {
        for item in self.items.values_mut() {
            if !item.is_live(now) {
                continue;
            }
            let person_hit = person_id.is_some_and(|person| item.person_id == Some(person));
            let group_hit = item.scope == QuietScopeKind::Group
                && conversation_id.is_some()
                && item.conversation_id == conversation_id;
            if person_hit || group_hit {
                item.lift(reason, now);
            }
        }
    }

    pub fn drop_person(&mut self, person_id: PersonId, now: DateTime<Utc>) {
        for item in self.items.values_mut() {
            if item.person_id == Some(person_id) {
                item.lift(LiftedReason::Erased, now);
            }
        }
    }

    pub fn drop_conversation(&mut self, conversation_id: ConversationId, now: DateTime<Utc>) {
        for item in self.items.values_mut() {
            if item.conversation_id == Some(conversation_id) {
                item.lift(LiftedReason::Erased, now);
            }
        }
    }

    #[must_use]
    pub fn snapshot_active(&self, now: DateTime<Utc>) -> Vec<BehavioralItem> {
        self.items
            .values()
            .filter(|item| item.is_live(now))
            .cloned()
            .collect()
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) fn snapshot_own_promises(&self, now: DateTime<Utc>) -> Vec<BehavioralItem> {
        self.items
            .values()
            .filter(|item| item.is_own_promise(now))
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn snapshot_open_threads(&self, now: DateTime<Utc>) -> Vec<BehavioralItem> {
        self.items
            .values()
            .filter(|item| item.is_open_thread(now))
            .cloned()
            .collect()
    }

    pub fn lift_id(&mut self, id: BehavioralItemId, reason: LiftedReason, now: DateTime<Utc>) {
        if let Some(item) = self.items.get_mut(&id)
            && item.is_active_now(now)
        {
            item.lift(reason, now);
        }
    }

    pub fn restore(&mut self, items: Vec<BehavioralItem>, now: DateTime<Utc>) {
        self.items.clear();
        for item in items {
            if item.is_active_now(now) && item.validate().is_ok() {
                self.items.insert(item.id, item);
            }
        }
    }

    fn evict_one(&mut self) {
        let victim = self
            .items
            .iter()
            .min_by(|(_, left), (_, right)| {
                left.salience
                    .partial_cmp(&right.salience)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| left.created_at.cmp(&right.created_at))
            })
            .map(|(id, _)| *id);
        if let Some(id) = victim {
            self.items.remove(&id);
        }
    }
}

impl BehavioralView for BehavioralIndex {
    fn quiet_reason(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Option<QuietReason> {
        self.items.values().find_map(|item| {
            if !item.is_live(now) {
                return None;
            }
            match item.scope {
                QuietScopeKind::Person if person_id.is_some() && item.person_id == person_id => {
                    Some(QuietReason {
                        scope: QuietScopeKind::Person,
                        person_id: item.person_id,
                        conversation_id: item.conversation_id,
                    })
                }
                QuietScopeKind::Group
                    if conversation_id.is_some() && item.conversation_id == conversation_id =>
                {
                    Some(QuietReason {
                        scope: QuietScopeKind::Group,
                        person_id: None,
                        conversation_id: item.conversation_id,
                    })
                }
                QuietScopeKind::Global => Some(QuietReason {
                    scope: QuietScopeKind::Global,
                    person_id: None,
                    conversation_id: None,
                }),
                _ => None,
            }
        })
    }

    fn open_promises(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Vec<OwnPromiseBrief> {
        let mut briefs: Vec<OwnPromiseBrief> = self
            .items
            .values()
            .filter(|item| item.is_own_promise(now))
            .filter(|item| match item.scope {
                QuietScopeKind::Person => person_id.is_some() && item.person_id == person_id,
                QuietScopeKind::Group => {
                    conversation_id.is_some() && item.conversation_id == conversation_id
                }
                QuietScopeKind::Global => false,
            })
            .map(BehavioralItem::as_brief)
            .collect();
        briefs.sort_by(|left, right| {
            left.due_at
                .cmp(&right.due_at)
                .then_with(|| left.summary.cmp(&right.summary))
        });
        briefs.truncate(MAX_PLANNER_OWN_PROMISES);
        briefs
    }

    fn open_threads(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Vec<OpenThreadBrief> {
        let mut briefs: Vec<OpenThreadBrief> = self
            .items
            .values()
            .filter(|item| item.is_open_thread(now))
            .filter(|item| match item.scope {
                QuietScopeKind::Person => person_id.is_some() && item.person_id == person_id,
                QuietScopeKind::Group => {
                    conversation_id.is_some() && item.conversation_id == conversation_id
                }
                QuietScopeKind::Global => false,
            })
            .map(BehavioralItem::as_open_thread_brief)
            .collect();
        briefs.sort_by(|left, right| {
            left.due_at
                .cmp(&right.due_at)
                .then_with(|| left.key.cmp(&right.key))
                .then_with(|| left.summary.cmp(&right.summary))
        });
        briefs.truncate(MAX_PLANNER_OPEN_THREADS);
        briefs
    }

    fn followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<OwnPromiseBrief> {
        let budget = budget.min(MAX_FOLLOWUPS_DUE);
        let mut briefs: Vec<OwnPromiseBrief> = self
            .items
            .values()
            .filter(|item| item.is_own_promise(now) && item.due_at.is_some_and(|due| due <= now))
            .map(BehavioralItem::as_brief)
            .collect();
        briefs.sort_by(|left, right| {
            left.due_at
                .cmp(&right.due_at)
                .then_with(|| left.summary.cmp(&right.summary))
        });
        briefs.truncate(budget);
        briefs
    }

    fn open_thread_followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<OpenThreadBrief> {
        let budget = budget.min(MAX_OPEN_THREAD_FOLLOWUPS_DUE);
        let mut briefs: Vec<OpenThreadBrief> = self
            .items
            .values()
            .filter(|item| item.is_open_thread(now) && item.due_at.is_some_and(|due| due <= now))
            .map(BehavioralItem::as_open_thread_brief)
            .collect();
        briefs.sort_by(|left, right| {
            left.due_at
                .cmp(&right.due_at)
                .then_with(|| left.key.cmp(&right.key))
                .then_with(|| left.summary.cmp(&right.summary))
        });
        briefs.truncate(budget);
        briefs
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[must_use]
pub fn valid_open_thread_key(key: &str) -> bool {
    let count = key.chars().count();
    if !(2..=MAX_ITEM_KEY_CHARS).contains(&count) {
        return false;
    }
    if key == QUIET_KEY || key == OWN_PROMISE_KEY {
        return false;
    }
    let mut chars = key.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_lowercase())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BehavioralError {
    #[error("unknown behavioral kind {value}")]
    UnknownKind { value: String },
    #[error("unknown behavioral scope {value}")]
    UnknownScope { value: String },
    #[error("unknown behavioral source {value}")]
    UnknownSource { value: String },
    #[error("unknown behavioral status {value}")]
    UnknownStatus { value: String },
    #[error("unknown lifted reason {value}")]
    UnknownLiftedReason { value: String },
    #[error("{field} must be a finite value in 0..=1")]
    OutOfRange { field: &'static str },
    #[error("behavioral item key is empty, too long, or contains NUL")]
    InvalidKey,
    #[error("own-promise summary is empty, too long, or contains NUL")]
    InvalidSummary,
    #[error("own-promise source line is empty, too long, or contains NUL")]
    InvalidSourceLine,
    #[error("open-thread why-it-matters is empty, too long, or contains NUL")]
    InvalidWhyItMatters,
    #[error("person-scoped item requires a person_id")]
    MissingPerson,
    #[error("group-scoped item requires a conversation_id")]
    MissingConversation,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn quiet_reason_is_live_for_a_person_boundary_until_it_expires_or_is_lifted() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let conversation = ConversationId::new();
        let now = Utc::now();
        let item = BehavioralItem::quiet_boundary(
            QuietScopeKind::Person,
            Some(person),
            Some(conversation),
            BehavioralSource::UserUtterance,
            now,
            now + Duration::hours(4),
            0.9,
        );
        index.upsert(item).expect("valid item");
        assert!(
            index
                .quiet_reason(Some(person), Some(conversation), now)
                .is_some()
        );
        assert!(
            index
                .quiet_reason(Some(PersonId::new()), Some(conversation), now)
                .is_none(),
            "another person in the same group must not inherit a person boundary"
        );

        index.expire(now + Duration::hours(5));
        assert!(
            index
                .quiet_reason(Some(person), Some(conversation), now + Duration::hours(5))
                .is_none()
        );
    }

    #[test]
    fn group_scope_quiets_everyone_in_the_conversation() {
        let mut index = BehavioralIndex::new();
        let conversation = ConversationId::new();
        let now = Utc::now();
        index
            .upsert(BehavioralItem::quiet_boundary(
                QuietScopeKind::Group,
                None,
                Some(conversation),
                BehavioralSource::UserUtterance,
                now,
                now + Duration::hours(1),
                0.85,
            ))
            .expect("valid");
        assert!(
            index
                .quiet_reason(Some(PersonId::new()), Some(conversation), now)
                .is_some()
        );
        assert!(
            index
                .quiet_reason(None, Some(ConversationId::new()), now)
                .is_none()
        );
    }

    #[test]
    fn reengagement_lifts_the_live_items_and_survives_a_restore() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let item = BehavioralItem::quiet_boundary(
            QuietScopeKind::Person,
            Some(person),
            None,
            BehavioralSource::EvidenceModel,
            now,
            now + Duration::hours(4),
            0.95,
        );
        index.upsert(item).expect("valid");
        index.lift_matching(Some(person), None, LiftedReason::Reengaged, now);
        assert!(index.quiet_reason(Some(person), None, now).is_none());

        let snapshot = index.snapshot_active(now);
        assert!(snapshot.is_empty());
        let restored_rows = vec![BehavioralItem::quiet_promise(
            QuietScopeKind::Person,
            Some(person),
            None,
            now,
            now + Duration::minutes(30),
            0.8,
        )];
        let mut restored = BehavioralIndex::new();
        restored.restore(restored_rows, now);
        assert!(restored.quiet_reason(Some(person), None, now).is_some());
    }

    #[test]
    fn kinds_are_named_for_the_new_table_and_leave_room_for_later_types() {
        assert_eq!(BehavioralKind::ALL.len(), 7);
        assert!(BehavioralKind::Boundary.quiets_speak());
        assert!(BehavioralKind::Promise.quiets_speak());
        assert!(!BehavioralKind::Feeling.quiets_speak());
        assert_eq!(
            "open_thread".parse::<BehavioralKind>().unwrap(),
            BehavioralKind::OpenThread
        );
    }

    #[test]
    fn an_own_promise_surfaces_and_comes_due_without_quieting_speak() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let conversation = ConversationId::new();
        let now = Utc::now();
        let item = BehavioralItem::own_promise(
            QuietScopeKind::Person,
            Some(person),
            Some(conversation),
            "明天提醒你带伞".to_owned(),
            "明天提醒你".to_owned(),
            now,
            Some(now + Duration::hours(2)),
            Some(now + Duration::days(2)),
            0.9,
        );
        index.upsert(item).expect("valid own promise");
        assert!(
            index
                .quiet_reason(Some(person), Some(conversation), now)
                .is_none(),
            "own promises must not quiet the speak gate"
        );
        let open = index.open_promises(Some(person), Some(conversation), now);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].summary, "明天提醒你带伞");
        assert_eq!(index.snapshot_own_promises(now).len(), 1);
        assert!(index.followups_due(now, 4).is_empty());
        assert_eq!(index.followups_due(now + Duration::hours(3), 4).len(), 1);
    }

    #[test]
    fn fulfilling_an_own_promise_drops_it_from_the_open_set() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let item = BehavioralItem::own_promise(
            QuietScopeKind::Person,
            Some(person),
            None,
            "下次不叫小笨蛋".to_owned(),
            "好，我下次不叫你小笨蛋了".to_owned(),
            now,
            None,
            Some(now + Duration::days(7)),
            0.85,
        );
        let id = item.id;
        index.upsert(item).expect("valid");
        index.lift_id(id, LiftedReason::Fulfilled, now);
        assert!(index.open_promises(Some(person), None, now).is_empty());
        assert_eq!(LiftedReason::Fulfilled.as_str(), "fulfilled");
        assert_eq!(
            "fulfilled".parse::<LiftedReason>().unwrap(),
            LiftedReason::Fulfilled
        );
    }

    #[test]
    fn restore_keeps_own_promises_and_still_quiets_only_from_quiet_keys() {
        let person = PersonId::new();
        let now = Utc::now();
        let rows = vec![
            BehavioralItem::quiet_boundary(
                QuietScopeKind::Person,
                Some(person),
                None,
                BehavioralSource::UserUtterance,
                now,
                now + Duration::hours(4),
                0.9,
            ),
            BehavioralItem::own_promise(
                QuietScopeKind::Person,
                Some(person),
                None,
                "等我查一下再告诉你".to_owned(),
                "等我查一下再告诉你".to_owned(),
                now,
                Some(now + Duration::minutes(30)),
                Some(now + Duration::hours(12)),
                0.8,
            ),
        ];
        let mut restored = BehavioralIndex::new();
        restored.restore(rows, now);
        assert!(restored.quiet_reason(Some(person), None, now).is_some());
        assert_eq!(restored.open_promises(Some(person), None, now).len(), 1);
    }

    fn sample_open_thread(person: PersonId, key: &str, now: DateTime<Utc>) -> BehavioralItem {
        BehavioralItem::open_thread(
            QuietScopeKind::Person,
            Some(person),
            None,
            key.to_owned(),
            "明天有考试".to_owned(),
            "对方紧张，过后再问一声更自然".to_owned(),
            "我明天考试".to_owned(),
            now,
            Some(now + Duration::hours(20)),
            Some(now + Duration::days(3)),
            0.9,
        )
    }

    #[test]
    fn an_open_thread_surfaces_and_comes_due_without_quieting_speak() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let item = sample_open_thread(person, "exam", now);
        index.upsert(item).expect("valid open thread");
        assert!(
            index.quiet_reason(Some(person), None, now).is_none(),
            "open threads must not quiet the speak gate"
        );
        let open = index.open_threads(Some(person), None, now);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].key, "exam");
        assert_eq!(open[0].why_it_matters, "对方紧张，过后再问一声更自然");
        assert_eq!(index.snapshot_open_threads(now).len(), 1);
        assert!(index.open_thread_followups_due(now, 2).is_empty());
        assert_eq!(
            index
                .open_thread_followups_due(now + Duration::hours(21), 2)
                .len(),
            1
        );
    }

    #[test]
    fn resolving_an_open_thread_drops_it_and_expiry_does_too() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let item = sample_open_thread(person, "trip", now);
        let id = item.id;
        index.upsert(item).expect("valid");
        index.lift_id(id, LiftedReason::Fulfilled, now);
        assert!(index.open_threads(Some(person), None, now).is_empty());

        let live = sample_open_thread(person, "cold", now);
        index.upsert(live).expect("valid");
        index.expire(now + Duration::days(4));
        assert!(
            index
                .open_threads(Some(person), None, now + Duration::days(4))
                .is_empty()
        );
    }

    #[test]
    fn open_thread_keys_reject_reserved_and_non_slug_values() {
        assert!(valid_open_thread_key("exam"));
        assert!(valid_open_thread_key("osaka_trip"));
        assert!(!valid_open_thread_key("own"));
        assert!(!valid_open_thread_key("quiet"));
        assert!(!valid_open_thread_key("Exam"));
        assert!(!valid_open_thread_key("明天考试"));
        assert!(!valid_open_thread_key("a"));
    }
}
