//! Platform-neutral model ports, capability snapshots, and configuration contracts.

mod backend;
mod fallback;
mod health;
pub mod intrinsic;
mod media;
mod tier;

use serde::{Deserialize, Serialize};

pub use backend::{
    ModelBackend, ModelBackendError, ModelBackendFuture, ModelExecution, ModelResponse,
    ModelResponseFuture,
};
pub use fallback::ModelFallbackPolicy;
pub use health::ModelHealth;
pub use intrinsic::IntrinsicRuntimeConfig;
pub use media::{
    DEFAULT_MAX_IMAGE_BYTES, DEFAULT_MAX_IMAGE_PIXELS, DEFAULT_MAX_IMAGES_PER_TURN,
    ModelMediaError, ModelMediaLimits,
};
pub use tier::CognitiveTier;

/// Version identity is independent of a Rust process or a host provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntrinsicModelVersion {
    pub model_id: String,
    pub base_version: String,
    pub adapter_version: Option<String>,
    pub manifest_hash: String,
}

impl IntrinsicModelVersion {
    pub fn new(
        model_id: impl Into<String>,
        base_version: impl Into<String>,
        manifest_hash: impl Into<String>,
    ) -> Result<Self, &'static str> {
        let version = Self {
            model_id: model_id.into(),
            base_version: base_version.into(),
            adapter_version: None,
            manifest_hash: manifest_hash.into(),
        };
        version.validate()?;
        Ok(version)
    }

    #[must_use]
    pub fn with_adapter(mut self, adapter_version: Option<String>) -> Self {
        self.adapter_version = adapter_version;
        self
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        for value in [&self.model_id, &self.base_version, &self.manifest_hash] {
            if value.trim().is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
                return Err("Intrinsic model version contains invalid text");
            }
        }
        if let Some(adapter) = &self.adapter_version
            && (adapter.trim().is_empty()
                || adapter.len() > 512
                || adapter.chars().any(char::is_control))
        {
            return Err("Intrinsic adapter version contains invalid text");
        }
        Ok(())
    }
}

/// What the Executive tells a planner about available capability, without
/// leaking secrets, URLs, device handles, or raw model pointers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitiveCapabilitySnapshot {
    pub current_tier: CognitiveTier,
    pub preferred_tier: CognitiveTier,
    pub intrinsic_health: ModelHealth,
    pub strong_available: bool,
    pub text_available: bool,
    pub vision_available: bool,
    pub intrinsic_version: Option<IntrinsicModelVersion>,
}

impl Default for CognitiveCapabilitySnapshot {
    fn default() -> Self {
        Self {
            // Standard preserves the existing Planner/host behavior when an
            // old caller does not provide an Executive snapshot.
            current_tier: CognitiveTier::Standard,
            preferred_tier: CognitiveTier::Standard,
            intrinsic_health: ModelHealth::Unavailable,
            strong_available: false,
            text_available: false,
            vision_available: false,
            intrinsic_version: None,
        }
    }
}

impl CognitiveCapabilitySnapshot {
    #[must_use]
    pub fn intrinsic(
        health: ModelHealth,
        version: Option<IntrinsicModelVersion>,
        vision_available: bool,
    ) -> Self {
        let available = health.can_serve();
        Self {
            current_tier: if available {
                CognitiveTier::Intrinsic
            } else {
                CognitiveTier::Reflex
            },
            preferred_tier: CognitiveTier::Intrinsic,
            intrinsic_health: health,
            strong_available: false,
            text_available: available,
            vision_available: available && vision_available,
            intrinsic_version: version,
        }
    }

    #[must_use]
    pub fn reflex() -> Self {
        Self {
            current_tier: CognitiveTier::Reflex,
            preferred_tier: CognitiveTier::Reflex,
            ..Self::default()
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.intrinsic_health == ModelHealth::Unavailable
            && (self.text_available || self.vision_available)
        {
            return Err("unavailable Intrinsic cannot advertise media capability");
        }
        if self.vision_available && !self.text_available {
            return Err("vision capability requires text capability");
        }
        if let Some(version) = &self.intrinsic_version {
            version.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cognitive_tiers_have_a_single_monotonic_order_and_fallback() {
        assert!(CognitiveTier::Enhanced > CognitiveTier::Standard);
        assert!(CognitiveTier::Standard > CognitiveTier::Intrinsic);
        assert_eq!(
            CognitiveTier::Enhanced.fallback(),
            Some(CognitiveTier::Standard)
        );
        assert_eq!(CognitiveTier::Reflex.fallback(), None);
    }

    #[test]
    fn version_round_trip_keeps_adapter_slot() {
        let version = IntrinsicModelVersion::new("mini", "v1", "hash")
            .expect("version should validate")
            .with_adapter(Some("adapter-2".to_owned()));
        let encoded = serde_json::to_string(&version).expect("version should serialize");
        let decoded: IntrinsicModelVersion =
            serde_json::from_str(&encoded).expect("version should deserialize");
        assert_eq!(decoded, version);
    }
}
