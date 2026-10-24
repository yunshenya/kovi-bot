//! 私聊 / 群聊每轮气泡上限的默认值。
//!
//! # 为什么单独拎出来
//!
//! `core_model::MAX_CORE_BUBBLES` 原来是一份硬编码的 `const = 3`，私聊群聊共用。
//! 私聊里那一句「一条能说清的事不要拆成两条」又把模型压到几乎只发 1~2 条，
//! 于是私聊的多气泡形态（先接住情绪、再补自己的事、再吐槽一句）一直发不出来。
//!
//! 这里把**未明确要求条数时**的每轮上限做成可配：私聊默认 5、群聊默认 3。
//! 群聊默认仍是 3，群聊行为不变；用户明确要求 N 条的旧逻辑（受
//! `MAX_DELIVERABLE_BUBBLES_PER_TURN` 封顶）也不受这里影响——这两条都不走本表。
//!
//! # 取值范围
//!
//! 上下限都对着 Core 的可发送批次（`yunxi_core::REQUESTED_MESSAGE_COUNT_RANGE`
//! 的上界）。低于 1 等于「永远只发一条」，高于可发送上限等于「写出来也发不出去」，
//! 两者都在 [`Self::validate`] 里拒收。

use serde::{Deserialize, Serialize};

/// 气泡上限的默认值（未明确要求条数时）。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct BubbleShapeConfig {
    /// 私聊每轮默认上限。默认 5：先接住、再补自己的事、再吐槽一句这种形态要发得出来。
    private_default_max: u8,
    /// 群聊每轮默认上限。默认 3：群聊行为不变。
    group_default_max: u8,
}

impl BubbleShapeConfig {
    /// 私聊每轮默认上限。
    #[must_use]
    pub fn private_default_max(&self) -> usize {
        usize::from(self.private_default_max)
    }

    /// 群聊每轮默认上限。
    #[must_use]
    pub fn group_default_max(&self) -> usize {
        usize::from(self.group_default_max)
    }

    /// 校验：两边都要落在 `[1, MAX_DELIVERABLE_BUBBLES_PER_TURN]` 之间。
    pub fn validate(&self) -> anyhow::Result<()> {
        let ceiling = *yunxi_core::REQUESTED_MESSAGE_COUNT_RANGE.end();
        if !(1..=ceiling).contains(&self.private_default_max) {
            return Err(anyhow::anyhow!(
                "bubble_shape.private_default_max 必须在 1 到 {ceiling} 之间（当前 {}）",
                self.private_default_max
            ));
        }
        if !(1..=ceiling).contains(&self.group_default_max) {
            return Err(anyhow::anyhow!(
                "bubble_shape.group_default_max 必须在 1 到 {ceiling} 之间（当前 {}）",
                self.group_default_max
            ));
        }
        Ok(())
    }
}

impl Default for BubbleShapeConfig {
    fn default() -> Self {
        Self {
            private_default_max: 5,
            // 群聊保持原 MAX_CORE_BUBBLES 的取值，群聊行为不变。
            group_default_max: 3,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BubbleShapeConfig;

    #[test]
    fn defaults_keep_group_at_three_and_lift_private_to_five() {
        let config = BubbleShapeConfig::default();
        assert_eq!(config.private_default_max(), 5);
        assert_eq!(config.group_default_max(), 3);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn zero_or_over_ceiling_is_rejected() {
        let zero_private = BubbleShapeConfig {
            private_default_max: 0,
            ..BubbleShapeConfig::default()
        };
        assert!(zero_private.validate().is_err());

        let over_ceiling = BubbleShapeConfig {
            private_default_max: u8::MAX,
            ..BubbleShapeConfig::default()
        };
        assert!(over_ceiling.validate().is_err());

        let zero_group = BubbleShapeConfig {
            group_default_max: 0,
            ..BubbleShapeConfig::default()
        };
        assert!(zero_group.validate().is_err());
    }

    #[test]
    fn explicit_counts_are_independent_of_this_table() {
        // 这张表只决定「未明确要求条数」时的默认上限；用户明确要求 N 条仍由
        // MAX_DELIVERABLE_BUBBLES_PER_TURN 封顶，不经过这里。
        let config = BubbleShapeConfig {
            private_default_max: 1,
            group_default_max: 1,
        };
        assert!(config.validate().is_ok());
    }
}
