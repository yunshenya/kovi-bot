//! Dated shared experiences on the behavioral ledger (`kind=episode`).
//!
//! Kill switch: `enabled = false` stops consolidation, hydration, and the
//! optional anniversary callback. Parsing still fail-softs if a leftover
//! model field arrives. Episodes never override quiet commitment, night
//! hours, daily limits, or cooldowns.

use serde::{Deserialize, Serialize};
use yunxi_core::{
    EPISODE_PROTECTED_SALIENCE, EpisodeScaleParams, MAX_EPISODES_PER_TARGET, MAX_PLANNER_EPISODES,
};

/// Conservative defaults: consolidate at an idle gap, hydrate a few lines.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct EpisodeConfig {
    /// Master kill switch for consolidation, hydration, and callbacks.
    enabled: bool,
    /// Model confidence below this is ignored.
    min_confidence: f32,
    /// Cap of active episodes kept per person or group.
    max_per_person: u32,
    /// Cap of active episodes kept in the process-local index.
    max_total: u32,
    /// How many episode lines a planner turn may see.
    hydrate_limit: u32,
    /// Salience half-life in seconds. Default 90 days.
    half_life_secs: u64,
    /// Drop an episode from queries once decayed salience is below this.
    salience_floor: f32,
    /// Salience at or above this value does not decay and resists eviction.
    protected_salience: f32,
    /// Idle gap after the last turn before a burst is consolidated (seconds).
    idle_gap_secs: u64,
    /// Skip consolidation when the burst is shorter than this.
    min_burst_turns: u32,
    /// Consolidate immediately once a burst reaches this many turns.
    max_burst_turns: u32,
    /// Optional anniversary / callback. Default off.
    callback_enabled: bool,
    /// Ignore a model callback unless the episode is at least this salient.
    callback_min_salience: f32,
    /// Skip unsolicited callback when relationship_level is below this (0..=10).
    callback_min_relationship_level: u8,
}

impl Default for EpisodeConfig {
    fn default() -> Self {
        let core = EpisodeScaleParams::default();
        Self {
            enabled: true,
            min_confidence: 0.7,
            max_per_person: MAX_EPISODES_PER_TARGET as u32,
            max_total: 48,
            hydrate_limit: MAX_PLANNER_EPISODES as u32,
            half_life_secs: core.half_life_secs as u64,
            salience_floor: core.salience_floor,
            protected_salience: EPISODE_PROTECTED_SALIENCE,
            idle_gap_secs: 10 * 60,
            min_burst_turns: 2,
            max_burst_turns: 24,
            callback_enabled: false,
            callback_min_salience: 0.8,
            callback_min_relationship_level: 3,
        }
    }
}

impl EpisodeConfig {
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub fn min_confidence(&self) -> f32 {
        self.min_confidence
    }

    #[must_use]
    pub fn max_per_person(&self) -> u32 {
        self.max_per_person
    }

    #[must_use]
    pub fn max_total(&self) -> u32 {
        self.max_total
    }

    #[must_use]
    pub fn hydrate_limit(&self) -> u32 {
        self.hydrate_limit
    }

    #[must_use]
    pub fn idle_gap_secs(&self) -> u64 {
        self.idle_gap_secs
    }

    #[must_use]
    pub fn min_burst_turns(&self) -> u32 {
        self.min_burst_turns
    }

    #[must_use]
    pub fn max_burst_turns(&self) -> u32 {
        self.max_burst_turns
    }

    #[must_use]
    pub fn callback_enabled(&self) -> bool {
        self.callback_enabled
    }

    #[must_use]
    pub fn callback_min_salience(&self) -> f32 {
        self.callback_min_salience
    }

    #[must_use]
    pub fn callback_min_relationship_level(&self) -> u8 {
        self.callback_min_relationship_level
    }

    #[must_use]
    pub fn scale_params(&self) -> EpisodeScaleParams {
        if !self.enabled {
            return EpisodeScaleParams::disabled();
        }
        EpisodeScaleParams {
            enabled: true,
            half_life_secs: self.half_life_secs as f64,
            salience_floor: self.salience_floor,
            protected_salience: self.protected_salience,
            salience_weight: 0.60,
            recency_weight: 0.25,
            link_weight: 0.15,
            hydrate_limit: self.hydrate_limit as usize,
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.min_confidence.is_finite() || !(0.0..=1.0).contains(&self.min_confidence) {
            return Err(anyhow::anyhow!("episode.min_confidence 必须在 0 到 1 之间"));
        }
        if self.max_per_person == 0 {
            return Err(anyhow::anyhow!("episode.max_per_person 必须大于 0"));
        }
        if self.max_total < self.max_per_person {
            return Err(anyhow::anyhow!(
                "episode.max_total 必须不小于 max_per_person"
            ));
        }
        if self.hydrate_limit == 0 || self.hydrate_limit > MAX_PLANNER_EPISODES as u32 {
            return Err(anyhow::anyhow!(
                "episode.hydrate_limit 必须在 1 到 {MAX_PLANNER_EPISODES} 之间"
            ));
        }
        if self.half_life_secs == 0 {
            return Err(anyhow::anyhow!("episode.half_life_secs 必须大于 0"));
        }
        if !self.salience_floor.is_finite() || !(0.0..=1.0).contains(&self.salience_floor) {
            return Err(anyhow::anyhow!("episode.salience_floor 必须在 0 到 1 之间"));
        }
        if !self.protected_salience.is_finite() || !(0.0..=1.0).contains(&self.protected_salience) {
            return Err(anyhow::anyhow!(
                "episode.protected_salience 必须在 0 到 1 之间"
            ));
        }
        if self.idle_gap_secs == 0 {
            return Err(anyhow::anyhow!("episode.idle_gap_secs 必须大于 0"));
        }
        if self.min_burst_turns == 0 {
            return Err(anyhow::anyhow!("episode.min_burst_turns 必须大于 0"));
        }
        if self.max_burst_turns < self.min_burst_turns {
            return Err(anyhow::anyhow!(
                "episode.max_burst_turns 必须不小于 min_burst_turns"
            ));
        }
        if !self.callback_min_salience.is_finite()
            || !(0.0..=1.0).contains(&self.callback_min_salience)
        {
            return Err(anyhow::anyhow!(
                "episode.callback_min_salience 必须在 0 到 1 之间"
            ));
        }
        if self.callback_min_relationship_level > 10 {
            return Err(anyhow::anyhow!(
                "episode.callback_min_relationship_level 必须在 0 到 10 之间"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::EpisodeConfig;

    #[test]
    fn defaults_are_conservative_and_valid() {
        let config = EpisodeConfig::default();
        assert!(config.enabled());
        assert!(!config.callback_enabled());
        assert!(config.validate().is_ok());
        assert_eq!(config.idle_gap_secs(), 600);
        assert_eq!(config.min_burst_turns(), 2);
        assert_eq!(config.callback_min_relationship_level(), 3);
        let params = config.scale_params();
        assert!(params.half_life_secs >= 80.0 * 24.0 * 3600.0);
        assert!((params.protected_salience - 0.7).abs() < f32::EPSILON);
    }

    #[test]
    fn kill_switch_disables_the_scale_params() {
        let config = EpisodeConfig {
            enabled: false,
            ..EpisodeConfig::default()
        };
        assert!(!config.scale_params().enabled);
    }

    #[test]
    fn zero_idle_gap_is_rejected() {
        let broken = EpisodeConfig {
            idle_gap_secs: 0,
            ..EpisodeConfig::default()
        };
        assert!(broken.validate().is_err());
    }
}
