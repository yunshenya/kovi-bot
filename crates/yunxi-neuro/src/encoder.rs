//! 共享特征编码器：原始信号 → 紧凑向量，供所有任务头复用。

use crate::mlp::Mlp;
use serde::{Deserialize, Serialize};

/// How raw features reach the task head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum EncoderMode {
    /// Two-layer MLP; hidden[:output_dim] is the shared vector.
    Mlp = 0,
    /// `--no-encoder`: pass the raw feature vector through unchanged.
    Identity = 1,
}

impl EncoderMode {
    #[must_use]
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Mlp),
            1 => Some(Self::Identity),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// 编码器配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderConfig {
    /// 编码器隐藏层大小
    pub hidden_size: usize,
    /// 输出向量维度 (所有头共享)
    pub output_dim: usize,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            hidden_size: 32,
            output_dim: 16,
        }
    }
}

/// 共享编码器: 两层 MLP，输入原始特征 → 输出紧凑向量。
///
/// 所有任务头复用这个向量，降低总推理成本。`--no-encoder` 时 `mode` 为
/// [`EncoderMode::Identity`]，`encode` 原样返回输入。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedEncoder {
    config: EncoderConfig,
    mlp: Mlp,
    mode: EncoderMode,
    input_dim: usize,
    schema_version: String,
}

impl SharedEncoder {
    /// 创建新编码器 (随机初始化)。
    pub fn new(input_dim: usize, config: EncoderConfig, seed: u64) -> Self {
        let hidden = config.hidden_size.max(1);
        let mlp = Mlp::new(input_dim, hidden, seed);
        Self {
            config,
            mlp,
            mode: EncoderMode::Mlp,
            input_dim,
            schema_version: crate::ENCODER_SCHEMA_VERSION.to_string(),
        }
    }

    /// Raw-feature encoder used by `--no-encoder`.
    pub fn identity(input_dim: usize) -> Self {
        Self {
            config: EncoderConfig {
                hidden_size: 0,
                output_dim: input_dim,
            },
            mlp: Mlp::new(input_dim.max(1), 1, 0),
            mode: EncoderMode::Identity,
            input_dim,
            schema_version: crate::ENCODER_SCHEMA_VERSION.to_string(),
        }
    }

    /// 从已有权重加载。
    pub fn from_mlp(mlp: Mlp, config: EncoderConfig, schema_version: String) -> Self {
        let input_dim = mlp.input_size();
        Self {
            config,
            mlp,
            mode: EncoderMode::Mlp,
            input_dim,
            schema_version,
        }
    }

    #[must_use]
    pub fn mode(&self) -> EncoderMode {
        self.mode
    }

    /// 编码：原始特征 → 紧凑向量 (维度 = output_dim)。
    ///
    /// MLP 模式取隐藏层的前 `output_dim` 维；Identity 模式原样返回输入。
    pub fn encode(&self, features: &[f32]) -> Vec<f32> {
        match self.mode {
            EncoderMode::Identity => features.to_vec(),
            EncoderMode::Mlp => {
                let (_output, hidden) = self.mlp.forward(features);
                hidden
                    .iter()
                    .take(self.config.output_dim)
                    .copied()
                    .collect()
            }
        }
    }

    pub(crate) fn hidden_activations(&self, features: &[f32]) -> Vec<f32> {
        self.mlp.forward(features).1
    }

    pub fn input_dim(&self) -> usize {
        self.input_dim
    }

    pub fn output_dim(&self) -> usize {
        match self.mode {
            EncoderMode::Identity => self.input_dim,
            EncoderMode::Mlp => self.config.output_dim,
        }
    }

    pub fn hidden_size(&self) -> usize {
        match self.mode {
            EncoderMode::Identity => 0,
            EncoderMode::Mlp => self.mlp.hidden_size(),
        }
    }

    pub fn schema_version(&self) -> &str {
        &self.schema_version
    }

    pub fn mlp(&self) -> &Mlp {
        &self.mlp
    }

    pub fn mlp_mut(&mut self) -> &mut Mlp {
        &mut self.mlp
    }

    /// 序列化为二进制权重。Identity 模式写空块。
    pub fn serialize_weights(&self) -> Vec<u8> {
        match self.mode {
            EncoderMode::Identity => Vec::new(),
            EncoderMode::Mlp => self.mlp.serialize_weights(),
        }
    }

    /// 从二进制权重反序列化。
    pub fn from_weights(
        input_dim: usize,
        config: EncoderConfig,
        weights: &[u8],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::from_weights_with_mode(input_dim, config, EncoderMode::Mlp, weights)
    }

    pub fn from_weights_with_mode(
        input_dim: usize,
        config: EncoderConfig,
        mode: EncoderMode,
        weights: &[u8],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        match mode {
            EncoderMode::Identity => Ok(Self::identity(input_dim)),
            EncoderMode::Mlp => {
                let hidden = if config.hidden_size == 0 {
                    Mlp::infer_hidden_size(weights, input_dim)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?
                } else {
                    config.hidden_size
                };
                let mlp = Mlp::deserialize_weights(weights, input_dim, hidden)
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                Ok(Self {
                    config: EncoderConfig {
                        hidden_size: hidden,
                        output_dim: config.output_dim,
                    },
                    mlp,
                    mode: EncoderMode::Mlp,
                    input_dim,
                    schema_version: crate::ENCODER_SCHEMA_VERSION.to_string(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_produces_compact_vector() {
        let config = EncoderConfig {
            hidden_size: 32,
            output_dim: 16,
        };
        let encoder = SharedEncoder::new(14, config, 42);

        let features = vec![0.5; 14];
        let encoded = encoder.encode(&features);

        assert_eq!(
            encoded.len(),
            16,
            "Encoded vector should have output_dim size"
        );
    }

    #[test]
    fn encoder_output_is_deterministic() {
        let config = EncoderConfig::default();
        let encoder = SharedEncoder::new(10, config, 123);

        let features = vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0];
        let encoded1 = encoder.encode(&features);
        let encoded2 = encoder.encode(&features);

        assert_eq!(encoded1, encoded2, "Encoding should be deterministic");
    }

    #[test]
    fn identity_encoder_returns_raw_features() {
        let encoder = SharedEncoder::identity(4);
        let features = vec![0.1, 0.2, 0.3, 0.4];
        assert_eq!(encoder.encode(&features), features);
        assert_eq!(encoder.mode(), EncoderMode::Identity);
        assert_eq!(encoder.output_dim(), 4);
        assert!(encoder.serialize_weights().is_empty());
    }
}
