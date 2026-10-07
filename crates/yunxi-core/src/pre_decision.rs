//! Pre-decision features for the turn-decision replay log.
//!
//! These values are computed from the inbound event and a bounded in-memory
//! per-scope tracker **before** the speak/silent decision. Speaking must not
//! change the features attached to that same turn — otherwise the label leaks
//! into the training inputs (the same class of bug as storing post-decision
//! `state_delta_lines`).
//!
//! Core still does not read the system clock: every duration uses the event's
//! own `occurred_at`.

use crate::identity::{ConversationId, ConversationKind, PersonId};
use crate::perception::event::{WorldEvent, WorldEventKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

/// Consecutive inbound messages from the same sender count as one burst
/// while the gap is at most this many seconds.
pub const BURST_GAP_SECS: i64 = 20;
/// Rolling inbound window used by [`PreDecisionFeatures::group_activity_1m`].
pub const ACTIVITY_WINDOW_SECS: i64 = 60;
/// Hard cap on tracked conversation scopes (LRU eviction).
const MAX_TRACKED_SCOPES: usize = 256;
/// Inbound timestamps kept per scope (covers the 60s window with slack).
const MAX_INBOUND_TIMES: usize = 48;

/// Features that must be frozen before the speak/silent decision.
///
/// `secs_since_bot_spoke` / `secs_since_last_inbound` are `None` when that
/// event has never happened in the scope. `turngate_score` is `None` unless a
/// TurnGate/attention score was already computed on this path.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PreDecisionFeatures {
    pub mentioned_bot: bool,
    pub reply_to_bot: bool,
    pub is_private: bool,
    pub secs_since_bot_spoke: Option<i32>,
    pub secs_since_last_inbound: Option<i32>,
    pub burst_len: i16,
    pub group_activity_1m: i16,
    pub msg_chars: i16,
    pub has_question: bool,
    pub pre_state_delta_lines: i16,
    pub turngate_score: Option<f32>,
}

/// Bounded rolling activity for one conversation scope.
#[derive(Debug, Clone, Default)]
struct ScopeWindow {
    last_bot_spoke_at: Option<DateTime<Utc>>,
    last_inbound_at: Option<DateTime<Utc>>,
    last_inbound_sender: Option<PersonId>,
    burst_len: u16,
    inbound_at: VecDeque<DateTime<Utc>>,
}

/// In-memory per-scope tracker. Hot-path cost is a HashMap lookup plus a
/// short VecDeque scan; eviction is LRU and bounded.
#[derive(Debug, Clone, Default)]
pub struct ScopeActivityTracker {
    scopes: HashMap<ConversationId, ScopeWindow>,
    order: VecDeque<ConversationId>,
}

impl ScopeActivityTracker {
    #[cfg(test)]
    #[must_use]
    pub(crate) fn scope_count(&self) -> usize {
        self.scopes.len()
    }

    /// Read-only features for this inbound. Does **not** mutate the tracker,
    /// so a later speak cannot change the numbers already computed.
    #[must_use]
    pub(crate) fn preview_inbound(
        &self,
        conversation_id: ConversationId,
        sender: PersonId,
        at: DateTime<Utc>,
    ) -> (Option<i32>, Option<i32>, i16, i16) {
        let window = self.scopes.get(&conversation_id);
        let secs_since_bot_spoke = window
            .and_then(|w| w.last_bot_spoke_at)
            .and_then(|prev| secs_between(prev, at));
        let secs_since_last_inbound = window
            .and_then(|w| w.last_inbound_at)
            .and_then(|prev| secs_between(prev, at));
        let burst_len = next_burst_len(window, sender, at);
        let group_activity_1m = activity_including(window, at);
        (
            secs_since_bot_spoke,
            secs_since_last_inbound,
            burst_len,
            group_activity_1m,
        )
    }

    /// Record this inbound **after** [`Self::preview_inbound`] has been read.
    pub(crate) fn commit_inbound(
        &mut self,
        conversation_id: ConversationId,
        sender: PersonId,
        at: DateTime<Utc>,
    ) {
        let burst_len = next_burst_len(self.scopes.get(&conversation_id), sender, at);
        let window = self.touch(conversation_id);
        window.last_inbound_at = Some(at);
        window.last_inbound_sender = Some(sender);
        window.burst_len = u16::try_from(burst_len).unwrap_or(u16::MAX);
        window.inbound_at.push_back(at);
        prune_inbound_times(&mut window.inbound_at, at);
    }

    /// Record that the bot spoke in this scope. Must run **after** the
    /// features for the current turn have been frozen.
    pub(crate) fn record_bot_spoke(&mut self, conversation_id: ConversationId, at: DateTime<Utc>) {
        let window = self.touch(conversation_id);
        window.last_bot_spoke_at = Some(
            window
                .last_bot_spoke_at
                .map_or(at, |current| current.max(at)),
        );
    }

    fn touch(&mut self, conversation_id: ConversationId) -> &mut ScopeWindow {
        if let Some(index) = self.order.iter().position(|id| *id == conversation_id) {
            self.order.remove(index);
        }
        self.order.push_back(conversation_id);
        self.scopes.entry(conversation_id).or_default();
        while self.order.len() > MAX_TRACKED_SCOPES {
            if let Some(evicted) = self.order.pop_front()
                && evicted != conversation_id
            {
                self.scopes.remove(&evicted);
            }
        }
        self.scopes
            .get_mut(&conversation_id)
            .expect("scope inserted above")
    }
}

fn next_burst_len(window: Option<&ScopeWindow>, sender: PersonId, at: DateTime<Utc>) -> i16 {
    match window {
        Some(window) => {
            let continues = window.last_inbound_sender == Some(sender)
                && window.last_inbound_at.is_some_and(|prev| {
                    at.signed_duration_since(prev).num_seconds() <= BURST_GAP_SECS
                });
            if continues {
                i16::try_from(window.burst_len.saturating_add(1)).unwrap_or(i16::MAX)
            } else {
                1
            }
        }
        None => 1,
    }
}

fn activity_including(window: Option<&ScopeWindow>, at: DateTime<Utc>) -> i16 {
    let prior = window.map_or(0, |window| {
        window
            .inbound_at
            .iter()
            .filter(|prev| at.signed_duration_since(**prev).num_seconds() < ACTIVITY_WINDOW_SECS)
            .count()
    });
    i16::try_from(prior.saturating_add(1)).unwrap_or(i16::MAX)
}

fn prune_inbound_times(times: &mut VecDeque<DateTime<Utc>>, at: DateTime<Utc>) {
    while times
        .front()
        .is_some_and(|prev| at.signed_duration_since(*prev).num_seconds() >= ACTIVITY_WINDOW_SECS)
    {
        times.pop_front();
    }
    while times.len() > MAX_INBOUND_TIMES {
        times.pop_front();
    }
}

fn secs_between(earlier: DateTime<Utc>, later: DateTime<Utc>) -> Option<i32> {
    let secs = later.signed_duration_since(earlier).num_seconds();
    if secs < 0 {
        Some(0)
    } else {
        Some(i32::try_from(secs).unwrap_or(i32::MAX))
    }
}

/// Conversation this event belongs to, if any.
#[must_use]
pub(crate) fn event_conversation_id(event: &WorldEvent) -> Option<ConversationId> {
    match event.kind() {
        WorldEventKind::MessageReceived(message) => Some(message.conversation_id),
        WorldEventKind::MessageSent(message) => Some(message.conversation_id),
        _ => event.scope().conversation_id(),
    }
}

/// Count non-empty state-delta lines. Shared with the honest pre-decision
/// snapshot so train and serve use the same rule.
#[must_use]
pub(crate) fn count_delta_lines<S: AsRef<str>>(transitions: &[S]) -> u16 {
    u16::try_from(
        transitions
            .iter()
            .filter(|line| !line.as_ref().trim().is_empty())
            .count(),
    )
    .unwrap_or(u16::MAX)
}

/// Question-mark or Chinese question-particle heuristic. Cheap scan only.
#[must_use]
pub(crate) fn message_has_question(text: &str) -> bool {
    if text.contains('?') || text.contains('？') {
        return true;
    }
    const PARTICLES: &[&str] = &[
        "吗",
        "呢",
        "么",
        "嘛",
        "啥",
        "什么",
        "怎么",
        "怎样",
        "怎么样",
        "为什么",
        "为何",
        "是不是",
        "对不对",
        "好不好",
        "行不行",
    ];
    PARTICLES.iter().any(|particle| text.contains(particle))
}

/// `@` / name call: host `addressed_to_agent`, plus a platform-agnostic
/// fallback for the built-in names.
#[must_use]
pub(crate) fn text_calls_bot(text: &str) -> bool {
    text.contains("芸汐") || text.contains("云汐")
}

/// Compute every pre-decision feature from data already on the event.
///
/// `tracker` is borrowed immutably. Call [`ScopeActivityTracker::commit_inbound`]
/// only after this returns. `turngate_score` is left `None` — TurnGate runs
/// on the host coalesce path, not inside this decision.
#[must_use]
pub fn compute_pre_decision_features(
    event: &WorldEvent,
    tracker: &ScopeActivityTracker,
    pre_state_delta_lines: u16,
) -> PreDecisionFeatures {
    let mut features = PreDecisionFeatures {
        pre_state_delta_lines: i16::try_from(pre_state_delta_lines).unwrap_or(i16::MAX),
        turngate_score: None,
        ..PreDecisionFeatures::default()
    };

    let WorldEventKind::MessageReceived(message) = event.kind() else {
        if let Some(conversation_id) = event_conversation_id(event) {
            let (spoke, inbound, _, activity) =
                tracker.preview_inbound(conversation_id, PersonId::new(), event.occurred_at());
            features.secs_since_bot_spoke = spoke;
            features.secs_since_last_inbound = inbound;
            // Not an inbound message: do not pretend this starts a burst.
            features.burst_len = 0;
            features.group_activity_1m = activity.saturating_sub(1);
        }
        return features;
    };

    features.mentioned_bot =
        message.addressed_to_agent || text_calls_bot(message.content.as_text());
    features.reply_to_bot = message.replies_to_agent;
    features.is_private = message.conversation_kind == ConversationKind::Direct;
    features.msg_chars =
        i16::try_from(message.content.as_text().chars().count()).unwrap_or(i16::MAX);
    features.has_question = message_has_question(message.content.as_text());

    let (spoke, inbound, burst, activity) =
        tracker.preview_inbound(message.conversation_id, message.sender, event.occurred_at());
    features.secs_since_bot_spoke = spoke;
    features.secs_since_last_inbound = inbound;
    features.burst_len = burst;
    features.group_activity_1m = activity;
    features
}

/// Commit inbound activity and, after a speak decision, record that the bot
/// spoke. Features must already have been computed.
pub fn commit_scope_activity(
    event: &WorldEvent,
    tracker: &mut ScopeActivityTracker,
    bot_spoke: bool,
) {
    let at = event.occurred_at();
    if let WorldEventKind::MessageReceived(message) = event.kind() {
        tracker.commit_inbound(message.conversation_id, message.sender, at);
        if bot_spoke {
            tracker.record_bot_spoke(message.conversation_id, at);
        }
        return;
    }
    if bot_spoke && let Some(conversation_id) = event_conversation_id(event) {
        tracker.record_bot_spoke(conversation_id, at);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ACTIVITY_WINDOW_SECS, BURST_GAP_SECS, ScopeActivityTracker, commit_scope_activity,
        compute_pre_decision_features, count_delta_lines, message_has_question, text_calls_bot,
    };
    use crate::identity::{ConversationId, ConversationKind, MessageId, PersonId};
    use crate::perception::event::{
        EventPriority, MessageContent, MessageReceivedEvent, WorldEvent,
    };
    use chrono::{TimeZone, Utc};

    fn at(secs: i64) -> chrono::DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000 + secs, 0).unwrap()
    }

    fn inbound(
        conversation_id: ConversationId,
        sender: PersonId,
        text: &str,
        kind: ConversationKind,
        secs: i64,
    ) -> MessageReceivedEvent {
        MessageReceivedEvent {
            message_id: MessageId::new(),
            conversation_id,
            sender,
            content: MessageContent::text(text),
            reply_to: None,
            timestamp: at(secs),
            conversation_kind: kind,
            addressed_to_agent: false,
            replies_to_agent: false,
            continuation_to_agent: false,
            stop_requested: false,
            explicit_request: false,
            visible_reply_allowed: true,
        }
    }

    fn event_from(message: MessageReceivedEvent) -> WorldEvent {
        WorldEvent::message_received(EventPriority::Normal, message)
    }

    #[test]
    fn mention_and_reply_flags_come_from_the_inbound_envelope() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let mut message = inbound(
            conversation_id,
            sender,
            "芸汐在吗",
            ConversationKind::Group,
            0,
        );
        message.addressed_to_agent = true;
        message.replies_to_agent = true;
        let features = compute_pre_decision_features(
            &event_from(message),
            &ScopeActivityTracker::default(),
            0,
        );
        assert!(features.mentioned_bot);
        assert!(features.reply_to_bot);
        assert!(!features.is_private);
        assert!(features.has_question);
        assert_eq!(features.msg_chars, 4);
    }

    #[test]
    fn name_call_counts_as_mentioned_without_the_host_flag() {
        assert!(text_calls_bot("云汐看看这个"));
        let conversation_id = ConversationId::new();
        let message = inbound(
            conversation_id,
            PersonId::new(),
            "云汐",
            ConversationKind::Direct,
            0,
        );
        let features = compute_pre_decision_features(
            &event_from(message),
            &ScopeActivityTracker::default(),
            2,
        );
        assert!(features.mentioned_bot);
        assert!(features.is_private);
        assert_eq!(features.pre_state_delta_lines, 2);
        assert!(features.turngate_score.is_none());
    }

    #[test]
    fn question_heuristic_accepts_marks_and_particles() {
        assert!(message_has_question("what?"));
        assert!(message_has_question("在吗"));
        assert!(message_has_question("怎么了"));
        assert!(message_has_question("好不好"));
        assert!(!message_has_question("晚上吃面"));
    }

    #[test]
    fn first_inbound_has_null_gaps_and_burst_one() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let tracker = ScopeActivityTracker::default();
        let features = compute_pre_decision_features(
            &event_from(inbound(
                conversation_id,
                sender,
                "hi",
                ConversationKind::Group,
                0,
            )),
            &tracker,
            0,
        );
        assert_eq!(features.secs_since_bot_spoke, None);
        assert_eq!(features.secs_since_last_inbound, None);
        assert_eq!(features.burst_len, 1);
        assert_eq!(features.group_activity_1m, 1);
    }

    #[test]
    fn burst_and_activity_use_the_previous_inbound_only() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let other = PersonId::new();
        let mut tracker = ScopeActivityTracker::default();

        let first = event_from(inbound(
            conversation_id,
            sender,
            "1",
            ConversationKind::Group,
            0,
        ));
        let features = compute_pre_decision_features(&first, &tracker, 0);
        commit_scope_activity(&first, &mut tracker, false);
        assert_eq!(features.burst_len, 1);

        let second = event_from(inbound(
            conversation_id,
            sender,
            "2",
            ConversationKind::Group,
            10,
        ));
        let features = compute_pre_decision_features(&second, &tracker, 0);
        assert_eq!(features.secs_since_last_inbound, Some(10));
        assert_eq!(features.burst_len, 2);
        assert_eq!(features.group_activity_1m, 2);
        commit_scope_activity(&second, &mut tracker, false);

        let third = event_from(inbound(
            conversation_id,
            other,
            "3",
            ConversationKind::Group,
            15,
        ));
        let features = compute_pre_decision_features(&third, &tracker, 0);
        assert_eq!(features.burst_len, 1, "different sender resets the burst");
        commit_scope_activity(&third, &mut tracker, false);

        let fourth = event_from(inbound(
            conversation_id,
            sender,
            "4",
            ConversationKind::Group,
            15 + BURST_GAP_SECS + 1,
        ));
        let features = compute_pre_decision_features(&fourth, &tracker, 0);
        assert_eq!(features.burst_len, 1, "gap > 20s starts a new burst");
    }

    #[test]
    fn activity_window_drops_inbound_older_than_one_minute() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let mut tracker = ScopeActivityTracker::default();
        let first = event_from(inbound(
            conversation_id,
            sender,
            "old",
            ConversationKind::Group,
            0,
        ));
        commit_scope_activity(&first, &mut tracker, false);
        let later = event_from(inbound(
            conversation_id,
            sender,
            "new",
            ConversationKind::Group,
            ACTIVITY_WINDOW_SECS,
        ));
        let features = compute_pre_decision_features(&later, &tracker, 0);
        assert_eq!(features.group_activity_1m, 1);
        assert_eq!(
            features.secs_since_last_inbound,
            Some(ACTIVITY_WINDOW_SECS as i32)
        );
    }

    #[test]
    fn speaking_does_not_change_already_computed_features() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let mut tracker = ScopeActivityTracker::default();
        let event = event_from(inbound(
            conversation_id,
            sender,
            "芸汐在吗？",
            ConversationKind::Direct,
            30,
        ));
        let before = compute_pre_decision_features(&event, &tracker, 3);
        let snapshot = before.clone();

        commit_scope_activity(&event, &mut tracker, true);
        tracker.record_bot_spoke(conversation_id, at(30));
        let extra_transitions = vec![
            "affect.valence += 0.1".to_owned(),
            "relation.trust += 1".to_owned(),
        ];
        let after_speak_count = count_delta_lines(&extra_transitions);
        assert!(after_speak_count > 0);

        assert_eq!(
            before, snapshot,
            "the frozen feature struct must not move when the bot speaks"
        );
        assert_eq!(before.pre_state_delta_lines, 3);
        assert_eq!(before.secs_since_bot_spoke, None);
        assert!(before.is_private);
        assert!(before.mentioned_bot);
        assert!(before.has_question);

        let next = event_from(inbound(
            conversation_id,
            sender,
            "还在吗",
            ConversationKind::Direct,
            40,
        ));
        let later = compute_pre_decision_features(&next, &tracker, 0);
        assert_eq!(later.secs_since_bot_spoke, Some(10));
        assert_ne!(
            later.secs_since_bot_spoke, snapshot.secs_since_bot_spoke,
            "the *next* turn may see the speak; this turn must not"
        );
    }

    #[test]
    fn speak_and_silent_on_the_same_inbound_share_features() {
        let conversation_id = ConversationId::new();
        let sender = PersonId::new();
        let tracker = ScopeActivityTracker::default();
        let event = event_from(inbound(
            conversation_id,
            sender,
            "hello",
            ConversationKind::Group,
            0,
        ));
        let silent = compute_pre_decision_features(&event, &tracker, 1);
        let speak = compute_pre_decision_features(&event, &tracker, 1);
        assert_eq!(silent, speak);
        assert_eq!(silent.pre_state_delta_lines, 1);
    }

    #[test]
    fn tracker_evicts_oldest_scopes() {
        let mut tracker = ScopeActivityTracker::default();
        for _ in 0..300 {
            let id = ConversationId::new();
            tracker.commit_inbound(id, PersonId::new(), at(0));
        }
        assert!(tracker.scope_count() <= 256);
    }
}
