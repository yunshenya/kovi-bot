//! 任务头：可插拔的下游任务，复用共享编码器输出。

pub mod turn_decision;

pub use turn_decision::{TurnDecision, TurnDecisionConfig, TurnDecisionHead, TurnDecisionOutput};

use serde::{Deserialize, Serialize};

/// 任务头运行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadMode {
    /// 完全关闭，不推理
    Off,
    /// 影子模式：推理但不改变行为，只记录分歧 (可用但非默认)
    Shadow,
    /// 主动模式：推理结果参与决策，规则兜底 (默认)
    Active,
}

impl Default for HeadMode {
    fn default() -> Self {
        // Active by default: 有合法模型就用，靠多重保护网兜底而非 shadow 观察期
        Self::Active
    }
}

impl HeadMode {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "shadow" => Some(Self::Shadow),
            "active" => Some(Self::Active),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Active => "active",
        }
    }
}

/// 任务头接口：所有下游任务实现此 trait。
pub trait NeuroHead: Send + Sync {
    /// 头名称 (用于日志和配置)
    fn name(&self) -> &str;

    /// 头输入维度 (= 共享编码器输出维度)
    fn input_dim(&self) -> usize;

    /// 头 schema 版本 (与训练数据绑定)
    fn schema_version(&self) -> &str;

    /// 推理 (编码向量 → 任务输出)
    fn predict(&self, encoded: &[f32]) -> Box<dyn std::any::Any>;

    /// 序列化权重
    fn serialize_weights(&self) -> Vec<u8>;

    /// 反序列化权重
    fn deserialize_weights(bytes: &[u8], input_dim: usize) -> Result<Self, String>
    where
        Self: Sized;
}

/// 任务头推理指标 (每个头独立统计)。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct HeadMetrics {
    pub requests: u64,
    pub predictions: u64,
    pub fallbacks: u64,          // active 模式下置信度不足走规则兜底
    pub shadow_divergences: u64, // shadow 模式下与规则不一致
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_mode_string_conversion_round_trips() {
        for mode in [HeadMode::Off, HeadMode::Shadow, HeadMode::Active] {
            let s = mode.as_str();
            assert_eq!(HeadMode::from_str(s), Some(mode));
        }
    }
}
