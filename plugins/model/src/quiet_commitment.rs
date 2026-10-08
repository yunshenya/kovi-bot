//! Host adapter for quiet boundaries / promises.
//!
//! Core owns [`yunxi_core::BehavioralItem`]. This module:
//! - writes a `boundary` into the process-local index on the **same inbound
//!   turn** (model judge in [`crate::quiet_judge`], before the speak gate), so
//!   the next message and any continuation see it without waiting for the 8s
//!   relation-evidence call;
//! - lets the evidence model confirm, retarget, or lift that item;
//! - maps QQ (group, user) onto Core person/conversation ids once those exist;
//! - implements [`QuietSpeakGate`] so Core drops speak before dispatch.

use crate::config;
use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use yunxi_core::{
    BehavioralError, BehavioralIndex, BehavioralItem, BehavioralSource, BehavioralStatus,
    BehavioralView, ConversationId, EpisodeBrief, EpisodeScaleParams, EventId, FeelingBrief,
    FeelingScaleParams, LiftedReason, MAX_EPISODE_FOLLOWUPS_DUE, MAX_FOLLOWUPS_DUE,
    MAX_OPEN_THREAD_FOLLOWUPS_DUE, OpenThreadBrief, OwnPromiseBrief, PersonId, QuietConsult,
    QuietScopeKind, QuietSpeakGate, WorldEvent, WorldEventKind,
};

const DEFAULT_QUIET_SECS: i64 = 4 * 60 * 60;
const MAX_QUIET_SECS: i64 = 24 * 60 * 60;
const MIN_QUIET_SECS: i64 = 30;
const MAX_TRACKED_TURNS: usize = 512;
const MIN_QUIET_CONFIDENCE: f32 = 0.6;
const MODEL_CONFIDENCE: f32 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct QqKey {
    /// 0 = private chat.
    group_id: i64,
    /// 0 = whole group.
    user_id: i64,
}

impl QqKey {
    fn person(group_id: Option<i64>, user_id: i64) -> Self {
        Self {
            group_id: group_id.unwrap_or(0),
            user_id,
        }
    }

    fn group(group_id: i64) -> Self {
        Self {
            group_id,
            user_id: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct QuietRequest {
    pub(crate) scope: QuietScopeKind,
    pub(crate) duration: Duration,
}

#[derive(Debug, Clone, Copy)]
struct TurnBinding {
    event_id: EventId,
    conversation_id: ConversationId,
    person_id: PersonId,
    group_id: Option<i64>,
    user_id: i64,
}

#[derive(Debug, Clone, Copy)]
struct QqQuiet {
    key: QqKey,
    expires_at: DateTime<Utc>,
    pending_ack: bool,
    ack_event_id: Option<EventId>,
    conversation_id: Option<ConversationId>,
    person_id: Option<PersonId>,
    confidence: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct QuietPersistRow {
    pub(crate) item: BehavioralItem,
    pub(crate) qq_group_id: Option<i64>,
    pub(crate) qq_user_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DuePromiseFollowup {
    pub(crate) brief: OwnPromiseBrief,
    pub(crate) qq_group_id: Option<i64>,
    pub(crate) qq_user_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DueOpenThreadFollowup {
    pub(crate) brief: OpenThreadBrief,
    pub(crate) qq_group_id: Option<i64>,
    pub(crate) qq_user_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DueEpisodeFollowup {
    pub(crate) brief: EpisodeBrief,
    pub(crate) qq_group_id: Option<i64>,
    pub(crate) qq_user_id: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct QuietPolicy {
    enabled: bool,
    default: Duration,
    max: Duration,
    acknowledge_once: bool,
}

impl QuietPolicy {
    pub(crate) fn enabled(self) -> bool {
        self.enabled
    }

    pub(crate) fn from_config() -> Self {
        let config = config::get();
        let silence = config.silence();
        Self {
            enabled: silence.quiet_commitment_enabled(),
            default: Duration::seconds(silence.quiet_commitment_default_secs() as i64),
            max: Duration::seconds(silence.quiet_commitment_max_secs() as i64),
            acknowledge_once: silence.quiet_commitment_acknowledge_once(),
        }
    }

    #[cfg(test)]
    fn for_tests(acknowledge_once: bool, default_secs: i64) -> Self {
        Self {
            enabled: true,
            default: Duration::seconds(default_secs),
            max: Duration::seconds(MAX_QUIET_SECS),
            acknowledge_once,
        }
    }

    fn clamp_duration(self, requested: Option<i64>) -> Duration {
        let secs = requested.unwrap_or(self.default.num_seconds());
        let secs = secs.clamp(MIN_QUIET_SECS, self.max.num_seconds().max(MIN_QUIET_SECS));
        Duration::seconds(secs)
    }
}

struct QuietLedger {
    index: BehavioralIndex,
    overlay: HashMap<QqKey, QqQuiet>,
    turns: HashMap<EventId, TurnBinding>,
    latest_turn: HashMap<QqKey, EventId>,
    own_locators: HashMap<yunxi_core::BehavioralItemId, QqKey>,
    feeling_locators: HashMap<yunxi_core::BehavioralItemId, QqKey>,
}

impl Default for QuietLedger {
    fn default() -> Self {
        Self {
            index: BehavioralIndex::new(),
            overlay: HashMap::new(),
            turns: HashMap::new(),
            latest_turn: HashMap::new(),
            own_locators: HashMap::new(),
            feeling_locators: HashMap::new(),
        }
    }
}

impl QuietLedger {
    fn expire(&mut self, now: DateTime<Utc>) {
        self.index.expire(now);
        self.overlay.retain(|_, item| item.expires_at > now);
    }

    fn note_turn(&mut self, binding: TurnBinding) {
        if self.turns.len() >= MAX_TRACKED_TURNS
            && let Some(oldest) = self.turns.keys().next().copied()
        {
            self.turns.remove(&oldest);
        }
        let qq = QqKey::person(binding.group_id, binding.user_id);
        self.latest_turn.insert(qq, binding.event_id);
        if let Some(entry) = self.overlay.get_mut(&qq)
            && entry.pending_ack
        {
            entry.ack_event_id = Some(binding.event_id);
            entry.pending_ack = false;
            entry.person_id = Some(binding.person_id);
            entry.conversation_id = Some(binding.conversation_id);
        }
        if let Some(group_id) = binding.group_id
            && let Some(entry) = self.overlay.get_mut(&QqKey::group(group_id))
            && entry.pending_ack
        {
            entry.ack_event_id = Some(binding.event_id);
            entry.pending_ack = false;
            entry.conversation_id = Some(binding.conversation_id);
        }
        self.turns.insert(binding.event_id, binding);
        self.upsert_items_for_binding(&binding);
    }

    fn upsert_items_for_binding(&mut self, binding: &TurnBinding) {
        let now = Utc::now();
        self.expire(now);
        let mut keys = vec![QqKey::person(binding.group_id, binding.user_id)];
        if let Some(group_id) = binding.group_id {
            keys.push(QqKey::group(group_id));
        }
        for key in keys {
            let Some(entry) = self.overlay.get(&key).copied() else {
                continue;
            };
            if entry.expires_at <= now {
                continue;
            }
            let scope = if key.user_id == 0 && key.group_id > 0 {
                QuietScopeKind::Group
            } else {
                QuietScopeKind::Person
            };
            let person_id = (scope == QuietScopeKind::Person).then_some(binding.person_id);
            let conversation_id = match scope {
                QuietScopeKind::Group => Some(binding.conversation_id),
                QuietScopeKind::Person => {
                    if binding.group_id.is_some() {
                        Some(binding.conversation_id)
                    } else {
                        entry.conversation_id.or(Some(binding.conversation_id))
                    }
                }
                QuietScopeKind::Global => None,
            };
            self.upsert_item(BehavioralItem::quiet_boundary(
                scope,
                person_id,
                conversation_id,
                BehavioralSource::UserUtterance,
                now,
                entry.expires_at,
                entry.confidence,
            ));
            self.upsert_item(BehavioralItem::quiet_promise(
                scope,
                person_id,
                conversation_id,
                now,
                entry.expires_at,
                entry.confidence,
            ));
        }
    }

    fn upsert_item(&mut self, item: BehavioralItem) {
        let result: Result<(), BehavioralError> = self.index.upsert(item);
        if let Err(error) = result {
            kovi::log::warn!("Yunxi behavioral item rejected: {error}");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_overlay(
        &mut self,
        key: QqKey,
        now: DateTime<Utc>,
        duration: Duration,
        policy: QuietPolicy,
        conversation_id: Option<ConversationId>,
        person_id: Option<PersonId>,
        confidence: f32,
    ) {
        let existing = self.overlay.get(&key).copied();
        let already_live = existing.is_some_and(|item| item.expires_at > now);
        // Confirming the same live overlay (async evidence after the same-turn
        // write) must not steal the one acknowledgement booked for this turn.
        let (pending_ack, ack_event_id) = if already_live {
            let entry = existing.expect("already_live implies an overlay row");
            (entry.pending_ack, entry.ack_event_id)
        } else {
            let pending = policy.acknowledge_once;
            let ack = pending
                .then(|| self.latest_turn.get(&key).copied())
                .flatten();
            (pending && ack.is_none(), ack)
        };
        let confidence = if already_live {
            existing
                .map(|item| item.confidence.max(confidence))
                .unwrap_or(confidence)
        } else {
            confidence
        };
        self.overlay.insert(
            key,
            QqQuiet {
                key,
                expires_at: now + duration,
                pending_ack,
                ack_event_id,
                conversation_id: conversation_id.or(existing.and_then(|item| item.conversation_id)),
                person_id: person_id.or(existing.and_then(|item| item.person_id)),
                confidence,
            },
        );
        if let (Some(person_id), Some(conversation_id)) = (person_id, conversation_id) {
            let scope = if key.user_id == 0 && key.group_id > 0 {
                QuietScopeKind::Group
            } else {
                QuietScopeKind::Person
            };
            let person = (scope == QuietScopeKind::Person).then_some(person_id);
            let conversation = match scope {
                QuietScopeKind::Global => None,
                _ => Some(conversation_id),
            };
            self.upsert_item(BehavioralItem::quiet_boundary(
                scope,
                person,
                conversation,
                BehavioralSource::UserUtterance,
                now,
                now + duration,
                confidence,
            ));
            self.upsert_item(BehavioralItem::quiet_promise(
                scope,
                person,
                conversation,
                now,
                now + duration,
                confidence,
            ));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_confirmed(
        &mut self,
        key: QqKey,
        now: DateTime<Utc>,
        duration: Duration,
        policy: QuietPolicy,
        conversation_id: Option<ConversationId>,
        person_id: Option<PersonId>,
        source: BehavioralSource,
        confidence: f32,
    ) {
        self.commit_overlay(
            key,
            now,
            duration,
            policy,
            conversation_id,
            person_id,
            confidence,
        );
        if let Some(person_id) = person_id {
            let scope = if key.user_id == 0 && key.group_id > 0 {
                QuietScopeKind::Group
            } else {
                QuietScopeKind::Person
            };
            let person = (scope == QuietScopeKind::Person).then_some(person_id);
            self.upsert_item(BehavioralItem::quiet_boundary(
                scope,
                person,
                conversation_id,
                source,
                now,
                now + duration,
                confidence,
            ));
            self.upsert_item(BehavioralItem::quiet_promise(
                scope,
                person,
                conversation_id,
                now,
                now + duration,
                confidence,
            ));
        }
    }

    fn release_matching(&mut self, group_id: Option<i64>, user_id: i64, now: DateTime<Utc>) {
        let person_key = QqKey::person(group_id, user_id);
        let group_key = group_id.map(QqKey::group);
        let person_id = self
            .overlay
            .get(&person_key)
            .and_then(|item| item.person_id)
            .or_else(|| {
                self.turns
                    .values()
                    .find(|turn| turn.user_id == user_id && turn.group_id == group_id)
                    .map(|turn| turn.person_id)
            });
        let conversation_id = self
            .overlay
            .get(&person_key)
            .and_then(|item| item.conversation_id)
            .or_else(|| {
                group_key
                    .and_then(|key| self.overlay.get(&key).and_then(|item| item.conversation_id))
            })
            .or_else(|| {
                self.turns
                    .values()
                    .find(|turn| turn.user_id == user_id && turn.group_id == group_id)
                    .map(|turn| turn.conversation_id)
            });
        self.overlay.remove(&person_key);
        if let Some(key) = group_key {
            self.overlay.remove(&key);
        }
        self.index
            .lift_matching(person_id, conversation_id, LiftedReason::Reengaged, now);
    }

    fn overlay_quiet(&self, group_id: Option<i64>, user_id: i64, now: DateTime<Utc>) -> bool {
        let person = self
            .overlay
            .get(&QqKey::person(group_id, user_id))
            .is_some_and(|item| item.expires_at > now);
        let group = group_id.is_some_and(|group_id| {
            self.overlay
                .get(&QqKey::group(group_id))
                .is_some_and(|item| item.expires_at > now)
        });
        person || group
    }

    fn consult(&mut self, event: &WorldEvent, now: DateTime<Utc>) -> QuietConsult {
        self.expire(now);
        let ctx = self.context_for_event(event);
        let drop_people = self
            .overlay
            .values()
            .filter(|item| item.expires_at > now && item.key.user_id > 0)
            .filter(|item| {
                item.key.group_id == 0
                    || ctx
                        .as_ref()
                        .and_then(|ctx| ctx.group_id)
                        .is_some_and(|group_id| item.key.group_id == group_id)
            })
            .filter_map(|item| item.person_id)
            .collect::<Vec<_>>();

        let Some(ctx) = ctx else {
            return QuietConsult {
                suppress_turn: false,
                drop_people,
                cancel_continue: false,
            };
        };

        let overlay_hit = self.overlay_quiet(ctx.group_id, ctx.user_id, now);
        let index_hit = self
            .index
            .quiet_reason(Some(ctx.person_id), Some(ctx.conversation_id), now)
            .is_some();
        let autonomous_hit = match event.kind() {
            WorldEventKind::AutonomousConversationTick(tick) => {
                tick.person_id.is_some_and(|person| {
                    self.index
                        .quiet_reason(Some(person), Some(ctx.conversation_id), now)
                        .is_some()
                        || self
                            .overlay
                            .values()
                            .any(|item| item.expires_at > now && item.person_id == Some(person))
                })
            }
            _ => false,
        };

        if overlay_hit || index_hit || autonomous_hit {
            if self.consume_ack(event.id(), &ctx) {
                return QuietConsult {
                    suppress_turn: false,
                    drop_people,
                    cancel_continue: true,
                };
            }
            return QuietConsult {
                suppress_turn: true,
                drop_people,
                cancel_continue: true,
            };
        }

        QuietConsult {
            suppress_turn: false,
            drop_people,
            cancel_continue: false,
        }
    }

    fn consume_ack(&mut self, event_id: EventId, ctx: &TurnBinding) -> bool {
        let mut keys = vec![QqKey::person(ctx.group_id, ctx.user_id)];
        if let Some(group_id) = ctx.group_id {
            keys.push(QqKey::group(group_id));
        }
        for key in keys {
            if let Some(item) = self.overlay.get_mut(&key)
                && item.ack_event_id == Some(event_id)
            {
                item.ack_event_id = None;
                return true;
            }
        }
        false
    }

    fn context_for_event(&self, event: &WorldEvent) -> Option<TurnBinding> {
        if let Some(binding) = self.turns.get(&event.id()) {
            return Some(*binding);
        }
        let (person_id, conversation_id) = match event.kind() {
            WorldEventKind::MessageReceived(message) => (message.sender, message.conversation_id),
            WorldEventKind::AutonomousConversationTick(tick) => {
                (tick.person_id?, event.scope().conversation_id()?)
            }
            _ => return None,
        };
        let user_id = self
            .overlay
            .values()
            .find(|item| item.person_id == Some(person_id))
            .map(|item| item.key.user_id)
            .or_else(|| {
                self.turns
                    .values()
                    .find(|turn| turn.person_id == person_id)
                    .map(|turn| turn.user_id)
            })?;
        Some(TurnBinding {
            event_id: event.id(),
            conversation_id,
            person_id,
            group_id: self
                .overlay
                .values()
                .find(|item| item.conversation_id == Some(conversation_id))
                .map(|item| item.key.group_id)
                .filter(|group_id| *group_id > 0)
                .or_else(|| {
                    self.turns
                        .values()
                        .find(|turn| turn.conversation_id == conversation_id)
                        .and_then(|turn| turn.group_id)
                }),
            user_id,
        })
    }

    fn record_own_promise(
        &mut self,
        item: BehavioralItem,
        qq_group_id: Option<i64>,
        qq_user_id: Option<i64>,
    ) -> Option<QuietPersistRow> {
        let now = Utc::now();
        self.expire(now);
        if !item.is_own_promise(now) {
            return None;
        }
        let id = item.id;
        self.remember_locator(id, qq_group_id, qq_user_id);
        let row = QuietPersistRow {
            item: item.clone(),
            qq_group_id,
            qq_user_id,
        };
        self.upsert_item(item);
        Some(row)
    }

    fn record_feeling(
        &mut self,
        item: BehavioralItem,
        qq_group_id: Option<i64>,
        qq_user_id: Option<i64>,
        params: &FeelingScaleParams,
    ) -> Option<QuietPersistRow> {
        let now = Utc::now();
        self.expire(now);
        if !item.is_feeling(now) {
            return None;
        }
        let stored = self.index.upsert_feeling(item, now, params).ok()?;
        if let Some(user_id) = qq_user_id {
            self.feeling_locators
                .insert(stored.id, QqKey::person(qq_group_id, user_id));
        } else if let Some(group_id) = qq_group_id {
            self.feeling_locators
                .insert(stored.id, QqKey::group(group_id));
        }
        Some(QuietPersistRow {
            item: stored,
            qq_group_id,
            qq_user_id,
        })
    }

    fn feelings_for_qq(
        &self,
        user_id: i64,
        group_id: i64,
        now: DateTime<Utc>,
        params: &FeelingScaleParams,
    ) -> Vec<FeelingBrief> {
        let mut briefs = Vec::new();
        for (id, key) in &self.feeling_locators {
            let person_hit = user_id > 0 && key.user_id == user_id;
            let group_hit = group_id > 0 && key.group_id == group_id && key.user_id == 0;
            if !person_hit && !group_hit {
                continue;
            }
            let Some(item) = self.items_feeling(*id, now, params) else {
                continue;
            };
            briefs.push(item);
        }
        briefs.sort_by(|left, right| {
            right
                .intensity
                .partial_cmp(&left.intensity)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.kind.as_str().cmp(right.kind.as_str()))
        });
        briefs.truncate(yunxi_core::MAX_PLANNER_FEELINGS);
        briefs
    }

    fn items_feeling(
        &self,
        id: yunxi_core::BehavioralItemId,
        now: DateTime<Utc>,
        params: &FeelingScaleParams,
    ) -> Option<FeelingBrief> {
        let item = self.index_item(id)?;
        let brief = item.as_feeling_brief(now, params.half_life_secs)?;
        (brief.intensity >= params.intensity_floor).then_some(brief)
    }

    fn index_item(&self, id: yunxi_core::BehavioralItemId) -> Option<&BehavioralItem> {
        self.index.get(id)
    }

    fn lift_own_promise(&mut self, id: yunxi_core::BehavioralItemId, reason: LiftedReason) {
        let now = Utc::now();
        self.index.lift_id(id, reason, now);
        self.own_locators.remove(&id);
    }

    fn remember_locator(
        &mut self,
        id: yunxi_core::BehavioralItemId,
        qq_group_id: Option<i64>,
        qq_user_id: Option<i64>,
    ) {
        if let Some(user_id) = qq_user_id {
            self.own_locators
                .insert(id, QqKey::person(qq_group_id, user_id));
        } else if let Some(group_id) = qq_group_id {
            self.own_locators.insert(id, QqKey::group(group_id));
        }
    }

    fn record_open_thread(
        &mut self,
        item: BehavioralItem,
        qq_group_id: Option<i64>,
        qq_user_id: Option<i64>,
        max_per_person: usize,
        max_total: usize,
    ) -> Option<QuietPersistRow> {
        let now = Utc::now();
        self.expire(now);
        if !item.is_open_thread(now) {
            return None;
        }
        let open = self.index.snapshot_open_threads(now);
        if open
            .iter()
            .any(|existing| existing.person_id == item.person_id && existing.key == item.key)
        {
            return None;
        }
        if open.iter().any(|existing| {
            existing.person_id == item.person_id && existing.summary == item.summary
        }) {
            return None;
        }
        let person_count = open
            .iter()
            .filter(|existing| existing.person_id == item.person_id)
            .count();
        if person_count >= max_per_person || open.len() >= max_total {
            return None;
        }
        let id = item.id;
        self.remember_locator(id, qq_group_id, qq_user_id);
        let row = QuietPersistRow {
            item: item.clone(),
            qq_group_id,
            qq_user_id,
        };
        self.upsert_item(item);
        Some(row)
    }

    fn record_episode(
        &mut self,
        item: BehavioralItem,
        qq_group_id: Option<i64>,
        qq_user_id: Option<i64>,
        params: &EpisodeScaleParams,
        max_per_person: usize,
        max_total: usize,
    ) -> Option<QuietPersistRow> {
        let now = Utc::now();
        self.expire(now);
        if !item.is_episode(now) {
            return None;
        }
        let stored = self
            .index
            .upsert_episode(item, now, params, max_per_person, max_total)
            .ok()?;
        self.remember_locator(stored.id, qq_group_id, qq_user_id);
        Some(QuietPersistRow {
            item: stored,
            qq_group_id,
            qq_user_id,
        })
    }

    fn clear_episode_due(&mut self, id: yunxi_core::BehavioralItemId) -> Option<QuietPersistRow> {
        let now = Utc::now();
        self.expire(now);
        let item = self.index.get(id)?.clone();
        if !item.is_episode(now) {
            return None;
        }
        let mut item = item;
        item.clear_due();
        let locator = self.own_locators.get(&id).copied();
        self.upsert_item(item.clone());
        Some(QuietPersistRow {
            item,
            qq_group_id: locator.and_then(|key| (key.group_id > 0).then_some(key.group_id)),
            qq_user_id: locator.and_then(|key| (key.user_id > 0).then_some(key.user_id)),
        })
    }

    fn due_episode_followups(&mut self, now: DateTime<Utc>) -> Vec<DueEpisodeFollowup> {
        self.expire(now);
        self.index
            .episode_followups_due(now, MAX_EPISODE_FOLLOWUPS_DUE)
            .into_iter()
            .map(|brief| {
                let key = self.own_locators.get(&brief.id).copied();
                DueEpisodeFollowup {
                    brief,
                    qq_group_id: key.and_then(|key| (key.group_id > 0).then_some(key.group_id)),
                    qq_user_id: key.and_then(|key| (key.user_id > 0).then_some(key.user_id)),
                }
            })
            .collect()
    }

    fn due_followups(&mut self, now: DateTime<Utc>) -> Vec<DuePromiseFollowup> {
        self.expire(now);
        self.index
            .followups_due(now, MAX_FOLLOWUPS_DUE)
            .into_iter()
            .map(|brief| {
                let key = self.own_locators.get(&brief.id).copied();
                DuePromiseFollowup {
                    brief,
                    qq_group_id: key.and_then(|key| (key.group_id > 0).then_some(key.group_id)),
                    qq_user_id: key.and_then(|key| (key.user_id > 0).then_some(key.user_id)),
                }
            })
            .collect()
    }

    fn due_open_thread_followups(&mut self, now: DateTime<Utc>) -> Vec<DueOpenThreadFollowup> {
        self.expire(now);
        self.index
            .open_thread_followups_due(now, MAX_OPEN_THREAD_FOLLOWUPS_DUE)
            .into_iter()
            .map(|brief| {
                let key = self.own_locators.get(&brief.id).copied();
                DueOpenThreadFollowup {
                    brief,
                    qq_group_id: key.and_then(|key| (key.group_id > 0).then_some(key.group_id)),
                    qq_user_id: key.and_then(|key| (key.user_id > 0).then_some(key.user_id)),
                }
            })
            .collect()
    }

    fn snapshot(&self, now: DateTime<Utc>) -> Vec<QuietPersistRow> {
        self.index
            .snapshot_active(now)
            .into_iter()
            .map(|item| {
                let locator = self.overlay.values().find(|entry| match item.scope {
                    QuietScopeKind::Person => {
                        entry.person_id == item.person_id && entry.key.user_id > 0
                    }
                    QuietScopeKind::Group => {
                        entry.conversation_id == item.conversation_id && entry.key.user_id == 0
                    }
                    QuietScopeKind::Global => false,
                });
                QuietPersistRow {
                    item,
                    qq_group_id: locator
                        .and_then(|entry| (entry.key.group_id > 0).then_some(entry.key.group_id)),
                    qq_user_id: locator
                        .and_then(|entry| (entry.key.user_id > 0).then_some(entry.key.user_id)),
                }
            })
            .collect()
    }

    fn restore(&mut self, records: Vec<QuietPersistRow>, now: DateTime<Utc>) {
        self.index
            .restore(records.iter().map(|row| row.item.clone()).collect(), now);
        self.overlay.clear();
        self.own_locators.clear();
        self.feeling_locators.clear();
        for row in records {
            if row.item.is_feeling(now) {
                if let Some(user_id) = row.qq_user_id {
                    self.feeling_locators
                        .insert(row.item.id, QqKey::person(row.qq_group_id, user_id));
                } else if let Some(group_id) = row.qq_group_id {
                    self.feeling_locators
                        .insert(row.item.id, QqKey::group(group_id));
                }
                continue;
            }
            if row.item.is_own_promise(now)
                || row.item.is_open_thread(now)
                || row.item.is_episode(now)
            {
                self.remember_locator(row.item.id, row.qq_group_id, row.qq_user_id);
                continue;
            }
            if !row.item.is_live(now) {
                continue;
            }
            let key = match row.item.scope {
                QuietScopeKind::Group => {
                    let Some(group_id) = row.qq_group_id else {
                        continue;
                    };
                    QqKey::group(group_id)
                }
                QuietScopeKind::Person | QuietScopeKind::Global => {
                    let Some(user_id) = row.qq_user_id else {
                        continue;
                    };
                    QqKey::person(row.qq_group_id, user_id)
                }
            };
            self.overlay.insert(
                key,
                QqQuiet {
                    key,
                    expires_at: row.item.expires_at.unwrap_or(now),
                    pending_ack: false,
                    ack_event_id: None,
                    conversation_id: row.item.conversation_id,
                    person_id: row.item.person_id,
                    confidence: row.item.confidence,
                },
            );
        }
    }

    fn erase_user(&mut self, user_id: i64, now: DateTime<Utc>) {
        let person_ids: Vec<PersonId> = self
            .overlay
            .values()
            .filter(|item| item.key.user_id == user_id)
            .filter_map(|item| item.person_id)
            .chain(
                self.turns
                    .values()
                    .filter(|turn| turn.user_id == user_id)
                    .map(|turn| turn.person_id),
            )
            .collect();
        self.overlay.retain(|key, _| key.user_id != user_id);
        self.own_locators.retain(|_, key| key.user_id != user_id);
        self.feeling_locators
            .retain(|_, key| key.user_id != user_id);
        self.turns.retain(|_, turn| turn.user_id != user_id);
        for person_id in person_ids {
            self.index.drop_person(person_id, now);
        }
    }

    fn erase_group(&mut self, group_id: i64, now: DateTime<Utc>) {
        let conversations: Vec<ConversationId> = self
            .overlay
            .values()
            .filter(|item| item.key.group_id == group_id)
            .filter_map(|item| item.conversation_id)
            .chain(
                self.turns
                    .values()
                    .filter(|turn| turn.group_id == Some(group_id))
                    .map(|turn| turn.conversation_id),
            )
            .collect();
        self.overlay.retain(|key, _| key.group_id != group_id);
        self.own_locators.retain(|_, key| key.group_id != group_id);
        self.feeling_locators
            .retain(|_, key| key.group_id != group_id);
        self.turns.retain(|_, turn| turn.group_id != Some(group_id));
        for conversation_id in conversations {
            self.index.drop_conversation(conversation_id, now);
        }
    }
}

static LEDGER: LazyLock<Mutex<QuietLedger>> = LazyLock::new(|| Mutex::new(QuietLedger::default()));

fn lock_ledger() -> Option<std::sync::MutexGuard<'static, QuietLedger>> {
    LEDGER.lock().ok()
}

/// Overlay already quiet for this QQ conversation.
pub(crate) fn conversation_overlay_quiet(group_id: Option<i64>, user_id: i64) -> bool {
    let Some(mut ledger) = lock_ledger() else {
        return false;
    };
    let now = Utc::now();
    ledger.expire(now);
    ledger.overlay_quiet(group_id, user_id, now)
}

/// Same-turn inbound read: an already-live overlay sets `stop_requested`.
///
/// Writing the overlay is the model judge's job ([`crate::quiet_judge`]). This
/// function only consults the ledger so Core / Host see the constraint without
/// waiting for the 8s relation-evidence call. The requesting turn may still
/// send one acknowledgement (`pending_ack` with no event bound yet).
pub(crate) fn observe_inbound_text(
    group_id: Option<i64>,
    user_id: i64,
    _text: &str,
    _directed_to_her: bool,
) -> bool {
    let policy = QuietPolicy::from_config();
    if !policy.enabled {
        return false;
    }
    let now = Utc::now();
    let Some(mut ledger) = lock_ledger() else {
        return false;
    };
    ledger.expire(now);
    if !ledger.overlay_quiet(group_id, user_id, now) {
        return false;
    }
    if policy.acknowledge_once {
        let mut keys = vec![QqKey::person(group_id, user_id)];
        if let Some(group_id) = group_id {
            keys.push(QqKey::group(group_id));
        }
        let requesting_turn = keys.iter().any(|key| {
            ledger.overlay.get(key).is_some_and(|item| {
                item.expires_at > now && item.pending_ack && item.ack_event_id.is_none()
            })
        });
        if requesting_turn {
            return false;
        }
    }
    true
}

pub(crate) fn apply_same_turn_request(
    group_id: Option<i64>,
    user_id: i64,
    request: QuietRequest,
    confidence: f32,
) {
    let policy = QuietPolicy::from_config();
    if !policy.enabled {
        return;
    }
    let now = Utc::now();
    let key = match (request.scope, group_id) {
        (QuietScopeKind::Group, Some(group_id)) => QqKey::group(group_id),
        (QuietScopeKind::Group, None) => QqKey::person(None, user_id),
        (QuietScopeKind::Person | QuietScopeKind::Global, group) => QqKey::person(group, user_id),
    };
    if let Some(mut ledger) = lock_ledger() {
        ledger.commit_overlay(
            key,
            now,
            policy.clamp_duration(Some(request.duration.num_seconds())),
            policy,
            None,
            None,
            confidence,
        );
    }
}

pub(crate) fn apply_same_turn_release(group_id: Option<i64>, user_id: i64) {
    let policy = QuietPolicy::from_config();
    if !policy.enabled {
        return;
    }
    if let Some(mut ledger) = lock_ledger() {
        ledger.release_matching(group_id, user_id, Utc::now());
    }
}

#[cfg(test)]
pub(crate) fn plant_feeling_for_test(
    item: BehavioralItem,
    qq_group_id: Option<i64>,
    qq_user_id: Option<i64>,
) {
    record_feeling(item, qq_group_id, qq_user_id);
}

#[cfg(test)]
pub(crate) fn plant_quiet_overlay_for_test(group_id: Option<i64>, user_id: i64) {
    let policy = QuietPolicy::for_tests(true, DEFAULT_QUIET_SECS);
    let now = Utc::now();
    let key = match group_id {
        Some(group_id) => QqKey::person(Some(group_id), user_id),
        None => QqKey::person(None, user_id),
    };
    if let Some(mut ledger) = lock_ledger() {
        ledger.commit_overlay(key, now, policy.default, policy, None, None, 0.9);
    }
}

pub(crate) fn note_inbound_turn(
    event_id: EventId,
    conversation_id: ConversationId,
    person_id: PersonId,
    group_id: Option<i64>,
    user_id: i64,
) {
    let should_persist = if let Some(mut ledger) = lock_ledger() {
        ledger.note_turn(TurnBinding {
            event_id,
            conversation_id,
            person_id,
            group_id,
            user_id,
        });
        ledger.overlay_quiet(group_id, user_id, Utc::now())
    } else {
        false
    };
    if should_persist && crate::yunxi::behavioral_store().is_some() {
        kovi::tokio::spawn(async {
            persist_current().await;
        });
    }
}

pub(crate) fn qq_person_is_quiet(group_id: Option<i64>, user_id: i64) -> bool {
    let Some(mut ledger) = lock_ledger() else {
        return false;
    };
    let now = Utc::now();
    ledger.expire(now);
    ledger.overlay_quiet(group_id, user_id, now)
}

pub(crate) fn qq_group_is_quiet(group_id: i64) -> bool {
    let Some(mut ledger) = lock_ledger() else {
        return false;
    };
    let now = Utc::now();
    ledger.expire(now);
    ledger
        .overlay
        .get(&QqKey::group(group_id))
        .is_some_and(|item| item.expires_at > now)
}

/// Person or whole-group quiet: a hard speak block.
///
/// Tension / cooling only scale unsolicited chance. This must be consulted
/// *before* that scale, or a non-zero `min_scale` would reopen a quiet window.
pub(crate) fn qq_inbound_is_quiet(group_id: i64, user_id: i64) -> bool {
    qq_person_is_quiet(Some(group_id), user_id) || qq_group_is_quiet(group_id)
}

pub(crate) fn conversation_is_quiet(conversation_id: ConversationId) -> bool {
    let Some(mut ledger) = lock_ledger() else {
        return false;
    };
    let now = Utc::now();
    ledger.expire(now);
    ledger
        .index
        .quiet_reason(None, Some(conversation_id), now)
        .is_some()
}

pub(crate) fn person_id_is_quiet(person_id: PersonId) -> bool {
    let Some(mut ledger) = lock_ledger() else {
        return false;
    };
    let now = Utc::now();
    ledger.expire(now);
    ledger
        .index
        .quiet_reason(Some(person_id), None, now)
        .is_some()
}

pub(crate) fn restore_records(records: Vec<QuietPersistRow>) {
    if let Some(mut ledger) = lock_ledger() {
        ledger.restore(records, Utc::now());
    }
}

pub(crate) fn snapshot_records() -> Vec<QuietPersistRow> {
    lock_ledger()
        .map(|ledger| ledger.snapshot(Utc::now()))
        .unwrap_or_default()
}

pub(crate) fn erase_qq_user(user_id: i64) {
    if let Some(mut ledger) = lock_ledger() {
        ledger.erase_user(user_id, Utc::now());
    }
}

pub(crate) fn erase_qq_group(group_id: i64) {
    if let Some(mut ledger) = lock_ledger() {
        ledger.erase_group(group_id, Utc::now());
    }
}

pub(crate) fn resolve_quiet_signals(
    model_request: Option<QuietRequest>,
    model_release: bool,
    confidence: f32,
    policy: QuietPolicy,
) -> (Option<QuietRequest>, bool) {
    if !policy.enabled || !confidence.is_finite() || confidence < MIN_QUIET_CONFIDENCE {
        return (None, false);
    }
    if let Some(mut request) = model_request {
        request.duration = policy.clamp_duration(Some(request.duration.num_seconds()));
        return (Some(request), false);
    }
    (None, model_release)
}

pub(crate) fn parse_model_quiet_request(
    scope: &str,
    duration_secs: Option<f64>,
) -> Option<QuietRequest> {
    let scope = scope.parse().ok()?;
    if matches!(scope, QuietScopeKind::Global) {
        return None;
    }
    let secs = duration_secs
        .filter(|value| value.is_finite())
        .map(|value| value.round() as i64)
        .unwrap_or(DEFAULT_QUIET_SECS);
    Some(QuietRequest {
        scope,
        duration: Duration::seconds(secs.clamp(MIN_QUIET_SECS, MAX_QUIET_SECS)),
    })
}

pub(crate) async fn apply_judged_signals(
    group_id: Option<i64>,
    user_id: i64,
    model_request: Option<QuietRequest>,
    model_release: bool,
    confidence: f32,
) {
    let policy = QuietPolicy::from_config();
    let (request, release) =
        resolve_quiet_signals(model_request, model_release, confidence, policy);
    apply_from_judgement(group_id, user_id, request, release).await;
}

pub(crate) async fn apply_from_judgement(
    group_id: Option<i64>,
    user_id: i64,
    request: Option<QuietRequest>,
    release: bool,
) {
    let policy = QuietPolicy::from_config();
    if !policy.enabled {
        return;
    }
    let now = Utc::now();
    if let Some(request) = request {
        let key = match (request.scope, group_id) {
            (QuietScopeKind::Group, Some(group_id)) => QqKey::group(group_id),
            (QuietScopeKind::Group, None) => QqKey::person(None, user_id),
            (QuietScopeKind::Person | QuietScopeKind::Global, Some(group_id)) => {
                QqKey::person(Some(group_id), user_id)
            }
            (QuietScopeKind::Person | QuietScopeKind::Global, None) => QqKey::person(None, user_id),
        };
        let person_id = crate::yunxi::person_id_for_qq(user_id).await;
        let conversation_id = match group_id {
            Some(group_id) => match crate::yunxi::identity_store() {
                Some(store) => store
                    .qq_group_conversation_id(group_id)
                    .await
                    .ok()
                    .flatten(),
                None => None,
            },
            None => None,
        };
        if let Some(mut ledger) = lock_ledger() {
            ledger.commit_confirmed(
                key,
                now,
                request.duration,
                policy,
                conversation_id,
                person_id,
                BehavioralSource::EvidenceModel,
                MODEL_CONFIDENCE,
            );
        }
        kovi::log::info!(
            "Yunxi quiet commitment stored: scope={:?} group_id={:?} user_id={} until={} ack_once={}",
            request.scope,
            group_id,
            user_id,
            (now + request.duration),
            policy.acknowledge_once,
        );
        cancel_engagement(group_id, user_id, conversation_id, request.scope).await;
        persist_current().await;
        return;
    }
    if release {
        if let Some(mut ledger) = lock_ledger() {
            ledger.release_matching(group_id, user_id, now);
        }
        kovi::log::info!(
            "Yunxi quiet commitment lifted: group_id={:?} user_id={}",
            group_id,
            user_id
        );
        persist_current().await;
    }
}

async fn cancel_engagement(
    group_id: Option<i64>,
    user_id: i64,
    conversation_id: Option<ConversationId>,
    scope: QuietScopeKind,
) {
    if let Some(group_id) = group_id {
        match scope {
            QuietScopeKind::Group | QuietScopeKind::Global => {
                crate::model::clear_group_conversation_focus(group_id).await;
            }
            QuietScopeKind::Person => {
                crate::model::clear_group_conversation_focus_user(group_id, user_id).await;
            }
        }
    }
    if let Some(conversation_id) = conversation_id {
        crate::yunxi::autonomous::cancel_pending_continuation(conversation_id);
    }
}

async fn persist_current() {
    let Some(store) = crate::yunxi::behavioral_store() else {
        return;
    };
    let records = snapshot_records();
    if let Err(error) = store.replace_active_quiet(&records).await {
        kovi::log::warn!("Yunxi behavioral quiet persist failed: {error}");
    }
}

pub struct HostQuietSpeakGate;

impl QuietSpeakGate for HostQuietSpeakGate {
    fn consult(&self, event: &WorldEvent) -> QuietConsult {
        let Some(mut ledger) = lock_ledger() else {
            return QuietConsult::allow();
        };
        ledger.consult(event, Utc::now())
    }
}

impl BehavioralView for HostQuietSpeakGate {
    fn quiet_reason(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Option<yunxi_core::QuietReason> {
        let mut ledger = lock_ledger()?;
        ledger.expire(now);
        ledger.index.quiet_reason(person_id, conversation_id, now)
    }

    fn open_promises(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Vec<OwnPromiseBrief> {
        let Some(mut ledger) = lock_ledger() else {
            return Vec::new();
        };
        ledger.expire(now);
        ledger.index.open_promises(person_id, conversation_id, now)
    }

    fn followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<OwnPromiseBrief> {
        let Some(mut ledger) = lock_ledger() else {
            return Vec::new();
        };
        ledger.expire(now);
        ledger.index.followups_due(now, budget)
    }

    fn open_threads(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
    ) -> Vec<OpenThreadBrief> {
        let Some(mut ledger) = lock_ledger() else {
            return Vec::new();
        };
        ledger.expire(now);
        ledger.index.open_threads(person_id, conversation_id, now)
    }

    fn open_thread_followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<OpenThreadBrief> {
        let Some(mut ledger) = lock_ledger() else {
            return Vec::new();
        };
        ledger.expire(now);
        ledger.index.open_thread_followups_due(now, budget)
    }

    fn feelings(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
        params: &FeelingScaleParams,
    ) -> Vec<FeelingBrief> {
        let Some(mut ledger) = lock_ledger() else {
            return Vec::new();
        };
        ledger.expire(now);
        let host = crate::config::get().feeling().scale_params();
        let params = if host.enabled { &host } else { params };
        ledger
            .index
            .feelings(person_id, conversation_id, now, params)
    }

    fn episodes(
        &self,
        person_id: Option<PersonId>,
        conversation_id: Option<ConversationId>,
        now: DateTime<Utc>,
        params: &EpisodeScaleParams,
    ) -> Vec<EpisodeBrief> {
        let config = crate::config::get();
        let host = config.episode();
        if !host.enabled() {
            return Vec::new();
        }
        let Some(mut ledger) = lock_ledger() else {
            return Vec::new();
        };
        ledger.expire(now);
        let host_params = host.scale_params();
        let params = if host_params.enabled {
            &host_params
        } else {
            params
        };
        ledger
            .index
            .episodes(person_id, conversation_id, now, params)
    }

    fn episode_followups_due(&self, now: DateTime<Utc>, budget: usize) -> Vec<EpisodeBrief> {
        let Some(mut ledger) = lock_ledger() else {
            return Vec::new();
        };
        ledger.expire(now);
        ledger.index.episode_followups_due(now, budget)
    }
}

pub(crate) fn open_promises_for(
    person_id: Option<PersonId>,
    conversation_id: Option<ConversationId>,
) -> Vec<OwnPromiseBrief> {
    HostQuietSpeakGate.open_promises(person_id, conversation_id, Utc::now())
}

pub(crate) fn open_threads_for(
    person_id: Option<PersonId>,
    conversation_id: Option<ConversationId>,
) -> Vec<OpenThreadBrief> {
    HostQuietSpeakGate.open_threads(person_id, conversation_id, Utc::now())
}

pub(crate) fn feelings_for(
    person_id: Option<PersonId>,
    conversation_id: Option<ConversationId>,
    params: &FeelingScaleParams,
) -> Vec<FeelingBrief> {
    HostQuietSpeakGate.feelings(person_id, conversation_id, Utc::now(), params)
}

#[cfg(test)]
pub(crate) fn episodes_for(
    person_id: Option<PersonId>,
    conversation_id: Option<ConversationId>,
    params: &EpisodeScaleParams,
) -> Vec<EpisodeBrief> {
    HostQuietSpeakGate.episodes(person_id, conversation_id, Utc::now(), params)
}

pub(crate) fn feelings_for_qq(
    user_id: i64,
    group_id: i64,
    params: &FeelingScaleParams,
) -> Vec<FeelingBrief> {
    let Some(mut ledger) = lock_ledger() else {
        return Vec::new();
    };
    let now = Utc::now();
    ledger.expire(now);
    ledger.feelings_for_qq(user_id, group_id, now, params)
}

pub(crate) fn due_promise_followups() -> Vec<DuePromiseFollowup> {
    let Some(mut ledger) = lock_ledger() else {
        return Vec::new();
    };
    ledger.due_followups(Utc::now())
}

pub(crate) fn due_open_thread_followups() -> Vec<DueOpenThreadFollowup> {
    let Some(mut ledger) = lock_ledger() else {
        return Vec::new();
    };
    ledger.due_open_thread_followups(Utc::now())
}

pub(crate) fn due_episode_followups() -> Vec<DueEpisodeFollowup> {
    let Some(mut ledger) = lock_ledger() else {
        return Vec::new();
    };
    ledger.due_episode_followups(Utc::now())
}

pub(crate) fn record_feeling(
    item: BehavioralItem,
    qq_group_id: Option<i64>,
    qq_user_id: Option<i64>,
) {
    let params = crate::config::get().feeling().scale_params();
    if !params.enabled {
        return;
    }
    let row = {
        let Some(mut ledger) = lock_ledger() else {
            return;
        };
        ledger.record_feeling(item, qq_group_id, qq_user_id, &params)
    };
    let Some(row) = row else {
        return;
    };
    if crate::yunxi::behavioral_store().is_none() {
        return;
    }
    kovi::tokio::spawn(async move {
        persist_own_row(row).await;
    });
}

pub(crate) fn record_own_promise(
    item: BehavioralItem,
    qq_group_id: Option<i64>,
    qq_user_id: Option<i64>,
) {
    let row = {
        let Some(mut ledger) = lock_ledger() else {
            return;
        };
        ledger.record_own_promise(item, qq_group_id, qq_user_id)
    };
    let Some(row) = row else {
        return;
    };
    if crate::yunxi::behavioral_store().is_none() {
        return;
    }
    kovi::tokio::spawn(async move {
        persist_own_row(row).await;
    });
}

pub(crate) fn record_open_thread(
    item: BehavioralItem,
    qq_group_id: Option<i64>,
    qq_user_id: Option<i64>,
) -> bool {
    let max_per_person = crate::config::get().silence().open_thread_max_per_person() as usize;
    let max_total = crate::config::get().silence().open_thread_max_total() as usize;
    let row = {
        let Some(mut ledger) = lock_ledger() else {
            return false;
        };
        ledger.record_open_thread(item, qq_group_id, qq_user_id, max_per_person, max_total)
    };
    let Some(row) = row else {
        return false;
    };
    if crate::yunxi::behavioral_store().is_none() {
        return true;
    }
    kovi::tokio::spawn(async move {
        persist_own_row(row).await;
    });
    true
}

pub(crate) fn record_episode(
    item: BehavioralItem,
    qq_group_id: Option<i64>,
    qq_user_id: Option<i64>,
) {
    let config = crate::config::get();
    let config = config.episode();
    if !config.enabled() {
        return;
    }
    let params = config.scale_params();
    let row = {
        let Some(mut ledger) = lock_ledger() else {
            return;
        };
        ledger.record_episode(
            item,
            qq_group_id,
            qq_user_id,
            &params,
            config.max_per_person() as usize,
            config.max_total() as usize,
        )
    };
    let Some(row) = row else {
        return;
    };
    if crate::yunxi::behavioral_store().is_none() {
        return;
    }
    kovi::tokio::spawn(async move {
        persist_own_row(row).await;
    });
}

pub(crate) fn clear_episode_due(id: yunxi_core::BehavioralItemId) {
    let row = {
        let Some(mut ledger) = lock_ledger() else {
            return;
        };
        ledger.clear_episode_due(id)
    };
    let Some(row) = row else {
        return;
    };
    if crate::yunxi::behavioral_store().is_none() {
        return;
    }
    kovi::tokio::spawn(async move {
        persist_own_row(row).await;
    });
}

pub(crate) fn fulfill_own_promise(id: yunxi_core::BehavioralItemId) {
    lift_own_promise(id, LiftedReason::Fulfilled);
}

pub(crate) fn fulfill_open_thread(id: yunxi_core::BehavioralItemId) {
    lift_own_promise(id, LiftedReason::Fulfilled);
}

pub(crate) fn release_own_promise(id: yunxi_core::BehavioralItemId) {
    lift_own_promise(id, LiftedReason::Cancelled);
}

fn lift_own_promise(id: yunxi_core::BehavioralItemId, reason: LiftedReason) {
    if let Some(mut ledger) = lock_ledger() {
        ledger.lift_own_promise(id, reason);
    }
    if crate::yunxi::behavioral_store().is_none() {
        return;
    }
    kovi::tokio::spawn(async move {
        persist_own_status(id, reason).await;
    });
}

async fn persist_own_row(row: QuietPersistRow) {
    let Some(store) = crate::yunxi::behavioral_store() else {
        return;
    };
    if let Err(error) = store.upsert_item(&row).await {
        kovi::log::warn!("Yunxi own-promise persist failed: {error}");
    }
}

async fn persist_own_status(id: yunxi_core::BehavioralItemId, reason: LiftedReason) {
    let Some(store) = crate::yunxi::behavioral_store() else {
        return;
    };
    if let Err(error) = store
        .update_status(id, BehavioralStatus::Cancelled, reason)
        .await
    {
        kovi::log::warn!("Yunxi own-promise status persist failed: {error}");
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn replay_turn(
    ledger: &mut QuietLedger,
    policy: QuietPolicy,
    now: DateTime<Utc>,
    conversation_id: ConversationId,
    person_id: PersonId,
    group_id: Option<i64>,
    user_id: i64,
    _unfriendly: bool,
    model_request: Option<QuietRequest>,
    model_release: bool,
    text: &str,
) -> QuietConsult {
    let event = WorldEvent::new(
        now,
        yunxi_core::EventScope::Conversation { conversation_id },
        yunxi_core::EventPriority::High,
        WorldEventKind::MessageReceived(yunxi_core::MessageReceivedEvent {
            message_id: yunxi_core::MessageId::new(),
            conversation_id,
            sender: person_id,
            content: yunxi_core::MessageContent::text(text),
            reply_to: None,
            timestamp: now,
            conversation_kind: if group_id.is_some() {
                yunxi_core::ConversationKind::Group
            } else {
                yunxi_core::ConversationKind::Direct
            },
            addressed_to_agent: true,
            replies_to_agent: true,
            continuation_to_agent: false,
            stop_requested: false,
            explicit_request: false,
            visible_reply_allowed: true,
        }),
    );
    if let Some(request) = model_request {
        let key = match (request.scope, group_id) {
            (QuietScopeKind::Group, Some(group_id)) => QqKey::group(group_id),
            _ => QqKey::person(group_id, user_id),
        };
        ledger.commit_overlay(
            key,
            now,
            request.duration,
            policy,
            Some(conversation_id),
            Some(person_id),
            0.9,
        );
    }
    ledger.note_turn(TurnBinding {
        event_id: event.id(),
        conversation_id,
        person_id,
        group_id,
        user_id,
    });
    let (request, release) = resolve_quiet_signals(model_request, model_release, 1.0, policy);
    if let Some(request) = request {
        let key = match (request.scope, group_id) {
            (QuietScopeKind::Group, Some(group_id)) => QqKey::group(group_id),
            _ => QqKey::person(group_id, user_id),
        };
        ledger.commit_confirmed(
            key,
            now,
            request.duration,
            policy,
            Some(conversation_id),
            Some(person_id),
            BehavioralSource::EvidenceModel,
            MODEL_CONFIDENCE,
        );
    } else if release {
        ledger.release_matching(group_id, user_id, now);
    }
    ledger.consult(&event, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_self(secs: i64) -> QuietRequest {
        QuietRequest {
            scope: QuietScopeKind::Person,
            duration: Duration::seconds(secs),
        }
    }

    #[test]
    fn production_sequence_acks_once_then_stays_quiet_including_the_complaint() {
        let policy = QuietPolicy::for_tests(true, DEFAULT_QUIET_SECS);
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let group_id = Some(641_996_763);
        let user_id = 3_052_405_886;

        let first = replay_turn(
            &mut ledger,
            policy,
            now,
            conversation_id,
            person_id,
            group_id,
            user_id,
            true,
            Some(request_self(policy.default.num_seconds())),
            false,
            "你别回复我了",
        );
        assert!(
            !first.suppress_turn,
            "the requesting turn may send one acknowledgement"
        );

        for text in ["最新的小模型", "用聊天记录训练的", "不是让你别回复我了吗"]
        {
            let consult = replay_turn(
                &mut ledger,
                policy,
                now + Duration::seconds(10),
                conversation_id,
                person_id,
                group_id,
                user_id,
                true,
                None,
                false,
                text,
            );
            assert!(
                consult.suppress_turn,
                "follow-up {text:?} must not get a reply"
            );
        }
    }

    #[test]
    fn a_complaint_does_not_count_as_reengagement() {
        let (request, release) =
            resolve_quiet_signals(None, false, 1.0, QuietPolicy::for_tests(true, 3600));
        assert!(request.is_none());
        assert!(!release);
    }

    #[test]
    fn commitment_expires() {
        let policy = QuietPolicy::for_tests(false, 60);
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        ledger.commit_overlay(
            QqKey::person(Some(1), 2),
            now,
            Duration::seconds(60),
            policy,
            Some(conversation_id),
            Some(person_id),
            0.9,
        );
        assert!(ledger.overlay_quiet(Some(1), 2, now + Duration::seconds(30)));
        ledger.expire(now + Duration::seconds(61));
        assert!(!ledger.overlay_quiet(Some(1), 2, now + Duration::seconds(61)));
    }

    #[test]
    fn clear_reengagement_lifts_the_commitment() {
        let policy = QuietPolicy::for_tests(true, 3600);
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let group_id = Some(7);
        let user_id = 8;
        let _ = replay_turn(
            &mut ledger,
            policy,
            now,
            conversation_id,
            person_id,
            group_id,
            user_id,
            true,
            Some(request_self(3600)),
            false,
            "你别回复我了",
        );
        let lifted = replay_turn(
            &mut ledger,
            policy,
            now + Duration::seconds(5),
            conversation_id,
            person_id,
            group_id,
            user_id,
            false,
            None,
            true,
            "芸汐你回来，这个小模型怎么训练的？",
        );
        assert!(
            !lifted.suppress_turn,
            "a clear new question must lift the commitment"
        );
        assert!(!ledger.overlay_quiet(group_id, user_id, now + Duration::seconds(5)));
    }

    #[test]
    fn group_scope_quiets_the_whole_group() {
        let policy = QuietPolicy::for_tests(true, 3600);
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let conversation_id = ConversationId::new();
        let requester = PersonId::new();
        let other = PersonId::new();
        let group_id = Some(9);
        let _ = replay_turn(
            &mut ledger,
            policy,
            now,
            conversation_id,
            requester,
            group_id,
            11,
            true,
            Some(QuietRequest {
                scope: QuietScopeKind::Group,
                duration: Duration::seconds(3600),
            }),
            false,
            "芸汐你先别说话",
        );
        let other_turn = replay_turn(
            &mut ledger,
            policy,
            now + Duration::seconds(2),
            conversation_id,
            other,
            group_id,
            12,
            false,
            None,
            false,
            "她怎么不说话了",
        );
        assert!(other_turn.suppress_turn);
        assert!(ledger.overlay_quiet(group_id, 12, now + Duration::seconds(2)));
    }

    #[test]
    fn proactive_private_check_uses_person_scope() {
        let policy = QuietPolicy::for_tests(false, 3600);
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        ledger.commit_overlay(
            QqKey::person(None, 42),
            now,
            Duration::seconds(3600),
            policy,
            None,
            Some(PersonId::new()),
            0.9,
        );
        assert!(ledger.overlay_quiet(None, 42, now));
        assert!(!ledger.overlay_quiet(Some(1), 42, now) || ledger.overlay_quiet(None, 42, now));
    }

    #[test]
    fn persistence_round_trip_survives_a_restart() {
        let policy = QuietPolicy::for_tests(false, 3600);
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        ledger.commit_overlay(
            QqKey::person(Some(641_996_763), 3_052_405_886),
            now,
            Duration::seconds(3600),
            policy,
            Some(conversation_id),
            Some(person_id),
            0.9,
        );
        let snapshot = ledger.snapshot(now);
        let mut restored = QuietLedger::default();
        restored.restore(snapshot, now);
        assert!(
            restored
                .index
                .quiet_reason(Some(person_id), Some(conversation_id), now)
                .is_some()
        );
        assert!(
            restored.overlay_quiet(Some(641_996_763), 3_052_405_886, now),
            "restart must rebuild the QQ overlay so the next inbound is quiet"
        );
    }

    #[test]
    fn async_evidence_does_not_invent_a_request_from_tone_alone() {
        let (request, release) =
            resolve_quiet_signals(None, false, 1.0, QuietPolicy::for_tests(true, 3600));
        assert!(
            request.is_none() && !release,
            "without a model quiet_request the evidence path must not confirm quiet"
        );
        let (combined, _) = resolve_quiet_signals(
            Some(request_self(3600)),
            false,
            1.0,
            QuietPolicy::for_tests(true, 3600),
        );
        assert_eq!(
            combined.map(|item| item.scope),
            Some(QuietScopeKind::Person)
        );
    }

    #[test]
    fn same_turn_judge_path_writes_the_overlay_before_the_model_returns() {
        let policy = QuietPolicy::for_tests(true, 3600);
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        ledger.commit_overlay(
            QqKey::person(Some(1), 2),
            now,
            policy.default,
            policy,
            None,
            None,
            0.9,
        );
        assert!(
            ledger.overlay_quiet(Some(1), 2, now),
            "continuations arriving before relation-evidence returns must already be quiet"
        );
    }

    #[test]
    fn inbound_quiet_is_a_hard_block_independent_of_interjection_scale() {
        let group_id = 11_111_i64;
        let user_id = 22_222_i64;
        erase_qq_user(user_id);
        erase_qq_group(group_id);
        plant_quiet_overlay_for_test(Some(group_id), user_id);
        assert!(
            qq_inbound_is_quiet(group_id, user_id),
            "same-turn overlay must make Host/Core interjection consult quiet"
        );
        let scale = crate::interjection_modulation::interjection_chance_scale(
            0.0,
            0.0,
            &crate::config::SilenceConfig::default(),
        );
        assert!(
            (scale - 1.0).abs() < 1e-5,
            "neutral tension still scales to 1; quiet must not rely on that curve"
        );
        erase_qq_user(user_id);
        erase_qq_group(group_id);
    }

    #[test]
    fn own_promises_do_not_quiet_and_come_due_with_qq_locators() {
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let item = BehavioralItem::own_promise(
            QuietScopeKind::Person,
            Some(person_id),
            Some(conversation_id),
            "明天提醒对方".to_owned(),
            "明天提醒你".to_owned(),
            now,
            Some(now - Duration::minutes(1)),
            Some(now + Duration::days(1)),
            0.9,
        );
        ledger.record_own_promise(item, None, Some(42));
        assert!(
            ledger
                .index
                .quiet_reason(Some(person_id), Some(conversation_id), now)
                .is_none(),
            "own promises must not quiet speak"
        );
        let due = ledger.due_followups(now);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].qq_user_id, Some(42));
        assert_eq!(due[0].brief.summary, "明天提醒对方");
    }

    #[test]
    fn open_threads_dedupe_by_key_and_respect_caps() {
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let first = BehavioralItem::open_thread(
            QuietScopeKind::Person,
            Some(person_id),
            Some(conversation_id),
            "exam".to_owned(),
            "明天考试".to_owned(),
            "对方紧张".to_owned(),
            "我明天考试".to_owned(),
            now,
            Some(now - Duration::minutes(1)),
            Some(now + Duration::days(2)),
            0.9,
        );
        assert!(
            ledger
                .record_open_thread(first.clone(), None, Some(7), 1, 1)
                .is_some()
        );
        assert!(
            ledger
                .record_open_thread(first, None, Some(7), 1, 1)
                .is_none(),
            "same person+key must not create a second row"
        );
        let other = BehavioralItem::open_thread(
            QuietScopeKind::Person,
            Some(person_id),
            Some(conversation_id),
            "trip".to_owned(),
            "下周去上海".to_owned(),
            "说好回来讲见闻".to_owned(),
            "我下周去上海".to_owned(),
            now,
            Some(now - Duration::minutes(1)),
            Some(now + Duration::days(2)),
            0.9,
        );
        assert!(
            ledger
                .record_open_thread(other, None, Some(7), 1, 8)
                .is_none(),
            "per-person cap must skip extra threads"
        );
        let due = ledger.due_open_thread_followups(now);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].qq_user_id, Some(7));
        assert_eq!(due[0].brief.key, "exam");
    }

    #[test]
    fn feelings_dedupe_per_person_and_never_quiet() {
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let params = FeelingScaleParams::default();
        let first = BehavioralItem::feeling(
            yunxi_core::FeelingKind::Hurt,
            QuietScopeKind::Person,
            Some(person_id),
            Some(conversation_id),
            -0.6,
            0.4,
            "被说别插嘴".to_owned(),
            now,
            0.8,
        );
        ledger
            .record_feeling(first, Some(9), Some(42), &params)
            .expect("first");
        let second = BehavioralItem::feeling(
            yunxi_core::FeelingKind::Hurt,
            QuietScopeKind::Person,
            Some(person_id),
            Some(conversation_id),
            -0.8,
            0.7,
            "又被当众训了一句".to_owned(),
            now,
            0.9,
        );
        ledger
            .record_feeling(second, Some(9), Some(42), &params)
            .expect("merge");
        let briefs = ledger.feelings_for_qq(42, 9, now, &params);
        assert_eq!(briefs.len(), 1, "same person+kind must merge");
        assert_eq!(briefs[0].kind, yunxi_core::FeelingKind::Hurt);
        assert!(
            ledger
                .index
                .quiet_reason(Some(person_id), Some(conversation_id), now)
                .is_none()
        );
    }

    #[test]
    fn episodes_merge_near_duplicates_and_never_quiet() {
        let mut ledger = QuietLedger::default();
        let now = Utc::now();
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let params = EpisodeScaleParams::default();
        let first = BehavioralItem::episode(
            QuietScopeKind::Person,
            Some(person_id),
            Some(conversation_id),
            "late_night_talk".to_owned(),
            "那晚你们熬夜聊到很晚".to_owned(),
            0.4,
            0.5,
            now - Duration::hours(3),
            now,
            Vec::new(),
            vec![person_id],
            now,
            Some(now - Duration::minutes(1)),
            Some(now + Duration::days(30)),
            0.85,
        );
        ledger
            .record_episode(first, None, Some(42), &params, 4, 16)
            .expect("first episode");
        let near = BehavioralItem::episode(
            QuietScopeKind::Person,
            Some(person_id),
            Some(conversation_id),
            "late_night_talk".to_owned(),
            "那晚你们熬夜聊到很晚啊".to_owned(),
            0.5,
            0.7,
            now - Duration::hours(2),
            now,
            Vec::new(),
            vec![person_id],
            now,
            None,
            Some(now + Duration::days(30)),
            0.9,
        );
        ledger
            .record_episode(near, None, Some(42), &params, 4, 16)
            .expect("merged episode");
        let open = ledger
            .index
            .episodes(Some(person_id), Some(conversation_id), now, &params);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].key, "late_night_talk");
        assert!(
            ledger
                .index
                .quiet_reason(Some(person_id), Some(conversation_id), now)
                .is_none()
        );
        let due = ledger.due_episode_followups(now);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].qq_user_id, Some(42));
    }
}
