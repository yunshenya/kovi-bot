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
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExecutivePolicy {
    pub decision_record_limit: usize,
    pub expectation_limit: usize,
    /// 表达闸门的政策（冷却 / 配额 / 负载）。
    pub expression: ExpressionPolicy,
}

/// 表达闸门的**政策**：限制，不是理由。
///
/// 它回答的是"这一轮许不许开口"，与"她有多想说"是两件事——后者是
/// [`crate::ExpressionDrive`] 与 [`crate::ExpressionImpulse`] 的事。
/// 分开的理由是它们会给出相反的答案：一个话头正热、情绪也高的时刻，配额用完
/// 依然不该开口。
///
/// 这些数**从判定层搬到这里**：冷却与配额原先由 `expression` 自己检查，
/// 那让"她想不想说"与"许不许说"混在同一个函数里，也让政策无法被单独配置与审计。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpressionPolicy {
    /// 同一作用域里两次**主动**开口之间的最短间隔。
    ///
    /// 只压她自己的主动，从不压"别人正在跟她说话"（见
    /// [`crate::ExpressionRequest::addressed`]）。
    pub cooldown: Duration,
    /// 24 小时之内主动开口的上限；`None` = 不限。
    pub daily_limit: Option<u32>,
    /// 系统负载高到这个程度（`0..=100`）就不再主动开口。`100` = 永不因此否决。
    pub busy_load: u8,
    /// 紧急到这个程度可以打破冷却与负载。
    ///
    /// 它不是"允许无视配额"：配额是硬上限，紧急只破冷却与负载这两道
    /// "时机不对"的闸门。
    pub urgency_override: f32,
}

impl Default for ExpressionPolicy {
    fn default() -> Self {
        Self::standard()
    }
}

impl ExpressionPolicy {
    pub fn validate(self) -> Result<(), ExecutivePolicyError> {
        if self.daily_limit == Some(0) {
            return Err(ExecutivePolicyError::InvalidBound {
                field: "expression.daily_limit",
            });
        }
        if !self.urgency_override.is_finite() || !(0.0..=1.0).contains(&self.urgency_override) {
            return Err(ExecutivePolicyError::InvalidBound {
                field: "expression.urgency_override",
            });
        }
        if self.busy_load > 100 {
            return Err(ExecutivePolicyError::InvalidBound {
                field: "expression.busy_load",
            });
        }
        Ok(())
    }
}

impl ExpressionPolicy {
    /// 出厂口径：**冷却 15 分钟、不设日限、负载 90、紧急 0.6 可破前两道**。
    ///
    /// 冷却与 `expression` 判定里那份 `repetition` 是两件事：后者是社交风险
    /// 的一个分量（对所有人一视同仁），这里是"她刚说过就不再主动"的硬闸。
    /// 不设日限是因为默认值不该悄悄限制她答话——要限由宿主显式配置。
    ///
    /// 写成 `const fn` 是为了让宿主的配置映射也能是 `const`。
    #[must_use]
    pub const fn standard() -> Self {
        Self {
            cooldown: Duration::from_secs(15 * 60),
            daily_limit: None,
            busy_load: 90,
            urgency_override: 0.6,
        }
    }

    /// 政策自己能裁的那部分：有没有落点、负载、时机。
    ///
    /// 冷却与配额**不在这里**：它们要读"她最近说过几次"，那是 Executive 的
    /// 记账状态（[`crate::ExecutiveController::evaluate_expression`] 里一并裁）。
    /// 分开是因为主动开口那条路由宿主驱动，它手里没有 Executive 实例，
    /// 但它用的是**同一份政策判据**。
    #[must_use]
    pub fn evaluate(self, request: &crate::ExpressionRequest) -> crate::ExpressionVerdict {
        use crate::{ExpressionVerdict, ExpressionVetoReason};
        if !request.deliverable {
            return ExpressionVerdict::Veto(ExpressionVetoReason::TargetUnavailable);
        }
        let urgent = request.urgency.is_finite() && request.urgency >= self.urgency_override;
        if !request.addressed
            && !urgent
            && request
                .system_load
                .is_some_and(|load| load >= self.busy_load)
        {
            return ExpressionVerdict::Veto(ExpressionVetoReason::SystemBusy);
        }
        ExpressionVerdict::Approve
    }
}

impl Default for ExecutivePolicy {
    fn default() -> Self {
        Self {
            decision_record_limit: 32,
            expectation_limit: 8,
            expression: ExpressionPolicy::default(),
        }
    }
}

impl ExecutivePolicy {
    pub fn validate(self) -> Result<(), ExecutivePolicyError> {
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
        self.expression.validate()?;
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
