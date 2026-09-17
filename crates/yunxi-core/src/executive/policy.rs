//! Deterministic Executive policy boundaries.
//!
//! 这里只剩**真正有消费者**的那几个上限，而且全部是整数计数。曾经还有过三类
//! 字段，都随各自的机制一起删掉了：
//!
//! - 注意力预算（`attention_budget_capacity` / `critical_attention_reserve`）：
//!   唯一入口 `try_consume_attention` / `replenish_attention` 从没有调用方；
//! - 置信度增量上限（`confidence_max_normal_delta`）：读者是 `executive::confidence`
//!   那个已被 `calibration.rs` 取代的模块，连它自己都不读这个值；
//! - 冲突阈值与上限（`conflict_threshold` / `max_active_conflicts`）：冲突那条线
//!   整体删除（没有生产端登记过任何一条冲突）。
//!
//! 留着它们只会让人以为"注意力有配额""置信度有增速限制""冲突会被阈值筛"，
//! 而实际上都没有。

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_MAX_PLAN_REVISIONS: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExecutivePolicy {
    pub max_plan_revisions: u8,
    pub decision_record_limit: usize,
    pub expectation_limit: usize,
}

impl Default for ExecutivePolicy {
    fn default() -> Self {
        Self {
            max_plan_revisions: DEFAULT_MAX_PLAN_REVISIONS,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bound_is_rejected_at_the_policy_layer() {
        for (policy, field) in [
            (
                ExecutivePolicy {
                    max_plan_revisions: 0,
                    ..ExecutivePolicy::default()
                },
                "max_plan_revisions",
            ),
            (
                ExecutivePolicy {
                    decision_record_limit: 0,
                    ..ExecutivePolicy::default()
                },
                "decision_record_limit",
            ),
            (
                ExecutivePolicy {
                    expectation_limit: 257,
                    ..ExecutivePolicy::default()
                },
                "expectation_limit",
            ),
        ] {
            assert!(
                matches!(
                    policy.validate(),
                    Err(ExecutivePolicyError::InvalidBound { field: got }) if got == field
                ),
                "越界必须在策略这一层就被拒：{field}"
            );
        }
        assert!(ExecutivePolicy::default().validate().is_ok());
    }
}
