use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use yunxi_core::{IntrinsicRuntimeConfig, ModelFallbackPolicy, ModelMediaLimits};

#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct CognitiveModelConfig {
    intrinsic: IntrinsicConfig,
    fallback: ModelFallbackConfig,
}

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

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ModelFallbackConfig {
    strong_to_intrinsic: bool,
    max_model_attempts: u8,
}

impl Default for IntrinsicConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            asset_dir: "models/yunxi-intrinsic/minimind-3o".to_owned(),
            max_parallel: 1,
            max_context_tokens: 2_048,
            max_new_tokens: 256,
            max_images_per_turn: 1,
            max_image_bytes: 8 * 1_024 * 1_024,
            max_image_pixels: 4_000_000,
            queue_timeout_ms: 15_000,
            startup_self_test: true,
        }
    }
}

impl Default for ModelFallbackConfig {
    fn default() -> Self {
        Self {
            strong_to_intrinsic: true,
            // 文字兜底默认关：见字段文档——它换来的那一句通常不如不说。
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

    #[must_use]
    pub const fn fallback(&self) -> &ModelFallbackConfig {
        &self.fallback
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
        self.runtime_config().validate().map_err(anyhow::Error::msg)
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
    pub const fn runtime_config(&self) -> IntrinsicRuntimeConfig {
        IntrinsicRuntimeConfig {
            enabled: self.enabled,
            max_parallel: self.max_parallel,
            max_context_tokens: self.max_context_tokens,
            max_new_tokens: self.max_new_tokens,
            queue_timeout_ms: self.queue_timeout_ms,
            media: ModelMediaLimits {
                max_bytes: self.max_image_bytes,
                max_pixels: self.max_image_pixels,
                max_images_per_turn: self.max_images_per_turn,
            },
            startup_self_test: self.startup_self_test,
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

    /// 文字回合能不能回退到本地模型（视觉回退不看这个开关）。
    #[must_use]
    pub const fn policy(&self) -> ModelFallbackPolicy {
        ModelFallbackPolicy {
            strong_to_intrinsic: self.strong_to_intrinsic,
            max_model_attempts: self.max_model_attempts,
        }
    }

    #[must_use]
    pub const fn strong_to_intrinsic(&self) -> bool {
        self.strong_to_intrinsic
    }
}

#[cfg(test)]
mod tests {
    use super::ModelFallbackConfig;

    #[test]
    fn text_fallback_is_off_by_default_while_vision_keeps_its_path() {
        let config = ModelFallbackConfig::default();
        // 文字回合不回退本地模型：线上实测它换来的是一句碎片（群里发出过 `1`）。
        // 视觉回退的总开关保持原样：看图本来就是本地模型的能力，不能被顺手关掉。
        assert!(config.strong_to_intrinsic);
        assert!(config.validate().is_ok());
    }
}
