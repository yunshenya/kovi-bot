//! Deterministic Executive policy boundaries.
//!
//! 这里只剩**真正有消费者**的那几个上限。曾经还有一份注意力预算
//! （`attention_budget_capacity` / `critical_attention_reserve`）与一条置信度
//! 增量上限（`confidence_max_normal_delta`），它们都已随各自的机制一起删除：
//! 前者的唯一入口 `try_consume_attention` / `replenish_attention` 从没有调用方，
//! 后者的读者是 `executive::confidence` 那个已被 `calibration.rs` 取代的模块。
//! 留着它们只会让人以为"注意力有配额""置信度有增速限制"，而实际上没有。

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_MAX_PLAN_REVISIONS: u8 = 3;
pub const DEFAULT_MAX_ACTIVE_CONFLICTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExecutivePolicy {
    pub max_plan_revisions: u8,
    pub conflict_threshold: f32,
    pub max_active_conflicts: usize,
    pub decision_record_limit: usize,
    pub expectation_limit: usize,
}

impl Default for ExecutivePolicy {
    fn default() -> Self {
        Self {
            max_plan_revisions: DEFAULT_MAX_PLAN_REVISIONS,
            conflict_threshold: 0.60,
            max_active_conflicts: DEFAULT_MAX_ACTIVE_CONFLICTS,
            decision_record_limit: 32,
            expectation_limit: 8,
        }
    }
}

impl ExecutivePolicy {
    pub fn validate(self) -> Result<(), ExecutivePolicyError> {
        if self.max_plan_revisions == 0 || self.max_plan_revisions > 16 {
            return Err(ExecutivePolicyError::InvalidBound {
                field: "max_plan_revisions",
            });
        }
        // `is_finite` 与范围比较都要写：NaN 与任何数比较都是 false，于是
        // `NaN < 0.0` 和 `NaN > 1.0` 同时不成立，一份 NaN 阈值能整份通过校验。
        if !self.conflict_threshold.is_finite() || !(0.0..=1.0).contains(&self.conflict_threshold) {
            return Err(ExecutivePolicyError::InvalidUnit {
                field: "conflict_threshold",
            });
        }
        if self.max_active_conflicts == 0 || self.max_active_conflicts > 128 {
            return Err(ExecutivePolicyError::InvalidBound {
                field: "max_active_conflicts",
            });
        }
        if self.decision_record_limit == 0 || self.decision_record_limit > 256 {
            return Err(ExecutivePolicyError::InvalidBound {
                field: "decision_record_limit",
            });
        }
        if self.expectation_limit == 0 || self.expectation_limit > 64 {
            return Err(ExecutivePolicyError::InvalidBound {
                field: "expectation_limit",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ExecutivePolicyError {
    #[error("executive policy bound `{field}` is invalid")]
    InvalidBound { field: &'static str },
    #[error("executive policy unit `{field}` is outside 0..=1")]
    InvalidUnit { field: &'static str },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_finite_unit_bound_is_rejected() {
        // 只写"范围比较"是不够的：`NaN < 0.0` 与 `NaN > 1.0` 同时为 false，
        // 一份 NaN 阈值于是能整份通过校验，一直到别处才以另一个错误被拒——
        // 那时已经离配置来源很远了。
        for value in [f32::NAN, f32::INFINITY, -1.0, 1.5] {
            let policy = ExecutivePolicy {
                conflict_threshold: value,
                ..ExecutivePolicy::default()
            };
            assert!(
                matches!(
                    policy.validate(),
                    Err(ExecutivePolicyError::InvalidUnit { .. })
                ),
                "越界或非有限的阈值必须在策略这一层就被拒：{value}"
            );
        }
        for value in [0.0, 0.6, 1.0] {
            let policy = ExecutivePolicy {
                conflict_threshold: value,
                ..ExecutivePolicy::default()
            };
            assert!(policy.validate().is_ok(), "正常值不受影响：{value}");
        }
        assert!(ExecutivePolicy::default().validate().is_ok());
    }
}
