//! Platform-neutral model capability and Intrinsic runtime boundaries.

mod backend;
mod capability;
mod fallback;
mod health;
pub mod intrinsic;
mod manifest;
mod media;
mod tier;
mod turn_gate;

use serde::{Deserialize, Serialize};

pub use backend::{
    ModelBackend, ModelBackendError, ModelBackendFuture, ModelExecution, ModelResponse,
    ModelResponseFuture,
};
pub use capability::{IntrinsicCapability, IntrinsicCapabilitySet, ModelCapability};
pub use fallback::{
    CognitiveModelStack, CognitiveStackMetrics, CognitiveStackMetricsSnapshot, ModelFallbackPolicy,
    ModelSelection,
};
pub use health::ModelHealth;
pub use intrinsic::{
    BoundedInferenceCache, BuiltinIntrinsicEngine, COMPLETION_COMPLETE_LABEL,
    COMPLETION_INCOMPLETE_LABEL, DeterministicIntrinsicEngine, InputCompletion,
    IntrinsicAssetLoadReport, IntrinsicAssetLoader, IntrinsicAssetRuntime, IntrinsicCancelOnDrop,
    IntrinsicGenerationControl, IntrinsicInferenceEngine, IntrinsicInferenceError,
    IntrinsicInferenceFuture, IntrinsicInferenceOutput, IntrinsicModelBackend,
    IntrinsicModelRuntime, IntrinsicRuntimeConfig, IntrinsicRuntimeError, IntrinsicRuntimeMetrics,
    IntrinsicRuntimeMetricsSnapshot, IntrinsicTokenCallback, IntrinsicTurnContext, MiniMindEngine,
    TextInferenceRequest, UnavailableIntrinsicEngine, VisionInferenceRequest, completion_prompt,
    estimate_tokens, lexical_completion, neutralize_chatml_markers, truncate_to_tokens,
};
pub use manifest::{
    INTRINSIC_MANIFEST_VERSION, IntrinsicAsset, IntrinsicAssetRole, IntrinsicModelManifest,
    MAX_INTRINSIC_ASSETS, ManifestError,
};
pub use media::{
    DEFAULT_MAX_IMAGE_BYTES, DEFAULT_MAX_IMAGE_PIXELS, DEFAULT_MAX_IMAGES_PER_TURN,
    ModelMediaError, ModelMediaFuture, ModelMediaLimits, ModelMediaResolver, ResolvedImage,
    validate_resolved_image,
};
pub use tier::CognitiveTier;
pub use turn_gate::{
    CompletionOutput, RecentTurn, RecentTurnRole, ResponseOutput, TURN_GATE_CONTEXT_FEATURES,
    TURN_GATE_FEATURE_VERSION, TURN_GATE_HASH_BUCKETS, TURN_GATE_MANIFEST_VERSION,
    TURN_GATE_MAX_CURRENT_BYTES, TURN_GATE_MAX_CURRENT_CHARS, TURN_GATE_MAX_FRAGMENT_CHARS,
    TURN_GATE_MAX_PENDING_FRAGMENTS, TURN_GATE_MAX_QUESTION_CHARS, TURN_GATE_MAX_RECENT_TURNS,
    TURN_GATE_MAX_TEXT_FEATURE_COUNT, TURN_GATE_MAX_TEXT_FEATURES, TURN_GATE_NGRAM_MAX,
    TURN_GATE_NGRAM_MIN, TURN_GATE_WEIGHT_ABS_MAX, TextFeature, TurnCompletion, TurnGateEngine,
    TurnGateFeatures, TurnGateInput, TurnGateLoadError, TurnGateManifest, TurnGateManifestAsset,
    TurnGateManifestError, TurnGateMetrics, TurnGateMetricsSnapshot, TurnGateOutput,
    TurnGateThresholds, TurnPolicyOverride, TurnResponseDecision, TurnScope, context_feature_index,
    extract_features, fnv1a_32, normalize_text, serialize_weights,
};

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
            // old caller does not provide an Executive snapshot. A stack with
            // no strong backend automatically selects Intrinsic instead.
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
    use crate::executive::plan::{PlannerInput, PlannerOutput};
    use crate::perception::event::{EventPriority, EventScope, WorldEvent, WorldEventKind};
    use chrono::Utc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn input() -> PlannerInput {
        PlannerInput::new(
            WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::High,
                WorldEventKind::IdleTick,
            ),
            crate::PlannerStateSnapshot::empty(),
        )
    }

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
    fn intrinsic_capability_rejects_audio() {
        assert!(IntrinsicCapabilitySet::default().validate().is_ok());
        assert!(
            IntrinsicCapabilitySet {
                text: true,
                vision: true,
                audio: true,
            }
            .validate()
            .is_err()
        );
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

    #[tokio::test]
    async fn builtin_intrinsic_runtime_serves_bounded_text_without_network() {
        let runtime = IntrinsicModelRuntime::builtin(IntrinsicRuntimeConfig::default())
            .expect("builtin runtime should be constructible");
        assert_eq!(runtime.health(), ModelHealth::Degraded);
        assert_eq!(runtime.startup_health().await, ModelHealth::Degraded);
        let output = runtime
            .infer_text(TextInferenceRequest {
                prompt: "你好？".to_owned(),
                max_context_tokens: 128,
                max_new_tokens: 64,
            })
            .await
            .expect("builtin runtime should answer");
        assert!(!output.text.is_empty());
    }

    #[tokio::test]
    async fn disabled_intrinsic_runtime_fails_closed() {
        let runtime = IntrinsicModelRuntime::builtin(IntrinsicRuntimeConfig {
            enabled: false,
            ..IntrinsicRuntimeConfig::default()
        })
        .expect("disabled runtime config should still construct");
        assert_eq!(runtime.health(), ModelHealth::Unavailable);
        assert!(matches!(
            runtime
                .infer_text(TextInferenceRequest {
                    prompt: "hello".to_owned(),
                    max_context_tokens: 32,
                    max_new_tokens: 16,
                })
                .await,
            Err(IntrinsicInferenceError::Unavailable)
        ));
    }

    struct CountingBackend {
        calls: AtomicUsize,
        result: Result<PlannerOutput, ModelBackendError>,
    }

    impl CountingBackend {
        fn success() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                result: Ok(PlannerOutput::silent()),
            }
        }

        fn retryable_failure() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                result: Err(ModelBackendError::Unavailable),
            }
        }
    }

    impl ModelBackend for CountingBackend {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let result = self.result.clone();
            Box::pin(async move { result })
        }
    }

    /// 复合后端必须报告**真的答了**的那一档，而不是它打算走的那一档。
    #[tokio::test]
    async fn the_stack_reports_who_actually_answered() {
        let strong = Arc::new(CountingBackend::success());
        let intrinsic = Arc::new(CountingBackend::success());
        let stack = CognitiveModelStack::new(
            Arc::clone(&intrinsic) as Arc<dyn ModelBackend>,
            Some(Arc::clone(&strong) as Arc<dyn ModelBackend>),
            ModelFallbackPolicy::default(),
        )
        .expect("fallback policy should validate");
        let mut strong_input = input();
        strong_input.executive.cognitive_capability.preferred_tier = CognitiveTier::Standard;
        let response = stack
            .complete_with_selection(&strong_input)
            .await
            .expect("strong success should pass");
        assert_eq!(response.execution, ModelExecution::Strong);

        let strong_failure = Arc::new(CountingBackend::retryable_failure());
        let intrinsic_fallback = Arc::new(CountingBackend::success());
        let fallback_stack = CognitiveModelStack::new(
            Arc::clone(&intrinsic_fallback) as Arc<dyn ModelBackend>,
            Some(Arc::clone(&strong_failure) as Arc<dyn ModelBackend>),
            ModelFallbackPolicy::default(),
        )
        .expect("fallback policy should validate");
        let response = fallback_stack
            .complete_with_selection(&strong_input)
            .await
            .expect("retryable strong failure should use intrinsic once");
        assert_eq!(response.execution.tier(), Some(CognitiveTier::Intrinsic));
        assert!(
            response.execution.fallback_used(),
            "强档先失败过，来源必须标出这是降级来的"
        );
        assert_eq!(response.execution.intrinsic_version(), None);

        // 子后端说不出自己的版本时，退回能力快照里**已安装**的那一份。
        let installed = IntrinsicModelVersion::new("mini", "v1", "installed-hash")
            .expect("version should validate");
        let mut versioned = strong_input.clone();
        versioned.executive.cognitive_capability.intrinsic_version = Some(installed.clone());
        let response = fallback_stack
            .complete_with_selection(&versioned)
            .await
            .expect("retryable strong failure should use intrinsic once");
        assert_eq!(response.execution.intrinsic_version(), Some(&installed));
    }

    #[tokio::test]
    async fn strong_success_does_not_call_intrinsic_and_retry_falls_back_once() {
        let strong = Arc::new(CountingBackend::success());
        let intrinsic = Arc::new(CountingBackend::success());
        let stack = CognitiveModelStack::new(
            Arc::clone(&intrinsic) as Arc<dyn ModelBackend>,
            Some(Arc::clone(&strong) as Arc<dyn ModelBackend>),
            ModelFallbackPolicy::default(),
        )
        .expect("fallback policy should validate");
        let mut strong_input = input();
        strong_input.executive.cognitive_capability.preferred_tier = CognitiveTier::Standard;
        // A version-zero input has no capability snapshot; the legacy stack
        // treats the injected Intrinsic backend itself as the availability
        // signal for fallback.
        stack
            .complete_with_selection(&strong_input)
            .await
            .expect("strong success should pass");
        assert_eq!(strong.calls.load(Ordering::Relaxed), 1);
        assert_eq!(intrinsic.calls.load(Ordering::Relaxed), 0);

        let strong_failure = Arc::new(CountingBackend::retryable_failure());
        let intrinsic_fallback = Arc::new(CountingBackend::success());
        let fallback_stack = CognitiveModelStack::new(
            Arc::clone(&intrinsic_fallback) as Arc<dyn ModelBackend>,
            Some(Arc::clone(&strong_failure) as Arc<dyn ModelBackend>),
            ModelFallbackPolicy::default(),
        )
        .expect("fallback policy should validate");
        fallback_stack
            .complete_with_selection(&strong_input)
            .await
            .expect("retryable strong failure should use intrinsic once");
        assert_eq!(strong_failure.calls.load(Ordering::Relaxed), 1);
        assert_eq!(intrinsic_fallback.calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_stale_strong_bit_degrades_to_intrinsic_instead_of_failing() {
        // `select` 会把 `strong_available` 按"强档是否真的装了"掩掉，而 Intrinsic
        // 那条复检此前用的是**原始**能力快照。于是一份还写着 strong_available 的
        // 旧快照会让复检判出 Strong ≠ Intrinsic，直接返回 Unavailable——Intrinsic
        // 永远不被调用，每次 complete 都失败（与那句注释承诺的降级正好相反）。
        let intrinsic = Arc::new(CountingBackend::success());
        let stack = CognitiveModelStack::new(
            Arc::clone(&intrinsic) as Arc<dyn ModelBackend>,
            None,
            ModelFallbackPolicy::default(),
        )
        .expect("fallback policy should validate");
        let mut stale = input();
        stale.executive.version = 7;
        stale.executive.cognitive_capability.preferred_tier = CognitiveTier::Standard;
        stale.executive.cognitive_capability.strong_available = true;
        // Intrinsic 自己得先"能服务"，否则选择器按设计退到 Reflex 而不是 Intrinsic。
        stale.executive.cognitive_capability.intrinsic_health = ModelHealth::Healthy;
        stale.executive.cognitive_capability.text_available = true;
        stack
            .complete_with_selection(&stale)
            .await
            .expect("过期的强档位应当降级到 Intrinsic，而不是直接失败");
        assert_eq!(intrinsic.calls.load(Ordering::Relaxed), 1);
    }

    fn asset(role: IntrinsicAssetRole, path: &str) -> IntrinsicAsset {
        IntrinsicAsset {
            path: path.to_owned(),
            sha256: "0".repeat(64),
            size_bytes: None,
            role,
        }
    }

    /// 引擎会按角色真的去读的这几个文件，必须在清单里。
    #[test]
    fn manifest_requires_one_asset_per_role_the_engine_loads() {
        let mut manifest = IntrinsicModelManifest {
            manifest_version: INTRINSIC_MANIFEST_VERSION,
            model_id: "mini".to_owned(),
            model_version: "v1".to_owned(),
            architecture: "minimind".to_owned(),
            upstream_repository: "upstream".to_owned(),
            upstream_revision: "rev".to_owned(),
            supports_text: true,
            supports_vision: true,
            supports_audio: false,
            context_limit: 2_048,
            image_size: 256,
            assets: vec![
                asset(IntrinsicAssetRole::Weights, "pytorch_model.bin"),
                asset(IntrinsicAssetRole::Config, "config.json"),
                asset(IntrinsicAssetRole::Tokenizer, "tokenizer.json"),
                asset(
                    IntrinsicAssetRole::VisionWeights,
                    "vision/model.safetensors",
                ),
                asset(IntrinsicAssetRole::VisionConfig, "vision/config.json"),
            ],
            adapter_version: None,
            supports_decision_channel: false,
        };
        assert!(manifest.validate().is_ok());
        assert_eq!(
            manifest.asset_path_for_role(IntrinsicAssetRole::Weights),
            Some("pytorch_model.bin")
        );

        // **空清单必须被拒**：以前 `assets = []` 能过验证，而引擎照样按固定
        // 文件名把权重、配置、分词器读进来——"已校验"于是不覆盖真正执行的资产。
        let required = std::mem::take(&mut manifest.assets);
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::MissingRequiredAsset { role: "weights" })
        ));

        // 少一个必需角色同样被拒。
        manifest.assets = required
            .iter()
            .filter(|item| item.role != IntrinsicAssetRole::Tokenizer)
            .cloned()
            .collect();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::MissingRequiredAsset { role: "tokenizer" })
        ));

        // 同一角色两条：说不清该加载哪一个，也拒。
        manifest.assets = required.clone();
        manifest
            .assets
            .push(asset(IntrinsicAssetRole::Weights, "other-weights.bin"));
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::DuplicateAssetRole {
                role: "weights",
                count: 2
            })
        ));

        // 不声明视觉能力就不要求视觉资产。
        manifest.assets = vec![
            asset(IntrinsicAssetRole::Weights, "pytorch_model.bin"),
            asset(IntrinsicAssetRole::Config, "config.json"),
            asset(IntrinsicAssetRole::Tokenizer, "tokenizer.json"),
        ];
        manifest.supports_vision = false;
        assert!(manifest.validate().is_ok());
    }

    /// 没有角色的资产（旧清单）读得出来，但满足不了必需角色。
    #[test]
    fn a_legacy_manifest_without_roles_cannot_satisfy_the_required_set() {
        let raw = format!(
            "manifest_version = {INTRINSIC_MANIFEST_VERSION}\n\
             model_id = \"mini\"\n\
             model_version = \"v1\"\n\
             architecture = \"minimind\"\n\
             upstream_repository = \"upstream\"\n\
             upstream_revision = \"rev\"\n\
             supports_text = true\n\
             supports_vision = false\n\
             supports_audio = false\n\
             context_limit = 2048\n\
             image_size = 256\n\
             [[assets]]\n\
             path = \"pytorch_model.bin\"\n\
             sha256 = \"{}\"\n",
            "0".repeat(64)
        );
        assert!(matches!(
            IntrinsicModelManifest::from_toml_str(&raw),
            Err(ManifestError::MissingRequiredAsset { .. })
        ));
    }

    /// 随包发布的 manifest 必须声明加载器真正会读的每一个角色。
    ///
    /// 这条把"清单说了什么"和"加载器读什么"钉在一起：谁少写一个 role，
    /// CI 就红，而不是等到线上 bundle 加载失败或悄悄退回兜底引擎。
    #[test]
    fn the_shipped_manifests_declare_every_role_the_loader_reads() {
        for relative in [
            "../../model-assets/yunxi-intrinsic/minimind-3o-full/manifest.toml",
            "../../model-assets/yunxi-intrinsic/minimind-3o-text/manifest.toml",
        ] {
            let raw = std::fs::read_to_string(relative)
                .unwrap_or_else(|error| panic!("read {relative}: {error}"));
            let manifest = IntrinsicModelManifest::from_toml_str(&raw)
                .unwrap_or_else(|error| panic!("parse {relative}: {error}"));
            for role in manifest.required_asset_roles() {
                assert!(
                    manifest.asset_path_for_role(role).is_some(),
                    "{relative} 缺少 `{}` 角色",
                    role.as_str()
                );
            }
        }
    }

    #[test]
    fn manifest_rejects_audio_and_unsafe_asset_paths() {
        let mut manifest = IntrinsicModelManifest {
            manifest_version: INTRINSIC_MANIFEST_VERSION,
            model_id: "mini".to_owned(),
            model_version: "v1".to_owned(),
            architecture: "minimind".to_owned(),
            upstream_repository: "upstream".to_owned(),
            upstream_revision: "rev".to_owned(),
            supports_text: true,
            supports_vision: true,
            supports_audio: false,
            context_limit: 2_048,
            image_size: 256,
            assets: vec![
                asset(IntrinsicAssetRole::Weights, "pytorch_model.bin"),
                asset(IntrinsicAssetRole::Config, "config.json"),
                asset(IntrinsicAssetRole::Tokenizer, "tokenizer.json"),
                asset(
                    IntrinsicAssetRole::VisionWeights,
                    "vision/model.safetensors",
                ),
                asset(IntrinsicAssetRole::VisionConfig, "vision/config.json"),
            ],
            adapter_version: None,
            supports_decision_channel: false,
        };
        assert!(manifest.validate().is_ok());
        manifest.supports_audio = true;
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::AudioNotSupported)
        ));
        assert!(matches!(
            IntrinsicAsset {
                path: "../weights.bin".to_owned(),
                sha256: "0".repeat(64),
                size_bytes: None,
                role: IntrinsicAssetRole::Weights,
            }
            .validate(),
            Err(ManifestError::InvalidAssetPath { .. })
        ));
    }

    #[test]
    fn media_validation_enforces_pixel_and_audio_boundaries() {
        let image = ResolvedImage {
            bytes: Arc::<[u8]>::from(vec![1, 2, 3]),
            media_type: Some("image/png".to_owned()),
            width: 2,
            height: 2,
        };
        assert!(image.validate(10, 4).is_ok());
        assert!(matches!(
            image.validate(10, 3),
            Err(ModelMediaError::TooManyPixels { .. })
        ));
    }
}
