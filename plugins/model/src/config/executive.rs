use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use yunxi_core::ExecutivePolicy;

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ExecutiveConfig {
    enabled: bool,
    shadow_mode: bool,
    expectation: ExecutiveExpectationConfig,
    decision_record: ExecutiveDecisionRecordConfig,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ExecutiveExpectationConfig {
    max_pending_per_scope: usize,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ExecutiveDecisionRecordConfig {
    recent_limit: usize,
}

impl Default for ExecutiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            shadow_mode: true,
            expectation: ExecutiveExpectationConfig::default(),
            decision_record: ExecutiveDecisionRecordConfig::default(),
        }
    }
}

impl Default for ExecutiveExpectationConfig {
    fn default() -> Self {
        Self {
            max_pending_per_scope: 8,
        }
    }
}

impl Default for ExecutiveDecisionRecordConfig {
    fn default() -> Self {
        Self { recent_limit: 32 }
    }
}

impl ExecutiveConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.expectation.max_pending_per_scope),
            "executive.expectation.max_pending_per_scope 必须在 1..=64"
        );
        ensure!(
            (1..=256).contains(&self.decision_record.recent_limit),
            "executive.decision_record.recent_limit 必须在 1..=256"
        );
        self.policy().validate().map_err(anyhow::Error::from)
    }

    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub const fn shadow_mode(&self) -> bool {
        self.shadow_mode
    }

    #[must_use]
    pub const fn policy(&self) -> ExecutivePolicy {
        ExecutivePolicy {
            decision_record_limit: self.decision_record.recent_limit,
            expectation_limit: self.expectation.max_pending_per_scope,
            // 表达闸门的政策**暂时取默认值**：配置文件里还没有对应字段。
            // 内核侧已经有 `[executive.expression]` 的全部判据（冷却 / 日限 /
            // 负载 / 紧急豁免），但把宿主配置接上要另开一轮——见 Phase 3 报告里
            // "明说没做"的那一节。默认值是"冷却 15 分钟、不设日限、负载 90"，
            // 也就是说线上行为与这一轮之前一致。
            expression: yunxi_core::ExpressionPolicy::standard(),
        }
    }
}
