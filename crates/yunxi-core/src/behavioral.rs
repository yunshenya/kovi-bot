//! Behavioral memory: typed items that change whether she speaks.
//!
//! Long-term `yunxi_memories` rows are retrieval labels. They do not enter the
//! speak gate. This module is the opposite: a bounded, synchronously readable
//! index of **commitments and boundaries**. Quiet-commitment is the first
//! kind pair (`Boundary` from the user, `Promise` from her honoring it).
//! Own-reply **promises** (`key = own`) are the second: they do not quiet the
//! speak gate; they surface to planning/generation and can come due as follow-ups.
//! **Open threads** (`kind = open_thread`) are unfinished topics a later
//! follow-up can bring back. They never quiet the speak gate.
//! Feelings (`kind=feeling`) are lasting warmth, hurt, awkwardness, or missing
//! someone. They never quiet the speak gate. They apply a **bounded multiplier**
//! to unsolicited / continuation chance and to proactive eligibility. Quiet
//! commitment, night hours, daily limits, and cooldowns stay hard gates.
//! **Episodes** (`kind=episode`) are dated shared experiences with a person or
//! a group. They never quiet the speak gate. They hydrate as Data with a
//! relative-time label so she can recall them naturally. They are **not**
//! Mind `yunxi_episodes` or long-term `yunxi_memories` rows: those stay the
//! reflective / retrieval stores; this kind is the living timeline the planner
//! can read. Later kinds (`Fact`, `Preference`) share the same record shape
//! so the gate does not grow a second ledger.
//!
//! Persistence lives in the host (`CREATE TABLE IF NOT EXISTS`). Core owns the
//! types, validation, and the in-process index.

use crate::{BehavioralItemId, ConversationId, PersonId};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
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
/// Hard cap on feeling briefs one planner turn may see.
pub const MAX_PLANNER_FEELINGS: usize = 6;
/// Hard cap on live feelings kept per person or group.
pub const MAX_FEELINGS_PER_TARGET: usize = 4;
/// Hard cap on episode briefs one planner turn may see.
pub const MAX_PLANNER_EPISODES: usize = 3;
/// Hard cap on live episodes kept per person or group.
pub const MAX_EPISODES_PER_TARGET: usize = 8;
/// Hard cap on due episode callbacks returned by one follow-up scan.
pub const MAX_EPISODE_FOLLOWUPS_DUE: usize = 1;
/// Default salience at or above which an episode does not decay and resists eviction.
pub const EPISODE_PROTECTED_SALIENCE: f32 = 0.7;
const MAX_EPISODE_RELATED: usize = 8;
const MAX_EPISODE_PARTICIPANTS: usize = 8;
const MAX_ITEM_KEY_CHARS: usize = 32;
const MAX_OWN_PROMISE_SUMMARY_CHARS: usize = 120;
const MAX_OWN_PROMISE_SOURCE_CHARS: usize = 200;
const MAX_WHY_IT_MATTERS_CHARS: usize = 160;
const MAX_FEELING_SUMMARY_CHARS: usize = 120;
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

/// Lasting feeling toward a person or a group's atmosphere.
///
/// Stored as `BehavioralItem.key`. Gates match this enum, never user text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeelingKind {
    Warmth,
    Hurt,
    Annoyance,
    Awkwardness,
    Missing,
}

impl FeelingKind {
    pub const ALL: [Self; 5] = [
        Self::Warmth,
        Self::Hurt,
        Self::Annoyance,
        Self::Awkwardness,
        Self::Missing,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warmth => "warmth",
            Self::Hurt => "hurt",
            Self::Annoyance => "annoyance",
            Self::Awkwardness => "awkwardness",
            Self::Missing => "missing",
        }
    }

    #[must_use]
    pub const fn expected_valence_sign(self) -> i8 {
        match self {
            Self::Warmth => 1,
            Self::Hurt | Self::Annoyance | Self::Awkwardness => -1,
            Self::Missing => 0,
        }
    }
}

impl std::str::FromStr for FeelingKind {
    type Err = BehavioralError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "warmth" => Ok(Self::Warmth),
            "hurt" => Ok(Self::Hurt),
            "annoyance" => Ok(Self::Annoyance),
            "awkwardness" => Ok(Self::Awkwardness),
            "missing" => Ok(Self::Missing),
            _ => Err(BehavioralError::UnknownFeelingKind {
                value: value.to_owned(),
            }),
        }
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
    /// Signed affect for feelings (`-1..=1`). Zero on quiet / own-promise rows.
    #[serde(default)]
    pub valence: f32,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub lifted_reason: Option<LiftedReason>,
    pub status: BehavioralStatus,
    /// Short machine key (`quiet`, `own`, `warmth`, …). Never the raw user text.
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
    /// Episode window start. Empty on other kinds.
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    /// Episode window end. Empty on other kinds.
    #[serde(default)]
    pub ended_at: Option<DateTime<Utc>>,
    /// Linked feeling / thread / promise ids. Empty on other kinds.
    #[serde(default)]
    pub related_ids: Vec<BehavioralItemId>,
    /// Pseudonymous participants. Empty on other kinds.
    #[serde(default)]
    pub participant_ids: Vec<PersonId>,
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
            valence: 0.0,
            created_at,
            expires_at: Some(expires_at),
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: QUIET_KEY.to_owned(),
            summary: String::new(),
            source_line: String::new(),
            due_at: None,
            why_it_matters: String::new(),
            started_at: None,
            ended_at: None,
            related_ids: Vec::new(),
            participant_ids: Vec::new(),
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
            valence: 0.0,
            created_at,
            expires_at: Some(expires_at),
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: QUIET_KEY.to_owned(),
            summary: String::new(),
            source_line: String::new(),
            due_at: None,
            why_it_matters: String::new(),
            started_at: None,
            ended_at: None,
            related_ids: Vec::new(),
            participant_ids: Vec::new(),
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
            valence: 0.0,
            created_at,
            expires_at,
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: OWN_PROMISE_KEY.to_owned(),
            summary: truncate_chars(&summary, MAX_OWN_PROMISE_SUMMARY_CHARS),
            source_line: truncate_chars(&source_line, MAX_OWN_PROMISE_SOURCE_CHARS),
            due_at,
            why_it_matters: String::new(),
            started_at: None,
            ended_at: None,
            related_ids: Vec::new(),
            participant_ids: Vec::new(),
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
            valence: 0.0,
            created_at,
            expires_at,
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: truncate_chars(&key, MAX_ITEM_KEY_CHARS),
            summary: truncate_chars(&summary, MAX_OWN_PROMISE_SUMMARY_CHARS),
            source_line: truncate_chars(&source_line, MAX_OWN_PROMISE_SOURCE_CHARS),
            due_at,
            why_it_matters: truncate_chars(&why_it_matters, MAX_WHY_IT_MATTERS_CHARS),
            started_at: None,
            ended_at: None,
            related_ids: Vec::new(),
            participant_ids: Vec::new(),
        }
    }

    /// A lasting feeling toward a person or a group's atmosphere.
    ///
    /// Never quiets the speak gate. Intensity lives in [`Self::salience`] and
    /// decays from [`Self::created_at`] using the crate-wide exponential
    /// retention formula.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn feeling(
        kind: FeelingKind,
        scope: QuietScopeKind,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        valence: f32,
        intensity: f32,
        summary: String,
        created_at: DateTime<Utc>,
        confidence: f32,
    ) -> Self {
        Self {
            id: BehavioralItemId::new(),
            kind: BehavioralKind::Feeling,
            scope,
            person_id,
            conversation_id,
            source: BehavioralSource::EvidenceModel,
            salience: intensity.clamp(0.0, 1.0),
            confidence: confidence.clamp(0.0, 1.0),
            valence: valence.clamp(-1.0, 1.0),
            created_at,
            expires_at: None,
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: kind.as_str().to_owned(),
            summary: truncate_chars(&summary, MAX_FEELING_SUMMARY_CHARS),
            source_line: String::new(),
            due_at: None,
            why_it_matters: String::new(),
            started_at: None,
            ended_at: None,
            related_ids: Vec::new(),
            participant_ids: Vec::new(),
        }
    }

    /// A dated shared experience with a person or a group.
    ///
    /// Never quiets the speak gate. Salience decays from [`Self::ended_at`]
    /// (falling back to [`Self::created_at`]) unless it is at or above the
    /// protected threshold.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn episode(
        scope: QuietScopeKind,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        key: String,
        summary: String,
        valence: f32,
        salience: f32,
        started_at: DateTime<Utc>,
        ended_at: DateTime<Utc>,
        related_ids: Vec<BehavioralItemId>,
        participant_ids: Vec<PersonId>,
        created_at: DateTime<Utc>,
        due_at: Option<DateTime<Utc>>,
        expires_at: Option<DateTime<Utc>>,
        confidence: f32,
    ) -> Self {
        let (started_at, ended_at) = if ended_at < started_at {
            (ended_at, started_at)
        } else {
            (started_at, ended_at)
        };
        let mut participants = participant_ids;
        if participants.is_empty()
            && let Some(person) = person_id
        {
            participants.push(person);
        }
        participants.truncate(MAX_EPISODE_PARTICIPANTS);
        let mut related = related_ids;
        related.truncate(MAX_EPISODE_RELATED);
        Self {
            id: BehavioralItemId::new(),
            kind: BehavioralKind::Episode,
            scope,
            person_id,
            conversation_id,
            source: BehavioralSource::EvidenceModel,
            salience: salience.clamp(0.0, 1.0),
            confidence: confidence.clamp(0.0, 1.0),
            valence: valence.clamp(-1.0, 1.0),
            created_at,
            expires_at,
            lifted_reason: None,
            status: BehavioralStatus::Active,
            key: truncate_chars(&key, MAX_ITEM_KEY_CHARS),
            summary: truncate_chars(&summary, MAX_OWN_PROMISE_SUMMARY_CHARS),
            source_line: String::new(),
            due_at,
            why_it_matters: String::new(),
            started_at: Some(started_at),
            ended_at: Some(ended_at),
            related_ids: related,
            participant_ids: participants,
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

    fn feeling_kind(&self) -> Option<FeelingKind> {
        if self.kind != BehavioralKind::Feeling {
            return None;
        }
        self.key.parse().ok()
    }

    #[must_use]
    pub fn is_feeling(&self, now: DateTime<Utc>) -> bool {
        self.is_active_now(now) && self.feeling_kind().is_some()
    }

    #[must_use]
    pub fn is_episode(&self, now: DateTime<Utc>) -> bool {
        self.is_active_now(now)
            && self.kind == BehavioralKind::Episode
            && valid_open_thread_key(&self.key)
    }

    #[must_use]
    pub fn is_protected_episode(&self) -> bool {
        self.kind == BehavioralKind::Episode
            && self.salience + f32::EPSILON >= EPISODE_PROTECTED_SALIENCE
    }

    #[must_use]
    fn episode_anchor(&self) -> DateTime<Utc> {
        self.ended_at.or(self.started_at).unwrap_or(self.created_at)
    }

    #[must_use]
    pub fn decayed_episode_salience(&self, now: DateTime<Utc>, params: &EpisodeScaleParams) -> f32 {
        if self.is_protected_episode() {
            return self.salience.clamp(0.0, 1.0);
        }
        let elapsed = now
            .signed_duration_since(self.episode_anchor())
            .to_std()
            .unwrap_or(std::time::Duration::ZERO);
        let retention =
            crate::executive::plan::exponential_retention(elapsed, params.half_life_secs);
        (self.salience * retention as f32).clamp(0.0, 1.0)
    }

    #[must_use]
    pub fn as_episode_brief(
        &self,
        now: DateTime<Utc>,
        params: &EpisodeScaleParams,
    ) -> Option<EpisodeBrief> {
        if !self.is_episode(now) {
            return None;
        }
        let salience = self.decayed_episode_salience(now, params);
        if salience < params.salience_floor && !self.is_protected_episode() {
            return None;
        }
        Some(EpisodeBrief {
            id: self.id,
            key: self.key.clone(),
            summary: self.summary.clone(),
            valence: self.valence,
            salience,
            started_at: self.started_at.unwrap_or(self.created_at),
            ended_at: self.ended_at.unwrap_or(self.created_at),
            due_at: self.due_at,
            scope: self.scope,
            person_id: self.person_id,
            conversation_id: self.conversation_id,
            related_ids: self.related_ids.clone(),
            participant_ids: self.participant_ids.clone(),
            protected: self.is_protected_episode(),
        })
    }

    pub fn clear_due(&mut self) {
        self.due_at = None;
    }

    #[must_use]
    fn decayed_intensity(&self, now: DateTime<Utc>, half_life_secs: f64) -> f32 {
        let elapsed = now
            .signed_duration_since(self.created_at)
            .to_std()
            .unwrap_or(std::time::Duration::ZERO);
        let retention = crate::executive::plan::exponential_retention(elapsed, half_life_secs);
        (self.salience * retention as f32).clamp(0.0, 1.0)
    }

    #[must_use]
    pub fn as_feeling_brief(
        &self,
        now: DateTime<Utc>,
        half_life_secs: f64,
    ) -> Option<FeelingBrief> {
        let kind = self.feeling_kind()?;
        if !self.is_active_now(now) {
            return None;
        }
        Some(FeelingBrief {
            id: self.id,
            kind,
            valence: self.valence,
            intensity: self.decayed_intensity(now, half_life_secs),
            summary: self.summary.clone(),
            confidence: self.confidence,
            scope: self.scope,
            person_id: self.person_id,
            conversation_id: self.conversation_id,
        })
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
        if !self.valence.is_finite() || !(-1.0..=1.0).contains(&self.valence) {
            return Err(BehavioralError::SignedOutOfRange { field: "valence" });
        }
        if !matches!(self.kind, BehavioralKind::Feeling | BehavioralKind::Episode)
            && self.valence != 0.0
        {
            return Err(BehavioralError::SignedOutOfRange { field: "valence" });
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
        if self.kind == BehavioralKind::Feeling {
            let feeling = self.feeling_kind().ok_or(BehavioralError::InvalidKey)?;
            if self.summary.trim().is_empty() {
                return Err(BehavioralError::InvalidSummary);
            }
            let sign = feeling.expected_valence_sign();
            if sign > 0 && self.valence <= 0.0 {
                return Err(BehavioralError::SignedOutOfRange { field: "valence" });
            }
            if sign < 0 && self.valence >= 0.0 {
                return Err(BehavioralError::SignedOutOfRange { field: "valence" });
            }
        }
        if self.kind == BehavioralKind::Episode {
            if !valid_open_thread_key(&self.key) {
                return Err(BehavioralError::InvalidKey);
            }
            if self.summary.trim().is_empty() {
                return Err(BehavioralError::InvalidSummary);
            }
            if self.related_ids.len() > MAX_EPISODE_RELATED
                || self.participant_ids.len() > MAX_EPISODE_PARTICIPANTS
            {
                return Err(BehavioralError::InvalidKey);
            }
            if let (Some(start), Some(end)) = (self.started_at, self.ended_at)
                && end < start
            {
                return Err(BehavioralError::InvalidSummary);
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

/// Planner / generation view of a decayed feeling. Never quiets speak.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeelingBrief {
    pub id: BehavioralItemId,
    pub kind: FeelingKind,
    pub valence: f32,
    pub intensity: f32,
    pub summary: String,
    pub confidence: f32,
    pub scope: QuietScopeKind,
    pub person_id: Option<PersonId>,
    pub conversation_id: Option<ConversationId>,
}

/// Planner / generation view of a dated shared experience. Never quiets speak.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeBrief {
    pub id: BehavioralItemId,
    pub key: String,
    pub summary: String,
    pub valence: f32,
    pub salience: f32,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub due_at: Option<DateTime<Utc>>,
    pub scope: QuietScopeKind,
    pub person_id: Option<PersonId>,
    pub conversation_id: Option<ConversationId>,
    pub related_ids: Vec<BehavioralItemId>,
    pub participant_ids: Vec<PersonId>,
    pub protected: bool,
}

impl EpisodeBrief {
    #[must_use]
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.due_at.is_some_and(|due| due <= now)
    }
}

impl OpenThreadBrief {
    #[must_use]
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.due_at.is_some_and(|due| due <= now)
    }
}

/// Conservative knobs for feeling decay and speak / proactive multipliers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeelingScaleParams {
    pub enabled: bool,
    pub half_life_secs: f64,
    pub intensity_floor: f32,
    pub speak_min_scale: f32,
    pub speak_max_scale: f32,
    pub proactive_min_scale: f32,
    pub proactive_max_scale: f32,
    pub warmth_speak_gain: f32,
    pub hurt_speak_penalty: f32,
    pub annoyance_speak_penalty: f32,
    pub awkwardness_speak_penalty: f32,
    pub warmth_proactive_gain: f32,
    pub hurt_proactive_penalty: f32,
    pub missing_proactive_gain: f32,
}

impl Default for FeelingScaleParams {
    fn default() -> Self {
        Self {
            enabled: true,
            half_life_secs: 3.0 * 24.0 * 3600.0,
            intensity_floor: 0.05,
            speak_min_scale: 0.75,
            speak_max_scale: 1.12,
            proactive_min_scale: 0.70,
            proactive_max_scale: 1.15,
            warmth_speak_gain: 0.10,
            hurt_speak_penalty: 0.18,
            annoyance_speak_penalty: 0.14,
            awkwardness_speak_penalty: 0.16,
            warmth_proactive_gain: 0.06,
            hurt_proactive_penalty: 0.20,
            missing_proactive_gain: 0.12,
        }
    }
}

impl FeelingScaleParams {
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// Conservative knobs for episode decay, ranking, and hydration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EpisodeScaleParams {
    pub enabled: bool,
    pub half_life_secs: f64,
    pub salience_floor: f32,
    pub protected_salience: f32,
    pub salience_weight: f32,
    pub recency_weight: f32,
    pub link_weight: f32,
    pub hydrate_limit: usize,
}

impl Default for EpisodeScaleParams {
    fn default() -> Self {
        Self {
            enabled: true,
            half_life_secs: 90.0 * 24.0 * 3600.0,
            salience_floor: 0.08,
            protected_salience: EPISODE_PROTECTED_SALIENCE,
            salience_weight: 0.60,
            recency_weight: 0.25,
            link_weight: 0.15,
            hydrate_limit: MAX_PLANNER_EPISODES,
        }
    }
}

impl EpisodeScaleParams {
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// Rank already-stored episodes by decayed salience, a light recency term,
/// and whether they already link a living feeling / thread / promise.
///
/// Relevance does **not** scan inbound text. Linking is structural (ids).
#[must_use]
pub fn rank_episodes(
    mut episodes: Vec<EpisodeBrief>,
    now: DateTime<Utc>,
    linked_ids: &[BehavioralItemId],
    params: &EpisodeScaleParams,
) -> Vec<EpisodeBrief> {
    if !params.enabled {
        return Vec::new();
    }
    episodes.sort_by(|left, right| {
        episode_score(right, now, linked_ids, params)
            .partial_cmp(&episode_score(left, now, linked_ids, params))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| right.ended_at.cmp(&left.ended_at))
            .then_with(|| left.key.cmp(&right.key))
    });
    episodes.truncate(params.hydrate_limit.min(MAX_PLANNER_EPISODES));
    episodes
}

fn episode_score(
    episode: &EpisodeBrief,
    now: DateTime<Utc>,
    linked_ids: &[BehavioralItemId],
    params: &EpisodeScaleParams,
) -> f32 {
    let days = now
        .signed_duration_since(episode.ended_at)
        .num_seconds()
        .max(0) as f32
        / 86_400.0;
    let recency = 1.0 / (1.0 + days / 7.0);
    let linked = episode.related_ids.iter().any(|id| linked_ids.contains(id));
    params.salience_weight * episode.salience
        + params.recency_weight * recency
        + if linked { params.link_weight } else { 0.0 }
}

/// Deterministic Chinese relative-time label for Data hydration (UTC+8).
///
/// This is a clock fact, not a user-facing reply template.
#[must_use]
pub fn relative_time_zh(when: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let Some(offset) = chrono::FixedOffset::east_opt(8 * 3600) else {
        return "之前".to_owned();
    };
    let when_local = when.with_timezone(&offset);
    let now_local = now.with_timezone(&offset);
    let elapsed = now.signed_duration_since(when);
    if elapsed.num_seconds() < 3 * 60 {
        return "刚才".to_owned();
    }
    let days = (now_local.date_naive() - when_local.date_naive()).num_days();
    let part = day_part_zh(when_local.hour());
    match days {
        ..=-1 => "刚才".to_owned(),
        0 => format!("今天{part}"),
        1 => format!("昨天{part}"),
        2 => format!("前天{part}"),
        3..=6 => format!("{days}天前"),
        7..=13 => format!("上周{}{part}", weekday_zh(when_local.weekday())),
        14..=44 => format!("{days}天前"),
        _ => {
            let months = month_span(when_local, now_local);
            if months < 12 {
                format!("{months}个月前")
            } else if months < 24 {
                "去年".to_owned()
            } else {
                format!("{}年前", months / 12)
            }
        }
    }
}

fn day_part_zh(hour: u32) -> &'static str {
    match hour {
        0..6 => "凌晨",
        6..12 => "早上",
        12..18 => "下午",
        _ => "晚上",
    }
}

fn weekday_zh(weekday: chrono::Weekday) -> &'static str {
    match weekday {
        chrono::Weekday::Mon => "一",
        chrono::Weekday::Tue => "二",
        chrono::Weekday::Wed => "三",
        chrono::Weekday::Thu => "四",
        chrono::Weekday::Fri => "五",
        chrono::Weekday::Sat => "六",
        chrono::Weekday::Sun => "日",
    }
}

fn month_span(
    when: chrono::DateTime<chrono::FixedOffset>,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> i32 {
    (now.year() - when.year()) * 12 + (now.month() as i32 - when.month() as i32)
}

/// Whether two already-extracted episodes are the same shared experience.
#[must_use]
pub fn episodes_are_near_duplicates(left: &BehavioralItem, right: &BehavioralItem) -> bool {
    if left.kind != BehavioralKind::Episode || right.kind != BehavioralKind::Episode {
        return false;
    }
    if !same_episode_owner(left, right) {
        return false;
    }
    if left.key == right.key {
        return true;
    }
    let left_summary = normalize_episode_summary(&left.summary);
    let right_summary = normalize_episode_summary(&right.summary);
    if left_summary == right_summary {
        return true;
    }
    episode_summary_jaccard(&left_summary, &right_summary) >= 0.8
}

fn same_episode_owner(left: &BehavioralItem, right: &BehavioralItem) -> bool {
    left.scope == right.scope
        && left.person_id == right.person_id
        && left.conversation_id == right.conversation_id
}

fn normalize_episode_summary(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '，' && *ch != '。' && *ch != ',' && *ch != '.')
        .flat_map(char::to_lowercase)
        .collect()
}

fn episode_summary_jaccard(left: &str, right: &str) -> f32 {
    if left.chars().count() < 8 || right.chars().count() < 8 {
        return 0.0;
    }
    let left_grams = char_bigrams(left);
    let right_grams = char_bigrams(right);
    if left_grams.is_empty() || right_grams.is_empty() {
        return 0.0;
    }
    let intersection = left_grams
        .iter()
        .filter(|gram| right_grams.contains(*gram))
        .count();
    let union = left_grams.len() + right_grams.len() - intersection;
    if union == 0 {
        0.0
    } else {
        intersection as f32 / union as f32
    }
}

fn char_bigrams(value: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = value.chars().collect();
    chars.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

/// Whether an idle / overflow boundary is ready to consolidate a burst.
#[must_use]
pub fn episode_burst_ready(
    turn_count: usize,
    last_at: DateTime<Utc>,
    now: DateTime<Utc>,
    idle_gap: chrono::Duration,
    min_turns: usize,
    max_turns: usize,
) -> bool {
    if turn_count == 0 || min_turns == 0 {
        return false;
    }
    if turn_count >= max_turns.max(min_turns) {
        return true;
    }
    turn_count >= min_turns && now.signed_duration_since(last_at) >= idle_gap
}

/// Bounded speak / interjection multiplier. Kill switch and empty input are 1.0.
#[must_use]
pub fn feeling_speak_scale(feelings: &[FeelingBrief], params: &FeelingScaleParams) -> f32 {
    if !params.enabled || feelings.is_empty() {
        return 1.0;
    }
    let mut delta = 0.0_f32;
    for feeling in feelings {
        if feeling.intensity < params.intensity_floor {
            continue;
        }
        let weight = feeling.intensity * feeling.confidence;
        match feeling.kind {
            FeelingKind::Warmth => delta += params.warmth_speak_gain * weight,
            FeelingKind::Hurt => delta -= params.hurt_speak_penalty * weight,
            FeelingKind::Annoyance => delta -= params.annoyance_speak_penalty * weight,
            FeelingKind::Awkwardness => delta -= params.awkwardness_speak_penalty * weight,
            FeelingKind::Missing => {}
        }
    }
    (1.0 + delta).clamp(params.speak_min_scale, params.speak_max_scale)
}

/// Bounded proactive-eligibility multiplier. `missing` can raise it slightly.
#[must_use]
pub fn feeling_proactive_scale(feelings: &[FeelingBrief], params: &FeelingScaleParams) -> f32 {
    if !params.enabled || feelings.is_empty() {
        return 1.0;
    }
    let mut delta = 0.0_f32;
    for feeling in feelings {
        if feeling.intensity < params.intensity_floor {
            continue;
        }
        let weight = feeling.intensity * feeling.confidence;
        match feeling.kind {
            FeelingKind::Warmth => delta += params.warmth_proactive_gain * weight,
            FeelingKind::Missing => delta += params.missing_proactive_gain * weight,
            FeelingKind::Hurt | FeelingKind::Annoyance | FeelingKind::Awkwardness => {
                delta -= params.hurt_proactive_penalty * weight;
            }
        }
    }
    (1.0 + delta).clamp(params.proactive_min_scale, params.proactive_max_scale)
}

/// Combine tension/cooling (already 0..=1) with a feeling multiplier.
///
/// The product is clamped so warmth can recover a cooled chance and slightly
/// raise a neutral one, but never run away.
#[must_use]
pub fn combine_interjection_scales(tension_cooling: f32, feeling: f32) -> f32 {
    (tension_cooling.clamp(0.0, 1.0) * feeling).clamp(0.0, 1.15)
}

/// Hard gates that feelings must never reopen.
#[must_use]
pub const fn feeling_hard_gates_block(
    quiet: bool,
    night: bool,
    cooldown: bool,
    daily_limit: bool,
) -> bool {
    quiet || night || cooldown || daily_limit
}

/// Apply a feeling multiplier to a 0..=100 chance. Hard gates stay closed.
#[must_use]
pub fn modulate_gated_percent(
    percent: f32,
    feeling_scale: f32,
    quiet: bool,
    night: bool,
    cooldown: bool,
    daily_limit: bool,
) -> f32 {
    if feeling_hard_gates_block(quiet, night, cooldown, daily_limit) {
        return 0.0;
    }
    (percent.clamp(0.0, 100.0) * feeling_scale).clamp(0.0, 100.0)
}

/// Audit fragment recorded in logs / `decision_reason`.
#[must_use]
pub fn feeling_scale_reason(feelings: &[FeelingBrief], scale: f32) -> String {
    let mut parts: Vec<String> = feelings
        .iter()
        .filter(|feeling| feeling.intensity > 0.0)
        .map(|feeling| format!("{}:{:.2}", feeling.kind.as_str(), feeling.intensity))
        .collect();
    parts.sort();
    if parts.is_empty() {
        format!("feeling_scale={scale:.2}")
    } else {
        format!("feeling_scale={scale:.2} feelings={}", parts.join(","))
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

    fn feelings(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
        params: &FeelingScaleParams,
    ) -> Vec<FeelingBrief>;

    fn episodes(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
        params: &EpisodeScaleParams,
    ) -> Vec<EpisodeBrief>;

    fn episode_followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<EpisodeBrief>;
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

    #[must_use]
    pub fn get(&self, id: BehavioralItemId) -> Option<&BehavioralItem> {
        self.items.get(&id)
    }

    pub fn upsert(&mut self, item: BehavioralItem) -> Result<(), BehavioralError> {
        item.validate()?;
        if !self.items.contains_key(&item.id) && self.items.len() >= MAX_BEHAVIORAL_INDEX {
            self.evict_one();
        }
        self.items.insert(item.id, item);
        Ok(())
    }

    /// Insert or merge a feeling. Same `(kind, scope, person/group)` collapses
    /// into one row so the index cannot accumulate duplicates per person.
    pub fn upsert_feeling(
        &mut self,
        incoming: BehavioralItem,
        now: DateTime<Utc>,
        params: &FeelingScaleParams,
    ) -> Result<BehavioralItem, BehavioralError> {
        if incoming.feeling_kind().is_none() {
            return Err(BehavioralError::InvalidKey);
        }
        incoming.validate()?;
        let merged = if let Some(existing) = self
            .items
            .values()
            .find(|item| feelings_are_same_target(item, &incoming) && item.is_feeling(now))
            .cloned()
        {
            merge_feelings(existing, incoming, now, params.half_life_secs)
        } else {
            incoming
        };
        merged.validate()?;
        self.drop_excess_feelings_for_target(&merged, now, params);
        if !self.items.contains_key(&merged.id) && self.items.len() >= MAX_BEHAVIORAL_INDEX {
            self.evict_one();
        }
        self.items.insert(merged.id, merged.clone());
        Ok(merged)
    }

    /// Insert or merge an episode. Same owner + key / near-duplicate summary
    /// collapses into one row. Caps drop the weakest unprotected episode first.
    pub fn upsert_episode(
        &mut self,
        incoming: BehavioralItem,
        now: DateTime<Utc>,
        params: &EpisodeScaleParams,
        max_per_target: usize,
        max_total: usize,
    ) -> Result<BehavioralItem, BehavioralError> {
        if incoming.kind != BehavioralKind::Episode {
            return Err(BehavioralError::InvalidKey);
        }
        incoming.validate()?;
        let merged = if let Some(existing) = self
            .items
            .values()
            .find(|item| item.is_episode(now) && episodes_are_near_duplicates(item, &incoming))
            .cloned()
        {
            merge_episodes(existing, incoming)
        } else {
            incoming
        };
        merged.validate()?;
        self.drop_excess_episodes_for_target(&merged, now, params, max_per_target);
        self.drop_excess_episodes_total(&merged, now, params, max_total);
        if !self.items.contains_key(&merged.id) && self.items.len() >= MAX_BEHAVIORAL_INDEX {
            self.evict_one();
        }
        self.items.insert(merged.id, merged.clone());
        Ok(merged)
    }

    fn drop_excess_episodes_for_target(
        &mut self,
        keep: &BehavioralItem,
        now: DateTime<Utc>,
        params: &EpisodeScaleParams,
        max_per_target: usize,
    ) {
        if max_per_target == 0 {
            return;
        }
        let mut peers: Vec<(BehavioralItemId, f32, bool)> = self
            .items
            .values()
            .filter(|item| {
                item.id != keep.id && item.is_episode(now) && same_episode_owner(item, keep)
            })
            .map(|item| {
                (
                    item.id,
                    item.decayed_episode_salience(now, params),
                    item.is_protected_episode(),
                )
            })
            .collect();
        if peers.len() < max_per_target {
            return;
        }
        peers.sort_by(|left, right| {
            left.2.cmp(&right.2).then_with(|| {
                left.1
                    .partial_cmp(&right.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        let drop = peers.len() + 1 - max_per_target;
        for (id, _, protected) in peers.into_iter().take(drop) {
            if protected && keep.is_protected_episode() {
                continue;
            }
            if let Some(item) = self.items.get_mut(&id) {
                item.lift(LiftedReason::Superseded, now);
            }
        }
    }

    fn drop_excess_episodes_total(
        &mut self,
        keep: &BehavioralItem,
        now: DateTime<Utc>,
        params: &EpisodeScaleParams,
        max_total: usize,
    ) {
        if max_total == 0 {
            return;
        }
        let mut peers: Vec<(BehavioralItemId, f32, bool)> = self
            .items
            .values()
            .filter(|item| item.id != keep.id && item.is_episode(now))
            .map(|item| {
                (
                    item.id,
                    item.decayed_episode_salience(now, params),
                    item.is_protected_episode(),
                )
            })
            .collect();
        if peers.len() < max_total {
            return;
        }
        peers.sort_by(|left, right| {
            left.2.cmp(&right.2).then_with(|| {
                left.1
                    .partial_cmp(&right.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        let drop = peers.len() + 1 - max_total;
        for (id, _, protected) in peers.into_iter().take(drop) {
            if protected {
                continue;
            }
            if let Some(item) = self.items.get_mut(&id) {
                item.lift(LiftedReason::Superseded, now);
            }
        }
    }

    fn drop_excess_feelings_for_target(
        &mut self,
        keep: &BehavioralItem,
        now: DateTime<Utc>,
        params: &FeelingScaleParams,
    ) {
        let mut peers: Vec<(BehavioralItemId, f32)> = self
            .items
            .values()
            .filter(|item| {
                item.id != keep.id
                    && item.is_feeling(now)
                    && same_feeling_owner(item, keep)
                    && item.decayed_intensity(now, params.half_life_secs) >= params.intensity_floor
            })
            .map(|item| {
                (
                    item.id,
                    item.decayed_intensity(now, params.half_life_secs) * item.confidence,
                )
            })
            .collect();
        if peers.len() < MAX_FEELINGS_PER_TARGET {
            return;
        }
        peers.sort_by(|left, right| {
            left.1
                .partial_cmp(&right.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let drop = peers.len() + 1 - MAX_FEELINGS_PER_TARGET;
        for (id, _) in peers.into_iter().take(drop) {
            if let Some(item) = self.items.get_mut(&id) {
                item.lift(LiftedReason::Superseded, now);
            }
        }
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

    #[must_use]
    pub fn snapshot_episodes(&self, now: DateTime<Utc>) -> Vec<BehavioralItem> {
        self.items
            .values()
            .filter(|item| item.is_episode(now))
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
        let unprotected = self
            .items
            .iter()
            .filter(|(_, item)| !item.is_protected_episode())
            .min_by(|(_, left), (_, right)| {
                left.salience
                    .partial_cmp(&right.salience)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| left.created_at.cmp(&right.created_at))
            })
            .map(|(id, _)| *id);
        let victim = unprotected.or_else(|| {
            self.items
                .iter()
                .min_by(|(_, left), (_, right)| {
                    left.salience
                        .partial_cmp(&right.salience)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| left.created_at.cmp(&right.created_at))
                })
                .map(|(id, _)| *id)
        });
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

    fn feelings(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
        params: &FeelingScaleParams,
    ) -> Vec<FeelingBrief> {
        let mut briefs: Vec<FeelingBrief> = self
            .items
            .values()
            .filter_map(|item| item.as_feeling_brief(now, params.half_life_secs))
            .filter(|item| item.intensity >= params.intensity_floor)
            .filter(|item| match item.scope {
                QuietScopeKind::Person => person_id.is_some() && item.person_id == person_id,
                QuietScopeKind::Group => {
                    conversation_id.is_some() && item.conversation_id == conversation_id
                }
                QuietScopeKind::Global => false,
            })
            .collect();
        briefs.sort_by(|left, right| {
            right
                .intensity
                .partial_cmp(&left.intensity)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.kind.as_str().cmp(right.kind.as_str()))
        });
        briefs.truncate(MAX_PLANNER_FEELINGS);
        briefs
    }

    fn episodes(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
        params: &EpisodeScaleParams,
    ) -> Vec<EpisodeBrief> {
        if !params.enabled {
            return Vec::new();
        }
        let linked: Vec<BehavioralItemId> = self
            .items
            .values()
            .filter(|item| {
                (item.is_feeling(now) || item.is_open_thread(now) || item.is_own_promise(now))
                    && match item.scope {
                        QuietScopeKind::Person => {
                            person_id.is_some() && item.person_id == person_id
                        }
                        QuietScopeKind::Group => {
                            conversation_id.is_some() && item.conversation_id == conversation_id
                        }
                        QuietScopeKind::Global => false,
                    }
            })
            .map(|item| item.id)
            .collect();
        let briefs: Vec<EpisodeBrief> = self
            .items
            .values()
            .filter_map(|item| item.as_episode_brief(now, params))
            .filter(|item| match item.scope {
                QuietScopeKind::Person => person_id.is_some() && item.person_id == person_id,
                QuietScopeKind::Group => {
                    conversation_id.is_some() && item.conversation_id == conversation_id
                }
                QuietScopeKind::Global => false,
            })
            .collect();
        rank_episodes(briefs, now, &linked, params)
    }

    fn episode_followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<EpisodeBrief> {
        let budget = budget.min(MAX_EPISODE_FOLLOWUPS_DUE);
        let params = EpisodeScaleParams::default();
        let mut briefs: Vec<EpisodeBrief> = self
            .items
            .values()
            .filter_map(|item| item.as_episode_brief(now, &params))
            .filter(|item| item.is_due(now))
            .collect();
        briefs.sort_by(|left, right| {
            right
                .salience
                .partial_cmp(&left.salience)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.due_at.cmp(&right.due_at))
        });
        briefs.truncate(budget);
        briefs
    }
}

fn feelings_are_same_target(left: &BehavioralItem, right: &BehavioralItem) -> bool {
    left.kind == BehavioralKind::Feeling
        && right.kind == BehavioralKind::Feeling
        && left.key == right.key
        && left.scope == right.scope
        && left.person_id == right.person_id
        && left.conversation_id == right.conversation_id
}

fn same_feeling_owner(left: &BehavioralItem, right: &BehavioralItem) -> bool {
    left.scope == right.scope
        && left.person_id == right.person_id
        && left.conversation_id == right.conversation_id
}

fn merge_feelings(
    mut existing: BehavioralItem,
    incoming: BehavioralItem,
    now: DateTime<Utc>,
    half_life_secs: f64,
) -> BehavioralItem {
    let old = existing.decayed_intensity(now, half_life_secs);
    let old_weight = old * existing.confidence;
    let new_weight = incoming.salience * incoming.confidence;
    let denom = (old_weight + new_weight).max(f32::EPSILON);
    let keep_incoming_summary = incoming.confidence + f32::EPSILON >= existing.confidence;
    existing.salience =
        ((old * old_weight + incoming.salience * new_weight) / denom).clamp(0.0, 1.0);
    existing.valence =
        ((existing.valence * old_weight + incoming.valence * new_weight) / denom).clamp(-1.0, 1.0);
    existing.confidence = existing.confidence.max(incoming.confidence);
    if keep_incoming_summary {
        existing.summary = incoming.summary;
    }
    existing.created_at = now;
    existing.status = BehavioralStatus::Active;
    existing.lifted_reason = None;
    existing
}

fn merge_episodes(mut existing: BehavioralItem, incoming: BehavioralItem) -> BehavioralItem {
    let keep_incoming_summary = incoming.confidence + f32::EPSILON >= existing.confidence;
    existing.salience = existing.salience.max(incoming.salience);
    existing.valence = if incoming.confidence + f32::EPSILON >= existing.confidence {
        incoming.valence
    } else {
        existing.valence
    };
    existing.confidence = existing.confidence.max(incoming.confidence);
    if keep_incoming_summary {
        existing.summary = incoming.summary;
        existing.key = incoming.key;
    }
    existing.started_at = match (existing.started_at, incoming.started_at) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    };
    existing.ended_at = match (existing.ended_at, incoming.ended_at) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    };
    for id in incoming.related_ids {
        if !existing.related_ids.contains(&id) && existing.related_ids.len() < MAX_EPISODE_RELATED {
            existing.related_ids.push(id);
        }
    }
    for id in incoming.participant_ids {
        if !existing.participant_ids.contains(&id)
            && existing.participant_ids.len() < MAX_EPISODE_PARTICIPANTS
        {
            existing.participant_ids.push(id);
        }
    }
    if incoming.due_at.is_some() {
        existing.due_at = incoming.due_at;
    }
    existing.status = BehavioralStatus::Active;
    existing.lifted_reason = None;
    existing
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
    #[error("{field} must be a finite value in -1..=1")]
    SignedOutOfRange { field: &'static str },
    #[error("unknown feeling kind {value}")]
    UnknownFeelingKind { value: String },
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
    use chrono::{Duration, TimeZone};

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
        assert!(!BehavioralKind::Episode.quiets_speak());
        assert_eq!(
            "open_thread".parse::<BehavioralKind>().unwrap(),
            BehavioralKind::OpenThread
        );
        assert_eq!(
            "episode".parse::<BehavioralKind>().unwrap(),
            BehavioralKind::Episode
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

    fn warmth(person: PersonId, intensity: f32, now: DateTime<Utc>) -> BehavioralItem {
        BehavioralItem::feeling(
            FeelingKind::Warmth,
            QuietScopeKind::Person,
            Some(person),
            None,
            0.6,
            intensity,
            "刚才聊得很顺".to_owned(),
            now,
            0.85,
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
    fn a_feeling_does_not_quiet_speak_and_decays_with_the_crate_formula() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let item = warmth(person, 0.8, now);
        index.upsert(item).expect("valid feeling");
        assert!(
            index.quiet_reason(Some(person), None, now).is_none(),
            "feelings must never quiet the speak gate"
        );
        let params = FeelingScaleParams::default();
        let now_feelings = index.feelings(Some(person), None, now, &params);
        assert_eq!(now_feelings.len(), 1);
        assert!((now_feelings[0].intensity - 0.8).abs() < 1e-5);

        let later = now + Duration::seconds(params.half_life_secs as i64);
        let decayed = index.feelings(Some(person), None, later, &params);
        assert_eq!(decayed.len(), 1);
        assert!(
            (decayed[0].intensity - 0.4).abs() < 0.02,
            "one half-life should leave about half: {}",
            decayed[0].intensity
        );
        let elapsed = std::time::Duration::from_secs(params.half_life_secs as u64);
        assert!(
            (crate::executive::plan::exponential_retention(elapsed, params.half_life_secs) - 0.5)
                .abs()
                < 1e-9,
            "feeling decay must use the crate-wide retention formula"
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

    #[test]
    fn same_person_and_kind_merge_instead_of_duplicating() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let params = FeelingScaleParams::default();
        let first = warmth(person, 0.4, now);
        let first_id = first.id;
        index
            .upsert_feeling(first, now, &params)
            .expect("first warmth");
        let mut second = warmth(person, 0.7, now);
        second.summary = "他又认真听完了".to_owned();
        second.confidence = 0.9;
        let stored = index
            .upsert_feeling(second, now, &params)
            .expect("merged warmth");
        assert_eq!(stored.id, first_id, "merge must keep the original row");
        let open = index.feelings(Some(person), None, now, &params);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].summary, "他又认真听完了");
        assert!(open[0].intensity > 0.4 && open[0].intensity <= 1.0);
    }

    #[test]
    fn feeling_scales_are_clamped_and_the_kill_switch_is_identity() {
        let params = FeelingScaleParams::default();
        let warmth = FeelingBrief {
            id: crate::BehavioralItemId::new(),
            kind: FeelingKind::Warmth,
            valence: 0.8,
            intensity: 1.0,
            summary: "nice".to_owned(),
            confidence: 1.0,
            scope: QuietScopeKind::Person,
            person_id: None,
            conversation_id: None,
        };
        let hurt = FeelingBrief {
            kind: FeelingKind::Hurt,
            valence: -0.8,
            intensity: 1.0,
            summary: "scolded".to_owned(),
            ..warmth.clone()
        };
        let missing = FeelingBrief {
            kind: FeelingKind::Missing,
            valence: -0.2,
            intensity: 1.0,
            summary: "days away".to_owned(),
            ..warmth.clone()
        };
        let warm = feeling_speak_scale(std::slice::from_ref(&warmth), &params);
        let cold = feeling_speak_scale(std::slice::from_ref(&hurt), &params);
        assert!(warm > 1.0 && warm <= params.speak_max_scale);
        assert!(cold < 1.0 && cold >= params.speak_min_scale);
        let stacked = feeling_speak_scale(
            &[
                FeelingBrief {
                    intensity: 1.0,
                    confidence: 1.0,
                    kind: FeelingKind::Hurt,
                    valence: -1.0,
                    summary: "a".to_owned(),
                    ..warmth.clone()
                },
                FeelingBrief {
                    intensity: 1.0,
                    confidence: 1.0,
                    kind: FeelingKind::Awkwardness,
                    valence: -1.0,
                    summary: "b".to_owned(),
                    ..warmth.clone()
                },
                FeelingBrief {
                    intensity: 1.0,
                    confidence: 1.0,
                    kind: FeelingKind::Annoyance,
                    valence: -1.0,
                    summary: "c".to_owned(),
                    ..warmth.clone()
                },
            ],
            &params,
        );
        assert!(
            (stacked - params.speak_min_scale).abs() < 1e-5,
            "stacked negative feelings must clamp, not run away: {stacked}"
        );
        assert!(
            (feeling_speak_scale(
                std::slice::from_ref(&warmth),
                &FeelingScaleParams::disabled()
            ) - 1.0)
                .abs()
                < 1e-5
        );
        let proactive = feeling_proactive_scale(std::slice::from_ref(&missing), &params);
        assert!(proactive > 1.0 && proactive <= params.proactive_max_scale);
        let combined = combine_interjection_scales(0.4, warm);
        assert!(combined > 0.0 && combined <= 1.15);
        assert!(
            feeling_hard_gates_block(true, false, false, false)
                && feeling_hard_gates_block(false, true, false, false)
                && feeling_hard_gates_block(false, false, true, false)
                && feeling_hard_gates_block(false, false, false, true)
        );
        assert_eq!(
            modulate_gated_percent(40.0, 1.12, true, false, false, false),
            0.0,
            "quiet must not be reopened by warmth"
        );
        assert_eq!(
            modulate_gated_percent(40.0, 1.12, false, true, false, false),
            0.0
        );
        assert_eq!(
            modulate_gated_percent(40.0, 1.12, false, false, true, false),
            0.0
        );
        assert_eq!(
            modulate_gated_percent(40.0, 1.12, false, false, false, true),
            0.0
        );
        let raised = modulate_gated_percent(40.0, 1.12, false, false, false, false);
        assert!((raised - 44.8).abs() < 0.05);
        let reason = feeling_scale_reason(std::slice::from_ref(&hurt), cold);
        assert!(reason.contains("feeling_scale="));
        assert!(reason.contains("hurt:"));
    }

    #[test]
    fn a_feeling_from_bare_text_is_impossible_without_structured_fields() {
        assert!("我讨厌你".parse::<FeelingKind>().is_err());
        assert!("别回我了".parse::<FeelingKind>().is_err());
        assert_eq!(
            "warmth".parse::<FeelingKind>().unwrap(),
            FeelingKind::Warmth
        );
        assert!(!BehavioralKind::Feeling.quiets_speak());
    }

    fn late_night_talk(person: PersonId, now: DateTime<Utc>, salience: f32) -> BehavioralItem {
        BehavioralItem::episode(
            QuietScopeKind::Person,
            Some(person),
            None,
            "late_night_talk".to_owned(),
            "那晚你们熬夜聊到很晚".to_owned(),
            0.4,
            salience,
            now - Duration::hours(3),
            now,
            Vec::new(),
            vec![person],
            now,
            None,
            Some(now + Duration::days(365)),
            0.88,
        )
    }

    #[test]
    fn an_episode_surfaces_with_relative_time_and_does_not_quiet_speak() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let item = late_night_talk(person, now, 0.55);
        index.upsert(item).expect("valid episode");
        assert!(
            index.quiet_reason(Some(person), None, now).is_none(),
            "episodes must never quiet the speak gate"
        );
        let params = EpisodeScaleParams::default();
        let open = index.episodes(Some(person), None, now, &params);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].summary, "那晚你们熬夜聊到很晚");
        assert!(
            relative_time_zh(open[0].ended_at, now).contains("刚才")
                || relative_time_zh(open[0].ended_at, now).starts_with("今天")
        );
        assert!(!BehavioralKind::Episode.quiets_speak());
    }

    #[test]
    fn episode_near_duplicates_merge_and_caps_drop_unprotected_first() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let params = EpisodeScaleParams::default();
        let first = late_night_talk(person, now, 0.4);
        let first_id = first.id;
        index
            .upsert_episode(first, now, &params, 2, 8)
            .expect("first episode");
        let mut near = late_night_talk(person, now, 0.7);
        near.summary = "那晚你们熬夜聊到很晚啊".to_owned();
        near.confidence = 0.95;
        let stored = index
            .upsert_episode(near, now, &params, 2, 8)
            .expect("merged episode");
        assert_eq!(stored.id, first_id);
        assert_eq!(index.episodes(Some(person), None, now, &params).len(), 1);

        let other = BehavioralItem::episode(
            QuietScopeKind::Person,
            Some(person),
            None,
            "came_back".to_owned(),
            "他离开一周后又回来了".to_owned(),
            0.2,
            0.3,
            now - Duration::days(2),
            now - Duration::days(2),
            Vec::new(),
            vec![person],
            now,
            None,
            Some(now + Duration::days(30)),
            0.8,
        );
        index
            .upsert_episode(other, now, &params, 2, 8)
            .expect("second episode");
        let roast = BehavioralItem::episode(
            QuietScopeKind::Person,
            Some(person),
            None,
            "group_roast".to_owned(),
            "那次群里拿她的口头禅开涮".to_owned(),
            -0.2,
            0.25,
            now - Duration::days(5),
            now - Duration::days(5),
            Vec::new(),
            vec![person],
            now,
            None,
            Some(now + Duration::days(30)),
            0.8,
        );
        index
            .upsert_episode(roast, now, &params, 2, 8)
            .expect("third should evict weakest");
        let open = index.episodes(Some(person), None, now, &params);
        assert_eq!(open.len(), 2);
        assert!(open.iter().any(|item| item.key == "late_night_talk"));
        assert!(
            !open.iter().any(|item| item.key == "group_roast")
                || open.iter().any(|item| item.key == "came_back")
        );
    }

    #[test]
    fn episode_salience_decays_unless_protected() {
        let person = PersonId::new();
        let now = Utc::now();
        let params = EpisodeScaleParams::default();
        let ordinary = late_night_talk(person, now, 0.5);
        let later = now + Duration::seconds(params.half_life_secs as i64);
        let decayed = ordinary.decayed_episode_salience(later, &params);
        assert!(
            (decayed - 0.25).abs() < 0.03,
            "one half-life should leave about half: {decayed}"
        );
        let protected = late_night_talk(person, now, 0.8);
        assert!(protected.is_protected_episode());
        assert!((protected.decayed_episode_salience(later, &params) - 0.8).abs() < 1e-5);
    }

    #[test]
    fn relative_time_zh_covers_days_and_last_friday_evening() {
        let offset = chrono::FixedOffset::east_opt(8 * 3600).expect("UTC+8");
        let now = offset
            .with_ymd_and_hms(2026, 10, 8, 15, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        let three_days = offset
            .with_ymd_and_hms(2026, 10, 5, 21, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(relative_time_zh(three_days, now), "3天前");
        let last_friday_evening = offset
            .with_ymd_and_hms(2026, 9, 25, 21, 30, 0)
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(relative_time_zh(last_friday_evening, now), "上周五晚上");
        let yesterday_morning = offset
            .with_ymd_and_hms(2026, 10, 7, 8, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(relative_time_zh(yesterday_morning, now), "昨天早上");
        let just_now = now - Duration::seconds(30);
        assert_eq!(relative_time_zh(just_now, now), "刚才");
        let last_year = offset
            .with_ymd_and_hms(2025, 6, 1, 12, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(relative_time_zh(last_year, now), "去年");
    }

    #[test]
    fn episode_ranking_prefers_linked_then_salient_then_recent() {
        let person = PersonId::new();
        let now = Utc::now();
        let linked_id = crate::BehavioralItemId::new();
        let params = EpisodeScaleParams::default();
        let old_salient = EpisodeBrief {
            id: crate::BehavioralItemId::new(),
            key: "old".to_owned(),
            summary: "很久以前的大事".to_owned(),
            valence: 0.2,
            salience: 0.9,
            started_at: now - Duration::days(40),
            ended_at: now - Duration::days(40),
            due_at: None,
            scope: QuietScopeKind::Person,
            person_id: Some(person),
            conversation_id: None,
            related_ids: Vec::new(),
            participant_ids: vec![person],
            protected: true,
        };
        let recent = EpisodeBrief {
            id: crate::BehavioralItemId::new(),
            key: "recent".to_owned(),
            summary: "昨天的小事".to_owned(),
            valence: 0.1,
            salience: 0.3,
            started_at: now - Duration::days(1),
            ended_at: now - Duration::days(1),
            related_ids: Vec::new(),
            ..old_salient.clone()
        };
        let linked = EpisodeBrief {
            id: crate::BehavioralItemId::new(),
            key: "linked".to_owned(),
            summary: "和未完话题连着的那次".to_owned(),
            valence: 0.1,
            salience: 0.35,
            started_at: now - Duration::days(10),
            ended_at: now - Duration::days(10),
            related_ids: vec![linked_id],
            ..old_salient.clone()
        };
        let ranked = rank_episodes(
            vec![old_salient.clone(), recent.clone(), linked.clone()],
            now,
            &[linked_id],
            &params,
        );
        assert_eq!(ranked[0].key, "old", "high salience still leads");
        assert!(ranked.iter().any(|item| item.key == "linked"));
        let link_first = EpisodeScaleParams {
            salience_weight: 0.2,
            recency_weight: 0.2,
            link_weight: 0.6,
            ..params
        };
        let reranked = rank_episodes(
            vec![old_salient, recent, linked],
            now,
            &[linked_id],
            &link_first,
        );
        assert_eq!(reranked[0].key, "linked");
        assert!(rank_episodes(reranked, now, &[], &EpisodeScaleParams::disabled()).is_empty());
    }

    #[test]
    fn episode_burst_ready_needs_idle_or_overflow() {
        let now = Utc::now();
        let last = now - Duration::minutes(12);
        assert!(!episode_burst_ready(
            1,
            last,
            now,
            Duration::minutes(10),
            2,
            24
        ));
        assert!(episode_burst_ready(
            3,
            last,
            now,
            Duration::minutes(10),
            2,
            24
        ));
        assert!(!episode_burst_ready(
            3,
            now - Duration::minutes(2),
            now,
            Duration::minutes(10),
            2,
            24
        ));
        assert!(episode_burst_ready(
            24,
            now - Duration::minutes(1),
            now,
            Duration::minutes(10),
            2,
            24
        ));
    }

    #[test]
    fn episode_due_callback_is_separate_from_speak_quiet() {
        let mut index = BehavioralIndex::new();
        let person = PersonId::new();
        let now = Utc::now();
        let mut item = late_night_talk(person, now, 0.85);
        item.due_at = Some(now - Duration::minutes(5));
        index.upsert(item).expect("due episode");
        assert!(index.quiet_reason(Some(person), None, now).is_none());
        assert_eq!(index.episode_followups_due(now, 2).len(), 1);
        assert!(
            index
                .episode_followups_due(now - Duration::hours(1), 2)
                .is_empty()
        );
    }
}
