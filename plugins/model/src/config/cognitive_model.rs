use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use yunxi_core::ModelMediaLimits;

#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct CognitiveModelConfig {
    intrinsic: IntrinsicConfig,
    fallback: ModelFallbackConfig,
}

/// 图片额度仍用于外部模型。其余字段仅为兼容旧配置保留，不会加载本地权重。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct IntrinsicConfig {
    enabled: bool,
    asset_dir: String,
    max_parallel: usize,
    max_context_tokens: usize,
    max_new_tokens: usize,
    max_images_per_turn: usize,
    max_image_bytes: usize,
    max_image_pixels: u64,
    queue_timeout_ms: u64,
    startup_self_test: bool,
}

/// 保留旧配置的取值和校验。Surf 不会回退到内置模型。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ModelFallbackConfig {
    strong_to_intrinsic: bool,
    max_model_attempts: u8,
}

impl Default for IntrinsicConfig {
    fn default() -> Self {
        let media = ModelMediaLimits::default();
        Self {
            enabled: true,
            asset_dir: "models/yunxi-intrinsic/minimind-3o".to_owned(),
            max_parallel: 1,
            max_context_tokens: 2_048,
            max_new_tokens: 256,
            max_images_per_turn: media.max_images_per_turn,
            max_image_bytes: media.max_bytes,
            max_image_pixels: media.max_pixels,
            queue_timeout_ms: 15_000,
            startup_self_test: true,
        }
    }
}

impl Default for ModelFallbackConfig {
    fn default() -> Self {
        Self {
            strong_to_intrinsic: true,
            max_model_attempts: 2,
        }
    }
}

impl CognitiveModelConfig {
    pub fn validate(&self) -> Result<()> {
        self.intrinsic.validate()?;
        self.fallback.validate()?;
        Ok(())
    }

    #[must_use]
    pub const fn intrinsic(&self) -> &IntrinsicConfig {
        &self.intrinsic
    }
}

impl IntrinsicConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.asset_dir.is_empty()
                && self.asset_dir.len() <= 512
                && !std::path::Path::new(&self.asset_dir).is_absolute()
                && !self
                    .asset_dir
                    .split('/')
                    .any(|part| part == ".." || part.is_empty())
                && !self.asset_dir.contains('\\')
                && !self.asset_dir.chars().any(char::is_control),
            "model.intrinsic.asset_dir 必须是安全相对路径"
        );
        ensure!(
            (1..=8).contains(&self.max_parallel),
            "max_parallel must be within 1..=8"
        );
        ensure!(
            (1..=32_768).contains(&self.max_context_tokens),
            "max_context_tokens must be within 1..=32768"
        );
        ensure!(
            (1..=4_096).contains(&self.max_new_tokens),
            "max_new_tokens must be within 1..=4096"
        );
        ensure!(
            self.queue_timeout_ms > 0,
            "queue_timeout_ms must be greater than zero"
        );
        self.media_limits()
            .validate()
            .map_err(|_| anyhow::anyhow!("invalid media limits"))
    }

    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub fn asset_dir(&self) -> &str {
        &self.asset_dir
    }

    #[must_use]
    pub const fn media_limits(&self) -> ModelMediaLimits {
        ModelMediaLimits {
            max_bytes: self.max_image_bytes,
            max_pixels: self.max_image_pixels,
            max_images_per_turn: self.max_images_per_turn,
        }
    }
}

impl ModelFallbackConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=2).contains(&self.max_model_attempts),
            "model.fallback.max_model_attempts 必须在 1..=2"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CognitiveModelConfig, ModelFallbackConfig, ModelMediaLimits};

    #[test]
    fn archived_model_settings_round_trip_with_live_image_limits() {
        let source = r#"
[model.intrinsic]
enabled = false
max_images_per_turn = 3
max_image_bytes = 7654321
max_image_pixels = 2345678
startup_self_test = false
[model.fallback]
strong_to_intrinsic = false
max_model_attempts = 1
"#;
        let config: crate::config::ModelConfig = kovi::toml::from_str(source).unwrap();
        config.model().validate().unwrap();
        assert_eq!(
            config.model().intrinsic().media_limits(),
            ModelMediaLimits {
                max_images_per_turn: 3,
                max_bytes: 7_654_321,
                max_pixels: 2_345_678,
            }
        );
        let serialized = kovi::toml::to_string(config.model()).unwrap();
        let restored: kovi::toml::Value = kovi::toml::from_str(&serialized).unwrap();
        let original: kovi::toml::Table = kovi::toml::from_str(source).unwrap();
        for (section, entries) in original["model"].as_table().unwrap() {
            for (key, expected) in entries.as_table().unwrap() {
                assert_eq!(&restored[section][key], expected);
            }
        }
        assert!(crate::config::unknown_keys_in_source(source).is_empty());
    }

    #[test]
    fn archived_model_limits_still_reject_invalid_values() {
        for (key, value) in [
            ("max_parallel", 9),
            ("max_context_tokens", 32_769),
            ("max_new_tokens", 4_097),
            ("queue_timeout_ms", 0),
            ("max_images_per_turn", 5),
            ("max_image_pixels", 0),
            ("max_image_bytes", 0),
        ] {
            let source = format!("[intrinsic]\n{key} = {value}");
            let config: CognitiveModelConfig = kovi::toml::from_str(&source).unwrap();
            assert!(config.validate().is_err(), "{source}");
        }
    }

    #[test]
    fn legacy_fallback_defaults_remain_valid() {
        let config = ModelFallbackConfig::default();
        assert!(config.strong_to_intrinsic);
        assert!(config.validate().is_ok());
    }
}
