//! 认知节拍与证据判据的运维面旋钮。
//!
//! 两块内容，都属于"她不说话的时候怎么运转"：
//!
//! - `[cognition.ticks]`：她多久维护一次自己（快/常规/复盘/维护四拍，以及多久算
//!   安静、多久算离线）。Runtime 只按这几个数调度，跑什么由各领域自己决定。
//! - `[cognition.evidence]`：一条证据能推动多远（来源权威 × 可靠度 × 条数，再加
//!   样本阻尼）。它**同时**喂给两处：世界模型的"重复观察又确认了一次"与 mind 的
//!   巩固（belief/preference/interest 的幅度缩放）。一份表、两个读者，因此不会
//!   出现"世界模型信 0.5、她的看法信 0.3"这种同一台机器里的两套口径。
//!
//! 与 `[expression]` 同一条规矩：**默认值从 Core 读出来**，不在这里抄第二份数字。

use serde::{Deserialize, Serialize};
use yunxi_core::{ConfidenceTuning, TickTuning};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
#[serde(default)]
pub struct CognitionConfig {
    ticks: TickIntervals,
    evidence: EvidenceConfig,
}

impl CognitionConfig {
    /// 折成 Core 的节拍表。
    ///
    /// 先把秒数做成 `Duration`，再交给 `TickTuning::validate()`——周期必须递增、
    /// 两个安静阈值必须有序，这些判据只有一份（在 Core 里）。
    pub(crate) fn tick_tuning(&self) -> anyhow::Result<TickTuning> {
        let tuning = TickTuning {
            fast_interval: chrono::Duration::seconds(secs(self.ticks.fast_interval_secs)),
            normal_interval: chrono::Duration::seconds(secs(self.ticks.normal_interval_secs)),
            reflection_interval: chrono::Duration::seconds(secs(
                self.ticks.reflection_interval_secs,
            )),
            maintenance_interval: chrono::Duration::seconds(secs(
                self.ticks.maintenance_interval_secs,
            )),
            idle_after: chrono::Duration::seconds(secs(self.ticks.idle_after_secs)),
            offline_after: chrono::Duration::seconds(secs(self.ticks.offline_after_secs)),
        };
        tuning
            .validate()
            .map_err(|error| anyhow::anyhow!("cognition.ticks 配置不合法：{error}"))?;
        Ok(tuning)
    }

    #[must_use]
    pub(crate) const fn confidence_tuning(&self) -> ConfidenceTuning {
        self.evidence.to_core()
    }

    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        self.tick_tuning()?;
        self.evidence.validate()
    }

    #[cfg(test)]
    pub(crate) const fn ticks(&self) -> &TickIntervals {
        &self.ticks
    }
}

/// 秒数换成 chrono 的刻度；超过 `i64` 的配置值按上限夹住（Core 的校验随后会拒掉
/// 那些排不上序的组合）。
fn secs(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// 四拍各自隔多久，以及"多久算安静"。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct TickIntervals {
    fast_interval_secs: u64,
    normal_interval_secs: u64,
    reflection_interval_secs: u64,
    maintenance_interval_secs: u64,
    idle_after_secs: u64,
    offline_after_secs: u64,
}

impl Default for TickIntervals {
    fn default() -> Self {
        let core = TickTuning::default();
        Self {
            fast_interval_secs: core.fast_interval.num_seconds().max(0) as u64,
            normal_interval_secs: core.normal_interval.num_seconds().max(0) as u64,
            reflection_interval_secs: core.reflection_interval.num_seconds().max(0) as u64,
            maintenance_interval_secs: core.maintenance_interval.num_seconds().max(0) as u64,
            idle_after_secs: core.idle_after.num_seconds().max(0) as u64,
            offline_after_secs: core.offline_after.num_seconds().max(0) as u64,
        }
    }
}

/// 证据判据表（与 Core 的 [`ConfidenceTuning`] 同形）。
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq)]
#[serde(default)]
pub struct EvidenceConfig {
    explicit_user_info: f32,
    prediction_error: f32,
    prediction_success: f32,
    repeated_evidence: f32,
    observation: f32,
    sample_inertia: f32,
}

impl Default for EvidenceConfig {
    fn default() -> Self {
        Self::from_core(ConfidenceTuning::default())
    }
}

impl EvidenceConfig {
    const fn from_core(tuning: ConfidenceTuning) -> Self {
        Self {
            explicit_user_info: tuning.explicit_user_info,
            prediction_error: tuning.prediction_error,
            prediction_success: tuning.prediction_success,
            repeated_evidence: tuning.repeated_evidence,
            observation: tuning.observation,
            sample_inertia: tuning.sample_inertia,
        }
    }

    const fn to_core(self) -> ConfidenceTuning {
        ConfidenceTuning {
            explicit_user_info: self.explicit_user_info,
            prediction_error: self.prediction_error,
            prediction_success: self.prediction_success,
            repeated_evidence: self.repeated_evidence,
            observation: self.observation,
            sample_inertia: self.sample_inertia,
        }
    }

    /// 上下界同样交给 Core（`ConfidenceTuning::validate`）。
    fn validate(self) -> anyhow::Result<()> {
        self.to_core()
            .validate()
            .map_err(|error| anyhow::anyhow!("cognition.evidence 配置不合法：{error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{CognitionConfig, EvidenceConfig, TickIntervals};
    use yunxi_core::{ConfidenceTuning, TickTuning};

    /// **配置默认值 = Core 默认值**：两边是同一个来源，不是两份抄来的数字。
    #[test]
    fn defaults_come_from_the_core_tables() {
        let config = CognitionConfig::default();
        assert_eq!(config.tick_tuning().expect("valid"), TickTuning::default());
        assert_eq!(config.confidence_tuning(), ConfidenceTuning::default());
        assert!(config.validate().is_ok());
    }

    /// 乱的周期会被 **Core 的**校验挡下（递增关系只有一份判据）。
    #[test]
    fn unordered_intervals_are_rejected_by_the_core_validator() {
        let config = CognitionConfig {
            ticks: TickIntervals {
                fast_interval_secs: 20 * 60,
                ..TickIntervals::default()
            },
            ..CognitionConfig::default()
        };
        assert!(config.tick_tuning().is_err());
        assert!(config.ticks().fast_interval_secs == 20 * 60);
    }

    /// 证据表越界同样由 Core 判。
    #[test]
    fn out_of_range_evidence_reliability_is_rejected() {
        let config = EvidenceConfig {
            observation: 2.0,
            ..EvidenceConfig::default()
        };
        assert!(config.validate().is_err());
    }
}
