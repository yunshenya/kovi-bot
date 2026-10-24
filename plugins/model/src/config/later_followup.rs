//! "补一刀"配置：私聊里发完一轮后，过一会儿低概率再补一句。
//!
//! 见 `model::later_followup` 的执行侧。这一节默认开且保守：概率低、每小时/每日
//! 有上限、对方在窗口里说话就取消。群聊不开（群聊行为不变）。

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct LaterFollowupConfig {
    enabled: bool,
    /// 触发概率（百分比，0..=100）。默认 12：聊得起来时偶尔补一句，不至于成习惯。
    probability_percent: u8,
    /// 补发的最短延迟（秒）。默认 15：比一条气泡的停顿长，才像"过了一会儿又想到"。
    min_delay_secs: u64,
    /// 补发的最长延迟（秒）。默认 120：再久就像掉线，不如不补。
    max_delay_secs: u64,
    /// 同一会话每小时最多补几次。默认 2：补刀是偶尔的调味，不是常态。
    hourly_cap: u32,
    /// 同一会话每日最多补几次。默认 8：一天里再热的话题也不能补个没完。
    daily_cap: u32,
}

impl LaterFollowupConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn probability_percent(&self) -> u8 {
        self.probability_percent
    }

    pub fn min_delay_secs(&self) -> u64 {
        self.min_delay_secs
    }

    pub fn max_delay_secs(&self) -> u64 {
        self.max_delay_secs
    }

    pub fn hourly_cap(&self) -> u32 {
        self.hourly_cap
    }

    pub fn daily_cap(&self) -> u32 {
        self.daily_cap
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.probability_percent > 100 {
            return Err(anyhow::anyhow!(
                "later_followup.probability_percent 不得超过 100（当前 {}）",
                self.probability_percent
            ));
        }
        if self.min_delay_secs == 0 {
            return Err(anyhow::anyhow!("later_followup.min_delay_secs 必须大于 0"));
        }
        if self.min_delay_secs > self.max_delay_secs {
            return Err(anyhow::anyhow!(
                "later_followup 必须满足 min_delay_secs <= max_delay_secs（当前 {} > {}）",
                self.min_delay_secs,
                self.max_delay_secs
            ));
        }
        if self.max_delay_secs > 600 {
            return Err(anyhow::anyhow!(
                "later_followup.max_delay_secs 不得超过 600 秒（当前 {}）",
                self.max_delay_secs
            ));
        }
        if self.hourly_cap == 0 || self.daily_cap == 0 {
            return Err(anyhow::anyhow!(
                "later_followup.hourly_cap / daily_cap 必须大于 0（关掉用 enabled = false）"
            ));
        }
        if self.hourly_cap > self.daily_cap {
            return Err(anyhow::anyhow!(
                "later_followup.hourly_cap 不得超过 daily_cap（当前 {} > {}）",
                self.hourly_cap,
                self.daily_cap
            ));
        }
        Ok(())
    }
}

impl Default for LaterFollowupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            probability_percent: 12,
            min_delay_secs: 15,
            max_delay_secs: 120,
            hourly_cap: 2,
            daily_cap: 8,
        }
    }
}

impl LaterFollowupConfig {
    /// **仅供测试**：关掉补刀（"关掉 = 真的不发"要在执行侧被钉住）。
    #[cfg(test)]
    pub(crate) fn testing_disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// **仅供测试**：指定触发概率，其余走默认。
    #[cfg(test)]
    pub(crate) fn testing_probability(percent: u8) -> Self {
        Self {
            probability_percent: percent,
            ..Self::default()
        }
    }

    /// **仅供测试**：延迟窗口压到 1 秒，让到点很快、用例不拖。
    #[cfg(test)]
    pub(crate) fn testing_fast_delays() -> Self {
        Self {
            min_delay_secs: 1,
            max_delay_secs: 1,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LaterFollowupConfig;

    #[test]
    fn defaults_are_conservative_and_valid() {
        let config = LaterFollowupConfig::default();
        assert!(config.enabled());
        assert_eq!(config.probability_percent(), 12);
        assert_eq!(config.min_delay_secs(), 15);
        assert_eq!(config.max_delay_secs(), 120);
        assert_eq!(config.hourly_cap(), 2);
        assert_eq!(config.daily_cap(), 8);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn invalid_values_are_rejected() {
        let over_probability = LaterFollowupConfig {
            probability_percent: 101,
            ..LaterFollowupConfig::default()
        };
        assert!(over_probability.validate().is_err());

        let zero_min = LaterFollowupConfig {
            min_delay_secs: 0,
            ..LaterFollowupConfig::default()
        };
        assert!(zero_min.validate().is_err());

        let inverted = LaterFollowupConfig {
            min_delay_secs: 200,
            max_delay_secs: 100,
            ..LaterFollowupConfig::default()
        };
        assert!(inverted.validate().is_err());

        let too_long = LaterFollowupConfig {
            max_delay_secs: 6_000,
            ..LaterFollowupConfig::default()
        };
        assert!(too_long.validate().is_err());

        let zero_caps = LaterFollowupConfig {
            hourly_cap: 0,
            ..LaterFollowupConfig::default()
        };
        assert!(zero_caps.validate().is_err());

        let hourly_over_daily = LaterFollowupConfig {
            hourly_cap: 10,
            daily_cap: 5,
            ..LaterFollowupConfig::default()
        };
        assert!(hourly_over_daily.validate().is_err());
    }
}
