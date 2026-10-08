//! Open-thread follow-ups: unfinished topics she can bring back later.
//!
//! Extraction shares the own-promise post-turn gateway call. This module owns
//! the kill switch, follow-up gates, and the due-thread scan. Wording is never
//! templated here — only Data/constraint for the model.

use crate::quiet_commitment::{self, DueOpenThreadFollowup};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use yunxi_core::{BehavioralItemId, MAX_OPEN_THREAD_FOLLOWUPS_DUE};

const FOLLOWUP_RETRY: std::time::Duration = std::time::Duration::from_secs(3_600);

static FOLLOWUP_ATTEMPTS: OnceLock<Mutex<HashMap<BehavioralItemId, Instant>>> = OnceLock::new();

fn followup_attempts() -> &'static Mutex<HashMap<BehavioralItemId, Instant>> {
    FOLLOWUP_ATTEMPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OpenThreadPolicy {
    pub enabled: bool,
    pub min_confidence: f32,
    pub max_per_person: u32,
    pub max_total: u32,
    pub default_ttl_days: i64,
    pub min_relationship_level: u8,
}

impl OpenThreadPolicy {
    pub(crate) fn from_config() -> Self {
        let config = crate::config::get();
        let silence = config.silence();
        Self {
            enabled: silence.open_thread_enabled(),
            min_confidence: silence.open_thread_min_confidence(),
            max_per_person: silence.open_thread_max_per_person(),
            max_total: silence.open_thread_max_total(),
            default_ttl_days: silence.open_thread_default_ttl_days() as i64,
            min_relationship_level: silence.open_thread_min_relationship_level(),
        }
    }
}

/// Every existing proactive gate that an unsolicited open-thread follow-up
/// must pass. Pure so tests can pin quiet / night / cooldown / limit / affinity
/// without spinning the chat loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpenThreadFollowUpGates {
    pub enabled: bool,
    pub quiet: bool,
    pub night: bool,
    pub daily_limit_reached: bool,
    pub cooldown_active: bool,
    pub relationship_level: u8,
    pub min_relationship_level: u8,
    pub affinity_ok: bool,
}

impl OpenThreadFollowUpGates {
    #[must_use]
    pub(crate) fn allow(self) -> bool {
        self.enabled
            && !self.quiet
            && !self.night
            && !self.daily_limit_reached
            && !self.cooldown_active
            && self.relationship_level >= self.min_relationship_level
            && self.affinity_ok
    }
}

#[must_use]
pub(crate) fn followups_ready(now: DateTime<Utc>) -> Vec<DueOpenThreadFollowup> {
    let policy = OpenThreadPolicy::from_config();
    if !policy.enabled || crate::own_promise::in_night_hours(now.with_timezone(&chrono::Local)) {
        return Vec::new();
    }
    let mut due = quiet_commitment::due_open_thread_followups();
    let Ok(mut attempts) = followup_attempts().lock() else {
        due.truncate(MAX_OPEN_THREAD_FOLLOWUPS_DUE);
        return due;
    };
    attempts.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(86_400));
    due.retain(|item| {
        attempts
            .get(&item.brief.id)
            .is_none_or(|at| at.elapsed() >= FOLLOWUP_RETRY)
    });
    due.truncate(MAX_OPEN_THREAD_FOLLOWUPS_DUE);
    due
}

pub(crate) fn mark_followup_attempted(id: BehavioralItemId) {
    if let Ok(mut attempts) = followup_attempts().lock() {
        attempts.insert(id, Instant::now());
    }
}

pub(crate) fn mark_followup_delivered(id: BehavioralItemId) {
    quiet_commitment::fulfill_open_thread(id);
    if let Ok(mut attempts) = followup_attempts().lock() {
        attempts.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gates() -> OpenThreadFollowUpGates {
        OpenThreadFollowUpGates {
            enabled: true,
            quiet: false,
            night: false,
            daily_limit_reached: false,
            cooldown_active: false,
            relationship_level: 3,
            min_relationship_level: 1,
            affinity_ok: true,
        }
    }

    #[test]
    fn follow_up_allows_a_known_person_in_daytime() {
        assert!(gates().allow());
    }

    #[test]
    fn kill_switch_blocks_follow_up() {
        let blocked = OpenThreadFollowUpGates {
            enabled: false,
            ..gates()
        };
        assert!(!blocked.allow());
    }

    #[test]
    fn quiet_commitment_blocks_follow_up() {
        let blocked = OpenThreadFollowUpGates {
            quiet: true,
            ..gates()
        };
        assert!(!blocked.allow());
    }

    #[test]
    fn night_hours_block_follow_up() {
        let blocked = OpenThreadFollowUpGates {
            night: true,
            ..gates()
        };
        assert!(!blocked.allow());
    }

    #[test]
    fn daily_limit_blocks_follow_up() {
        let blocked = OpenThreadFollowUpGates {
            daily_limit_reached: true,
            ..gates()
        };
        assert!(!blocked.allow());
    }

    #[test]
    fn per_target_cooldown_blocks_follow_up() {
        let blocked = OpenThreadFollowUpGates {
            cooldown_active: true,
            ..gates()
        };
        assert!(!blocked.allow());
    }

    #[test]
    fn low_relationship_blocks_follow_up() {
        let blocked = OpenThreadFollowUpGates {
            relationship_level: 0,
            min_relationship_level: 1,
            ..gates()
        };
        assert!(!blocked.allow());
    }

    #[test]
    fn negative_affinity_blocks_follow_up() {
        let blocked = OpenThreadFollowUpGates {
            affinity_ok: false,
            ..gates()
        };
        assert!(!blocked.allow());
    }
}
