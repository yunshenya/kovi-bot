//! 共享特征编码器：原始信号 → 紧凑向量，供所有任务头复用。

use crate::mlp::Mlp;
use serde::{Deserialize, Serialize};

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
/// 所有任务头复用这个向量，降低总推理成本。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedEncoder {
    config: EncoderConfig,
    mlp: Mlp,
    schema_version: String,
}

impl SharedEncoder {
    /// 创建新编码器 (随机初始化)。
    pub fn new(input_dim: usize, config: EncoderConfig, seed: u64) -> Self {
        let mlp = Mlp::new(input_dim, config.hidden_size, seed);
        Self {
            config,
            mlp,
            schema_version: crate::ENCODER_SCHEMA_VERSION.to_string(),
        }
    }

    /// 从已有权重加载。
    pub fn from_mlp(mlp: Mlp, config: EncoderConfig, schema_version: String) -> Self {
        Self {
            config,
            mlp,
            schema_version,
        }
    }

    /// 编码：原始特征 → 紧凑向量 (维度 = output_dim)。
    ///
    /// 返回完整的隐藏层激活，调用方可截取前 output_dim 维。
    pub fn encode(&self, features: &[f32]) -> Vec<f32> {
        let (_output, hidden) = self.mlp.forward(features);
        // 取隐藏层的前 output_dim 维作为共享向量
        hidden
            .iter()
            .take(self.config.output_dim)
            .copied()
            .collect()
    }

    pub fn input_dim(&self) -> usize {
        self.mlp.input_size()
    }

    pub fn output_dim(&self) -> usize {
        self.config.output_dim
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

    /// 序列化为二进制权重。
    pub fn serialize_weights(&self) -> Vec<u8> {
        self.mlp.serialize_weights()
    }

    /// 从二进制权重反序列化。
    pub fn from_weights(
        input_dim: usize,
        config: EncoderConfig,
        weights: &[u8],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mlp = Mlp::deserialize_weights(weights, input_dim, config.hidden_size)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        Ok(Self {
            config,
            mlp,
            schema_version: crate::ENCODER_SCHEMA_VERSION.to_string(),
        })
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
}
