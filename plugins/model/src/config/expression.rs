//! 表达判定的运维面旋钮。
//!
//! **默认值不是这里写的，是从 Core 那套判据表里读出来的。** 每一条的 `Default`
//! 都直接取 `yunxi_core::CognitiveParameters::default()` 的对应字段：这样"配置默认
//! 值"与"Core 默认值"之间不存在第二份数字，也就不可能漂开——以前那种"配置默认值
//! 赢了、代码常量看着还是原值"的坑，从结构上就没有了。
//!
//! 只暴露**真正决定行为方向**的那几个阈值（门槛、旁听上限、预期压力）。权重表、
//! 相关性表、情绪折算这类内部刻度留在 Core：它们是一整套互相配平的数，单独拧一个
//! 只会让别的刻度失去意义。

use serde::{Deserialize, Serialize};
use yunxi_core::CognitiveParameters;

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ExpressionConfig {
    /// 表达冲动门槛：低于它就算"她压根没想说什么"。
    expression_threshold: f32,
    /// 旁听（不是冲她来的）时的冲动上限：低于它归为"这条不是给她的"。
    ambient_impulse_ceiling: f32,
    /// 每一条尚未结算的预期贡献多少"未闭合"感。
    expectation_pressure_gain: f32,
    /// 预期最多能把"未闭合"抬到多高。
    expectation_pressure_ceiling: f32,
    /// 社交电量低于它时，不紧急的事缓一缓而不是硬说。
    low_energy_floor: f32,
}

impl Default for ExpressionConfig {
    fn default() -> Self {
        let core = CognitiveParameters::default();
        Self {
            expression_threshold: core.expression_threshold,
            ambient_impulse_ceiling: core.ambient_impulse_ceiling,
            expectation_pressure_gain: core.expectation_pressure_gain,
            expectation_pressure_ceiling: core.expectation_pressure_ceiling,
            low_energy_floor: core.low_energy_floor,
        }
    }
}

impl ExpressionConfig {
    /// 把配置覆盖到一份判据表上。没配到的字段保持原值。
    #[must_use]
    pub(crate) fn apply(&self, parameters: CognitiveParameters) -> CognitiveParameters {
        CognitiveParameters {
            expression_threshold: self.expression_threshold,
            ambient_impulse_ceiling: self.ambient_impulse_ceiling,
            expectation_pressure_gain: self.expectation_pressure_gain,
            expectation_pressure_ceiling: self.expectation_pressure_ceiling,
            low_energy_floor: self.low_energy_floor,
            ..parameters
        }
    }

    /// 判据合规性：**交给 Core 判**（`CognitiveParameters::validate`）。
    ///
    /// 上下界只有一份（Core 那套），这里不复制任何数字；配置面板写进来的候选
    /// 配置因此与代码本身用同一把尺子。
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        self.apply(CognitiveParameters::default())
            .validate()
            .map_err(|error| anyhow::anyhow!("expression 配置不合法：{error}"))
    }

    #[cfg(test)]
    pub(crate) const fn expression_threshold(&self) -> f32 {
        self.expression_threshold
    }
}

#[cfg(test)]
mod tests {
    use super::ExpressionConfig;
    use yunxi_core::CognitiveParameters;

    /// **配置默认值 = Core 默认值**（同一个来源，不是两份抄来的数字）。
    #[test]
    fn defaults_come_from_the_core_table() {
        let applied = ExpressionConfig::default().apply(CognitiveParameters::default());
        assert_eq!(applied, CognitiveParameters::default());
        assert!(ExpressionConfig::default().validate().is_ok());
    }

    /// 一个越界值会被**Core 的**校验挡下（上下界不在这个模块里）。
    #[test]
    fn an_out_of_range_threshold_is_rejected_by_the_core_validator() {
        let config = ExpressionConfig {
            expression_threshold: 1.5,
            ..ExpressionConfig::default()
        };
        assert!(config.validate().is_err());
        assert!(
            (config.expression_threshold() - 1.5).abs() < f32::EPSILON,
            "配置本身记下了候选值，是校验挡住了它"
        );
    }
}
