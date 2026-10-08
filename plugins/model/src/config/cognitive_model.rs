use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use yunxi_core::{IntrinsicRuntimeConfig, ModelFallbackPolicy, ModelMediaLimits};

#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct CognitiveModelConfig {
    intrinsic: IntrinsicConfig,
    fallback: ModelFallbackConfig,
    turn_gate: TurnGateConfig,
    neuro: NeuroConfig,
}

/// TurnGate 完成度分类器 (Phase 2 接线, doc §8.2/§9):
/// - mode = "active":TurnGate 优先决定 flush/hold; abstain 或无 bundle 时
///   回退现有 lexical + MiniMind 路径;
/// - mode = "shadow":仅记录 TurnGate 会怎么说与现有路径的分歧,不改变路由;
/// - mode = "disabled":完全不参与。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct TurnGateConfig {
    enabled: bool,
    /// "disabled" | "shadow" | "active"。
    mode: String,
    /// bundle 目录 (manifest.toml + turn_gate.bin),相对 WorkingDirectory。
    asset_dir: String,
    /// response head (doc §8.2/§9 Phase 3-4):"shadow" 只记录不改变发送
    /// (现默认);"active" 才允许 answer/continue/ack 参与路由(先私聊灰度)。
    response_mode: String,
}

/// Neuro 神经认知基底配置：共享编码器 + 可插拔任务头。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct NeuroConfig {
    /// 全局开关，false 立即关闭所有头
    enabled: bool,
    /// 模型目录 (相对工作目录)
    model_dir: String,
    /// 回合决策头配置
    turn_decision: NeuroHeadConfig,
}

/// 单个 neuro 任务头配置。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct NeuroHeadConfig {
    /// "off" | "shadow" | "active"
    mode: String,
    /// 权重文件名 (相对 model_dir)
    model_file: String,
    /// speak/silent 决策阈值。缺省则用模型文件里调好的阈值。
    speak_threshold: Option<f32>,
    /// 主动性阈值
    proactive_threshold: f32,
}

impl Default for NeuroConfig {
    fn default() -> Self {
        Self {
            enabled: true, // 默认开启，无模型时自动降级
            model_dir: "models/yunxi-neuro".to_owned(),
            turn_decision: NeuroHeadConfig::default(),
        }
    }
}

impl Default for NeuroHeadConfig {
    fn default() -> Self {
        Self {
            mode: "active".to_owned(), // Active by default
            model_file: "turn_decision.neuro.bin".to_owned(),
            speak_threshold: None,
            proactive_threshold: 0.6,
        }
    }
}

impl NeuroConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn model_dir(&self) -> &str {
        &self.model_dir
    }

    pub const fn turn_decision(&self) -> &NeuroHeadConfig {
        &self.turn_decision
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.model_dir.trim().is_empty(),
            "model.neuro.model_dir 不能为空"
        );
        self.turn_decision.validate()?;
        Ok(())
    }

    /// 转换为 yunxi-neuro 运行时配置。
    pub fn to_runtime_config(&self) -> yunxi_neuro::NeuroConfig {
        let mut heads = std::collections::HashMap::new();
        heads.insert(
            "turn_decision".to_string(),
            yunxi_neuro::HeadConfig {
                mode: match self.turn_decision.mode.as_str() {
                    "active" => yunxi_neuro::HeadMode::Active,
                    "shadow" => yunxi_neuro::HeadMode::Shadow,
                    _ => yunxi_neuro::HeadMode::Off,
                },
                model_file: self.turn_decision.model_file.clone(),
                config: {
                    let mut value = serde_json::json!({
                        "proactive_threshold": self.turn_decision.proactive_threshold,
                    });
                    if let Some(threshold) = self.turn_decision.speak_threshold {
                        value["speak_threshold"] = serde_json::json!(threshold);
                    }
                    value
                },
            },
        );

        yunxi_neuro::NeuroConfig {
            enabled: self.enabled,
            model_dir: self.model_dir.clone(),
            heads,
        }
    }
}

impl NeuroHeadConfig {
    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub fn model_file(&self) -> &str {
        &self.model_file
    }

    pub fn speak_threshold(&self) -> Option<f32> {
        self.speak_threshold
    }

    pub fn proactive_threshold(&self) -> f32 {
        self.proactive_threshold
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(self.mode.as_str(), "off" | "shadow" | "active"),
            "model.neuro.turn_decision.mode 必须是 off / shadow / active"
        );
        anyhow::ensure!(
            !self.model_file.trim().is_empty(),
            "model.neuro.turn_decision.model_file 不能为空"
        );
        if let Some(threshold) = self.speak_threshold {
            anyhow::ensure!(
                (0.0..=1.0).contains(&threshold),
                "model.neuro.turn_decision.speak_threshold 必须在 [0, 1]"
            );
        }
        anyhow::ensure!(
            (0.0..=1.0).contains(&self.proactive_threshold),
            "model.neuro.turn_decision.proactive_threshold 必须在 [0, 1]"
        );
        Ok(())
    }
}

impl Default for TurnGateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "active".to_owned(),
            asset_dir: "models/yunxi-turngate".to_owned(),
            response_mode: "shadow".to_owned(),
        }
    }
}

impl TurnGateConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn mode(&self) -> &str {
        self.mode.as_str()
    }

    pub fn asset_dir(&self) -> &str {
        self.asset_dir.as_str()
    }

    pub fn response_mode(&self) -> &str {
        self.response_mode.as_str()
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(self.mode.as_str(), "disabled" | "shadow" | "active"),
            "model.turn_gate.mode 必须是 disabled / shadow / active"
        );
        anyhow::ensure!(
            !self.asset_dir.trim().is_empty(),
            "model.turn_gate.asset_dir 不能为空"
        );
        anyhow::ensure!(
            matches!(
                self.response_mode.as_str(),
                "disabled" | "shadow" | "active"
            ),
            "model.turn_gate.response_mode 必须是 disabled / shadow / active"
        );
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct IntrinsicConfig {
    enabled: bool,
    shadow_routing: bool,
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
    /// 文字回合是否允许回退到本地 MiniMind。
    ///
    /// 为什么与 `strong_to_intrinsic` 分开：那个开关一刀切，连**视觉**回退一起
    /// 关掉——而看图本来就是本地模型的能力（线上只有它接图），关掉等于让她瞎。
    /// 文字这条则不同：线上实测（2026-09-14 01:42）主模型输出被判不可用后，本地
    /// 兜底在群里发出一个 `1`。文字兜底换来的"总比不说话好"抵不过这种代价，所以
    /// 默认 false：文字回合只有主模型一次机会，不可用就安静（必要时由主模型重试）。
    strong_to_intrinsic_text: bool,
    max_model_attempts: u8,
}

impl Default for IntrinsicConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            shadow_routing: true,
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
            strong_to_intrinsic_text: false,
            max_model_attempts: 2,
        }
    }
}

impl CognitiveModelConfig {
    pub fn validate(&self) -> Result<()> {
        self.intrinsic.validate()?;
        self.fallback.validate()?;
        self.turn_gate.validate()?;
        self.neuro.validate()?;
        Ok(())
    }

    #[must_use]
    pub const fn turn_gate(&self) -> &TurnGateConfig {
        &self.turn_gate
    }

    #[must_use]
    pub const fn neuro(&self) -> &NeuroConfig {
        &self.neuro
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
    pub const fn shadow_routing(&self) -> bool {
        self.shadow_routing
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
    pub const fn strong_to_intrinsic_text(&self) -> bool {
        self.strong_to_intrinsic_text
    }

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
    use super::{ModelFallbackConfig, NeuroConfig, NeuroHeadConfig, TurnGateConfig};

    #[test]
    fn text_fallback_is_off_by_default_while_vision_keeps_its_path() {
        let config = ModelFallbackConfig::default();
        // 文字回合不回退本地模型：线上实测它换来的是一句碎片（群里发出过 `1`）。
        assert!(!config.strong_to_intrinsic_text());
        // 视觉回退的总开关保持原样：看图本来就是本地模型的能力，不能被顺手关掉。
        assert!(config.strong_to_intrinsic);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn turn_gate_defaults_are_valid() {
        assert!(TurnGateConfig::default().validate().is_ok());
    }

    #[test]
    fn unknown_turn_gate_response_mode_is_rejected() {
        let config = TurnGateConfig {
            response_mode: "loud".to_owned(),
            ..TurnGateConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn unknown_turn_gate_mode_is_rejected() {
        let config = TurnGateConfig {
            mode: "chaotic".to_owned(),
            ..TurnGateConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn neuro_defaults_are_valid() {
        assert!(NeuroConfig::default().validate().is_ok());
        assert!(NeuroHeadConfig::default().validate().is_ok());
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn neuro_config_validates_mode() {
        let mut config = NeuroHeadConfig::default();
        config.mode = "invalid".to_owned();
        assert!(config.validate().is_err());
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn neuro_config_validates_thresholds() {
        let mut config = NeuroHeadConfig::default();
        config.speak_threshold = Some(1.5);
        assert!(config.validate().is_err());

        config.speak_threshold = Some(0.5);
        config.proactive_threshold = -0.1;
        assert!(config.validate().is_err());
    }
}
