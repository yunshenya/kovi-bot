//! Lasting feelings toward a person or a group's atmosphere.
//!
//! Kill switch: `enabled = false` stops extraction apply **and** the speak /
//! proactive multipliers. Parsing still fail-softs if a leftover model field
//! arrives. Feelings never override quiet commitment, night hours, daily
//! limits, or cooldowns.

use serde::{Deserialize, Serialize};
use yunxi_core::FeelingScaleParams;

/// Conservative defaults: days-scale half-life, small multipliers, a floor.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct FeelingConfig {
    /// Master kill switch for extraction apply and gate multipliers.
    enabled: bool,
    /// Intensity half-life in seconds. Default 3 days.
    half_life_secs: u64,
    /// Model confidence below this is ignored.
    min_confidence: f32,
    /// Drop a feeling from queries once decayed intensity is below this.
    intensity_floor: f32,
    /// Speak / interjection multiplier floor.
    speak_min_scale: f32,
    /// Speak / interjection multiplier ceiling.
    speak_max_scale: f32,
    /// Proactive eligibility multiplier floor.
    proactive_min_scale: f32,
    /// Proactive eligibility multiplier ceiling.
    proactive_max_scale: f32,
    warmth_speak_gain: f32,
    hurt_speak_penalty: f32,
    annoyance_speak_penalty: f32,
    awkwardness_speak_penalty: f32,
    warmth_proactive_gain: f32,
    hurt_proactive_penalty: f32,
    missing_proactive_gain: f32,
}

impl Default for FeelingConfig {
    fn default() -> Self {
        let core = FeelingScaleParams::default();
        Self {
            enabled: true,
            half_life_secs: core.half_life_secs as u64,
            min_confidence: 0.6,
            intensity_floor: core.intensity_floor,
            speak_min_scale: core.speak_min_scale,
            speak_max_scale: core.speak_max_scale,
            proactive_min_scale: core.proactive_min_scale,
            proactive_max_scale: core.proactive_max_scale,
            warmth_speak_gain: core.warmth_speak_gain,
            hurt_speak_penalty: core.hurt_speak_penalty,
            annoyance_speak_penalty: core.annoyance_speak_penalty,
            awkwardness_speak_penalty: core.awkwardness_speak_penalty,
            warmth_proactive_gain: core.warmth_proactive_gain,
            hurt_proactive_penalty: core.hurt_proactive_penalty,
            missing_proactive_gain: core.missing_proactive_gain,
        }
    }
}

impl FeelingConfig {
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub fn min_confidence(&self) -> f32 {
        self.min_confidence
    }

    #[must_use]
    pub fn scale_params(&self) -> FeelingScaleParams {
        if !self.enabled {
            return FeelingScaleParams::disabled();
        }
        FeelingScaleParams {
            enabled: true,
            half_life_secs: self.half_life_secs as f64,
            intensity_floor: self.intensity_floor,
            speak_min_scale: self.speak_min_scale,
            speak_max_scale: self.speak_max_scale,
            proactive_min_scale: self.proactive_min_scale,
            proactive_max_scale: self.proactive_max_scale,
            warmth_speak_gain: self.warmth_speak_gain,
            hurt_speak_penalty: self.hurt_speak_penalty,
            annoyance_speak_penalty: self.annoyance_speak_penalty,
            awkwardness_speak_penalty: self.awkwardness_speak_penalty,
            warmth_proactive_gain: self.warmth_proactive_gain,
            hurt_proactive_penalty: self.hurt_proactive_penalty,
            missing_proactive_gain: self.missing_proactive_gain,
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.half_life_secs == 0 {
            return Err(anyhow::anyhow!("feeling.half_life_secs 必须大于 0"));
        }
        if !self.min_confidence.is_finite() || !(0.0..=1.0).contains(&self.min_confidence) {
            return Err(anyhow::anyhow!("feeling.min_confidence 必须在 0 到 1 之间"));
        }
        if !self.intensity_floor.is_finite() || !(0.0..=1.0).contains(&self.intensity_floor) {
            return Err(anyhow::anyhow!(
                "feeling.intensity_floor 必须在 0 到 1 之间"
            ));
        }
        for (name, value) in [
            ("speak_min_scale", self.speak_min_scale),
            ("speak_max_scale", self.speak_max_scale),
            ("proactive_min_scale", self.proactive_min_scale),
            ("proactive_max_scale", self.proactive_max_scale),
        ] {
            if !value.is_finite() || !(0.0..=2.0).contains(&value) {
                return Err(anyhow::anyhow!("feeling.{name} 必须是 0 到 2 之间的有限值"));
            }
        }
        if self.speak_min_scale > self.speak_max_scale {
            return Err(anyhow::anyhow!(
                "feeling.speak_min_scale 必须不大于 speak_max_scale"
            ));
        }
        if self.proactive_min_scale > self.proactive_max_scale {
            return Err(anyhow::anyhow!(
                "feeling.proactive_min_scale 必须不大于 proactive_max_scale"
            ));
        }
        for (name, value) in [
            ("warmth_speak_gain", self.warmth_speak_gain),
            ("hurt_speak_penalty", self.hurt_speak_penalty),
            ("annoyance_speak_penalty", self.annoyance_speak_penalty),
            ("awkwardness_speak_penalty", self.awkwardness_speak_penalty),
            ("warmth_proactive_gain", self.warmth_proactive_gain),
            ("hurt_proactive_penalty", self.hurt_proactive_penalty),
            ("missing_proactive_gain", self.missing_proactive_gain),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(anyhow::anyhow!("feeling.{name} 必须在 0 到 1 之间"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::FeelingConfig;

    #[test]
    fn defaults_are_conservative_and_valid() {
        let config = FeelingConfig::default();
        assert!(config.enabled());
        assert!(config.validate().is_ok());
        let params = config.scale_params();
        assert!(params.speak_max_scale <= 1.15);
        assert!(params.speak_min_scale >= 0.7);
        assert!(params.half_life_secs >= 2.0 * 24.0 * 3600.0);
    }

    #[test]
    fn kill_switch_disables_the_scale_params() {
        let config = FeelingConfig {
            enabled: false,
            ..FeelingConfig::default()
        };
        assert!(!config.scale_params().enabled);
    }

    #[test]
    fn zero_half_life_is_rejected() {
        let broken = FeelingConfig {
            half_life_secs: 0,
            ..FeelingConfig::default()
        };
        assert!(broken.validate().is_err());
    }
}
