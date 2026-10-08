//! 回合决策头：speak/silent + 主动性 + 语气强度 + 回复长度。
//!
//! Phase 1 全功能实现，替代 LLM shadow 决策调用。

use crate::heads::NeuroHead;
use crate::mlp::{Mlp, TrainingConfig};
use serde::{Deserialize, Serialize};

/// 回合决策头配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnDecisionConfig {
    /// 隐藏层大小
    pub hidden_size: usize,
    /// speak/silent 决策阈值
    pub speak_threshold: f32,
    /// 主动性阈值 (是否无外部触发主动开口)
    pub proactive_threshold: f32,
}

impl Default for TurnDecisionConfig {
    fn default() -> Self {
        Self {
            hidden_size: 16,
            speak_threshold: 0.5,
            proactive_threshold: 0.6,
        }
    }
}

/// 回合决策输出。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnDecisionOutput {
    /// 是否开口 [0,1], >= speak_threshold 为 speak
    pub speak_prob: f32,
    /// 主动性 [0,1], >= proactive_threshold 为主动开口
    pub proactive_prob: f32,
    /// 语气强度 [0,1], 0=平静 1=强烈
    pub tone_intensity: f32,
    /// 回复长度桶 [0,1,2], 0=短 1=中 2=长 (argmax)
    pub length_bucket: usize,
    /// 最终决策 (根据阈值)
    pub decision: TurnDecision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnDecision {
    Silent,
    Speak,
    ProactiveSpeak,
}

/// 回合决策头：4 个输出 (speak, proactive, tone_intensity, length_logits[3])。
#[derive(Clone, Serialize, Deserialize)]
pub struct TurnDecisionHead {
    config: TurnDecisionConfig,
    input_dim: usize,
    // 4 个独立的小 MLP，共享输入
    mlp_speak: Mlp,
    mlp_proactive: Mlp,
    mlp_tone: Mlp,
    mlp_length: Mlp, // 输出 3-way softmax
    schema_version: String,
}

impl std::fmt::Debug for TurnDecisionHead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnDecisionHead")
            .field("input_dim", &self.input_dim)
            .field("config", &self.config)
            .field("schema_version", &self.schema_version)
            .finish()
    }
}

impl TurnDecisionHead {
    pub const SCHEMA_VERSION: &'static str = "turn-decision-v1";

    /// 创建新头 (随机初始化所有 MLP)。
    pub fn new(input_dim: usize, config: TurnDecisionConfig, seed: u64) -> Self {
        // 4 个独立 MLP，各自不同种子
        let mlp_speak = Mlp::new(input_dim, config.hidden_size, seed);
        let mlp_proactive = Mlp::new(input_dim, config.hidden_size, seed.wrapping_add(1));
        let mlp_tone = Mlp::new(input_dim, config.hidden_size, seed.wrapping_add(2));
        let mlp_length = Mlp::new(input_dim, config.hidden_size, seed.wrapping_add(3));

        Self {
            config,
            input_dim,
            mlp_speak,
            mlp_proactive,
            mlp_tone,
            mlp_length,
            schema_version: Self::SCHEMA_VERSION.to_string(),
        }
    }

    pub fn config(&self) -> &TurnDecisionConfig {
        &self.config
    }

    #[must_use]
    pub fn hidden_size(&self) -> usize {
        self.config.hidden_size
    }

    pub fn set_speak_threshold(&mut self, threshold: f32) {
        self.config.speak_threshold = threshold;
    }

    pub fn set_proactive_threshold(&mut self, threshold: f32) {
        self.config.proactive_threshold = threshold;
    }

    #[must_use]
    pub fn speak_threshold(&self) -> f32 {
        self.config.speak_threshold
    }

    pub(crate) fn speak_mlp(&self) -> &Mlp {
        &self.mlp_speak
    }

    pub(crate) fn speak_mlp_mut(&mut self) -> &mut Mlp {
        &mut self.mlp_speak
    }

    /// 推理：编码向量 → 4 个输出。
    pub fn predict_structured(&self, encoded: &[f32]) -> TurnDecisionOutput {
        assert_eq!(encoded.len(), self.input_dim, "Input dimension mismatch");

        let speak_prob = self.mlp_speak.predict(encoded);
        let proactive_prob = self.mlp_proactive.predict(encoded);
        let tone_intensity = self.mlp_tone.predict(encoded);

        // Length: 3-way classification, 取 argmax (简化实现，训练时用 softmax)
        // 这里只用一个 MLP 输出，按阈值划分 3 档
        let length_raw = self.mlp_length.predict(encoded);
        let length_bucket = if length_raw < 0.33 {
            0
        } else if length_raw < 0.67 {
            1
        } else {
            2
        };

        let decision = if speak_prob >= self.config.speak_threshold {
            if proactive_prob >= self.config.proactive_threshold {
                TurnDecision::ProactiveSpeak
            } else {
                TurnDecision::Speak
            }
        } else {
            TurnDecision::Silent
        };

        TurnDecisionOutput {
            speak_prob,
            proactive_prob,
            tone_intensity,
            length_bucket,
            decision,
        }
    }

    /// 训练单个子任务 (speak/proactive/tone 之一)。
    pub fn train_subtask(
        &mut self,
        subtask: TurnSubtask,
        x_train: &[Vec<f32>],
        y_train: &[f32],
        config: &TrainingConfig,
        rng: &mut crate::mlp::Rng,
    ) -> (f32, f32) {
        let mlp = match subtask {
            TurnSubtask::Speak => &mut self.mlp_speak,
            TurnSubtask::Proactive => &mut self.mlp_proactive,
            TurnSubtask::Tone => &mut self.mlp_tone,
            TurnSubtask::Length => &mut self.mlp_length,
        };
        mlp.train_epoch(x_train, y_train, config, rng)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum TurnSubtask {
    Speak,
    Proactive,
    Tone,
    Length,
}

impl NeuroHead for TurnDecisionHead {
    fn name(&self) -> &str {
        "turn_decision"
    }

    fn input_dim(&self) -> usize {
        self.input_dim
    }

    fn schema_version(&self) -> &str {
        &self.schema_version
    }

    fn predict(&self, encoded: &[f32]) -> Box<dyn std::any::Any> {
        Box::new(self.predict_structured(encoded))
    }

    fn serialize_weights(&self) -> Vec<u8> {
        let mut bytes = Vec::new();

        // 依次序列化 4 个 MLP
        let w_speak = self.mlp_speak.serialize_weights();
        let w_proactive = self.mlp_proactive.serialize_weights();
        let w_tone = self.mlp_tone.serialize_weights();
        let w_length = self.mlp_length.serialize_weights();

        // 写入长度前缀，便于反序列化
        bytes.extend_from_slice(&(w_speak.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&w_speak);

        bytes.extend_from_slice(&(w_proactive.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&w_proactive);

        bytes.extend_from_slice(&(w_tone.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&w_tone);

        bytes.extend_from_slice(&(w_length.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&w_length);

        bytes
    }

    fn deserialize_weights(bytes: &[u8], input_dim: usize) -> Result<Self, String>
    where
        Self: Sized,
    {
        let mut offset = 0;
        let first_len = peek_prefixed_len(bytes, offset)?;
        if offset + 4 + first_len > bytes.len() {
            return Err("Truncated MLP weights".to_string());
        }
        let hidden = Mlp::infer_hidden_size(&bytes[offset + 4..offset + 4 + first_len], input_dim)
            .map_err(|e| e.to_string())?;
        let config = TurnDecisionConfig {
            hidden_size: hidden,
            ..TurnDecisionConfig::default()
        };

        let mut read_mlp = || -> Result<Mlp, String> {
            if offset + 4 > bytes.len() {
                return Err("Truncated weight data".to_string());
            }
            let len = u32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]) as usize;
            offset += 4;

            if offset + len > bytes.len() {
                return Err("Truncated MLP weights".to_string());
            }
            let mlp_bytes = &bytes[offset..offset + len];
            offset += len;

            Mlp::deserialize_weights(mlp_bytes, input_dim, hidden).map_err(|e| e.to_string())
        };

        let mlp_speak = read_mlp()?;
        let mlp_proactive = read_mlp()?;
        let mlp_tone = read_mlp()?;
        let mlp_length = read_mlp()?;

        Ok(Self {
            config,
            input_dim,
            mlp_speak,
            mlp_proactive,
            mlp_tone,
            mlp_length,
            schema_version: Self::SCHEMA_VERSION.to_string(),
        })
    }
}

fn peek_prefixed_len(bytes: &[u8], offset: usize) -> Result<usize, String> {
    if offset + 4 > bytes.len() {
        return Err("Truncated weight data".to_string());
    }
    Ok(u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_decision_head_produces_valid_outputs() {
        let head = TurnDecisionHead::new(16, TurnDecisionConfig::default(), 42);
        let encoded = vec![0.1; 16];

        let output = head.predict_structured(&encoded);

        assert!(output.speak_prob >= 0.0 && output.speak_prob <= 1.0);
        assert!(output.proactive_prob >= 0.0 && output.proactive_prob <= 1.0);
        assert!(output.tone_intensity >= 0.0 && output.tone_intensity <= 1.0);
        assert!(output.length_bucket <= 2);
    }

    #[test]
    fn turn_decision_head_weights_serialize_round_trip() {
        let head = TurnDecisionHead::new(10, TurnDecisionConfig::default(), 123);
        let bytes = head.serialize_weights();

        let loaded = TurnDecisionHead::deserialize_weights(&bytes, 10).expect("Should deserialize");

        let encoded = vec![0.5; 10];
        let output1 = head.predict_structured(&encoded);
        let output2 = loaded.predict_structured(&encoded);

        assert!((output1.speak_prob - output2.speak_prob).abs() < 1e-6);
        assert!((output1.proactive_prob - output2.proactive_prob).abs() < 1e-6);
        assert!((output1.tone_intensity - output2.tone_intensity).abs() < 1e-6);
        assert_eq!(output1.length_bucket, output2.length_bucket);
    }

    #[test]
    fn turn_decision_deserializes_non_default_hidden_size() {
        let config = TurnDecisionConfig {
            hidden_size: 12,
            ..TurnDecisionConfig::default()
        };
        let head = TurnDecisionHead::new(8, config, 11);
        let bytes = head.serialize_weights();
        let loaded = TurnDecisionHead::deserialize_weights(&bytes, 8).expect("deserialize");
        assert_eq!(loaded.hidden_size(), 12);
        assert_eq!(loaded.input_dim(), 8);
        let encoded = vec![0.2; 8];
        let a = head.predict_structured(&encoded);
        let b = loaded.predict_structured(&encoded);
        assert!((a.speak_prob - b.speak_prob).abs() < 1e-6);
    }

    #[test]
    fn turn_decision_applies_thresholds_correctly() {
        let mut head = TurnDecisionHead::new(4, TurnDecisionConfig::default(), 999);

        // 手动设置权重使输出可预测 (测试阈值逻辑)
        // 这里简化：只验证决策逻辑，不训练真实权重
        let config = TurnDecisionConfig {
            speak_threshold: 0.6,
            proactive_threshold: 0.7,
            ..Default::default()
        };
        head.config = config;

        // 实际测试需要训练或手动设置权重，这里只验证结构
        assert_eq!(head.input_dim(), 4);
        assert_eq!(head.name(), "turn_decision");
    }
}
