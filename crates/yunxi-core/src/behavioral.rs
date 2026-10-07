//! Behavioral memory: typed items that change whether she speaks.
//!
//! Long-term `yunxi_memories` rows are retrieval labels. They do not enter the
//! speak gate. This module is the opposite: a bounded, synchronously readable
//! index of **commitments and boundaries**. Quiet-commitment is the first
//! kind pair (`Boundary` from the user, `Promise` from her honoring it).
//! Later kinds (`Fact`, `Episode`, `Preference`, `OpenThread`, `Feeling`) share
//! the same record shape so the gate does not grow a second ledger.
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
const MAX_ITEM_KEY_CHARS: usize = 32;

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
            _ => Err(BehavioralError::UnknownLiftedReason {
                value: value.to_owned(),
            }),
        }
    }
}

const QUIET_KEY: &str = "quiet";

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
    /// Short machine key (`quiet`, …). Never the raw user text.
    pub key: String,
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
        }
    }

    #[must_use]
    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.status.is_active()
            && self.key == QUIET_KEY
            && self.kind.quiets_speak()
            && self.expires_at.is_none_or(|expires| expires > now)
    }

    pub fn lift(&mut self, reason: LiftedReason, now: DateTime<Utc>) {
        self.status = match reason {
            LiftedReason::Expired => BehavioralStatus::Expired,
            LiftedReason::Superseded => BehavioralStatus::Superseded,
            LiftedReason::Reengaged | LiftedReason::Cancelled | LiftedReason::Erased => {
                BehavioralStatus::Cancelled
            }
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

/// Synchronous, no-IO view used by the speak gate.
pub trait BehavioralView: Send + Sync {
    fn quiet_reason(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Option<QuietReason>;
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

    pub fn restore(&mut self, items: Vec<BehavioralItem>, now: DateTime<Utc>) {
        self.items.clear();
        for item in items {
            if item.is_live(now) && item.validate().is_ok() {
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
}
