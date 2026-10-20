use crate::{Owner, Thought, ThoughtSource};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

/// A Core signal that asks the host to consider an autonomous conversation
/// turn. It is deliberately a request, not an action: the host still owns
/// routing, quotas, cooldowns, and admission into the event queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WakeReason {
    ThoughtPressure { source: ThoughtSource },
}

/// A bounded, deduplicated request from offline cognition to the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WakeRequest {
    pub owner: Owner,
    pub reason: WakeReason,
    pub salience: f32,
    pub dedupe_key: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    #[serde(default)]
    pub attempts: u8,
    /// 把她唤醒的那件事本身。旧请求没有这个字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
}

impl WakeRequest {
    pub(crate) fn from_thought(
        owner: Owner,
        thought: &Thought,
        salience: f32,
        created_at: DateTime<Utc>,
    ) -> Option<Self> {
        if owner.is_global() || !salience.is_finite() || !(0.0..=1.0).contains(&salience) {
            return None;
        }
        let expires_at = created_at.checked_add_signed(Duration::hours(1))?;
        Some(Self {
            owner,
            reason: WakeReason::ThoughtPressure {
                source: thought.source(),
            },
            salience,
            dedupe_key: format!("thought-pressure:{}:{}", owner_key(owner), thought.key()),
            created_at,
            expires_at,
            attempts: 0,
            subject: Some(thought.subject().trim().to_owned()).filter(|text| !text.is_empty()),
        })
    }

    #[must_use]
    pub fn is_expired_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }
}

fn owner_key(owner: Owner) -> String {
    match owner {
        Owner::Person(person_id) => format!("person:{person_id}"),
        Owner::Conversation(conversation_id) => format!("conversation:{conversation_id}"),
        Owner::Global => "global".to_owned(),
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct WakeRequestQueue {
    state: Arc<Mutex<WakeRequestState>>,
}

#[derive(Debug, Default)]
struct WakeRequestState {
    pending: VecDeque<WakeRequest>,
    claimed: HashMap<String, WakeRequest>,
}

const MAX_WAKE_REQUESTS: usize = 256;

impl WakeRequestQueue {
    pub(crate) fn enqueue(&self, request: WakeRequest, now: DateTime<Utc>) -> bool {
        if request.owner.is_global() || request.is_expired_at(now) {
            return false;
        }
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        prune_expired(&mut state, now);
        if state.claimed.contains_key(&request.dedupe_key)
            || state
                .pending
                .iter()
                .any(|queued| queued.dedupe_key == request.dedupe_key)
        {
            return false;
        }
        while state.pending.len() >= MAX_WAKE_REQUESTS {
            state.pending.pop_front();
        }
        state.pending.push_back(request);
        true
    }

    pub(crate) fn drain(&self, now: DateTime<Utc>) -> Vec<WakeRequest> {
        let Ok(mut state) = self.state.lock() else {
            return Vec::new();
        };
        prune_expired(&mut state, now);
        let requests = state.pending.drain(..).collect::<Vec<_>>();
        for request in &requests {
            state
                .claimed
                .insert(request.dedupe_key.clone(), request.clone());
        }
        requests
    }

    pub(crate) fn acknowledge(&self, dedupe_key: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.claimed.remove(dedupe_key);
        }
    }

    pub(crate) fn cancel_owners(&self, owners: &[Owner], now: DateTime<Utc>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        prune_expired(&mut state, now);
        state
            .pending
            .retain(|request| !owners.contains(&request.owner));
        state
            .claimed
            .retain(|_, request| !owners.contains(&request.owner));
    }
}

fn prune_expired(state: &mut WakeRequestState, now: DateTime<Utc>) {
    state.pending.retain(|request| !request.is_expired_at(now));
    state
        .claimed
        .retain(|_, request| !request.is_expired_at(now));
}

#[cfg(test)]
mod tests {
    use super::{WakeRequest, WakeRequestQueue};
    use crate::{Owner, PersonId, Thought, ThoughtSource};
    use chrono::{Duration, TimeZone, Utc};

    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 18, 12, 0, 0).unwrap()
    }

    fn request(owner: Owner) -> WakeRequest {
        let thought = Thought::new(
            ThoughtSource::Prediction,
            "an unresolved prediction",
            1.0,
            1.0,
            now(),
            Some(Duration::hours(3)),
        )
        .unwrap();
        WakeRequest::from_thought(owner, &thought, 0.9, now()).unwrap()
    }

    #[test]
    fn one_dedupe_key_is_claimed_once_until_acknowledged() {
        let queue = WakeRequestQueue::default();
        let owner = Owner::Person(PersonId::new());
        let first = request(owner);
        assert!(queue.enqueue(first.clone(), now()));
        assert!(!queue.enqueue(first.clone(), now()));
        assert_eq!(queue.drain(now()), vec![first.clone()]);
        assert!(queue.drain(now()).is_empty());
        assert!(!queue.enqueue(first.clone(), now()));
        queue.acknowledge(&first.dedupe_key);
        assert!(queue.enqueue(first, now()));
    }

    #[test]
    fn global_owner_and_expired_requests_never_enter_the_queue() {
        let queue = WakeRequestQueue::default();
        let mut global = request(Owner::Person(PersonId::new()));
        global.owner = Owner::Global;
        assert!(!queue.enqueue(global, now()));
        let mut expired = request(Owner::Person(PersonId::new()));
        expired.expires_at = now() - Duration::seconds(1);
        assert!(!queue.enqueue(expired, now()));
    }

    #[test]
    fn cancelling_an_owner_invalidates_pending_and_claimed_requests() {
        let queue = WakeRequestQueue::default();
        let owner = Owner::Person(PersonId::new());
        let first = request(owner);
        let other = request(Owner::Person(PersonId::new()));
        assert!(queue.enqueue(first.clone(), now()));
        assert!(queue.enqueue(other.clone(), now()));
        assert_eq!(queue.drain(now()), vec![first.clone(), other.clone()]);
        queue.cancel_owners(&[owner], now());
        assert!(queue.enqueue(first.clone(), now()));
        assert_eq!(queue.drain(now()), vec![first]);
    }
}
