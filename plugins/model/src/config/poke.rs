//! QQ 戳一戳的醒来策略。
//!
//! 没有总开关。平台送来的戳一戳按 [`PokeStrategy`] 处理；没送来时这一节不产生任何事件。

use serde::{Deserialize, Serialize};

/// 戳了她一下之后，要不要为这件事开一轮回复。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PokeStrategy {
    /// 立刻当作一下轻触碰开一轮回复。不是命令，她可以短短应一声，也可以不说。
    Immediate,
    /// 记下，并进下一条消息或回合，不单独开回复。
    ///
    /// 群里连戳很常见。默认不为此另开一轮；想让她马上应一声再改 immediate。
    #[default]
    Coalesce,
    /// 只记进知觉（工作记忆里能看见），不回复。
    Quiet,
}

impl PokeStrategy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Immediate => "immediate",
            Self::Coalesce => "coalesce",
            Self::Quiet => "quiet",
        }
    }
}

/// 戳一戳醒来策略。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct PokeConfig {
    /// 醒来策略：`immediate` / `coalesce` / `quiet`。
    strategy: PokeStrategy,
    /// `coalesce` 时一条戳一戳最多保留多久（秒）。超时还没并进下一条就丢掉，不另开回复。
    fold_ttl_secs: u64,
}

impl Default for PokeConfig {
    fn default() -> Self {
        Self {
            strategy: PokeStrategy::Coalesce,
            fold_ttl_secs: 180,
        }
    }
}

impl PokeConfig {
    #[must_use]
    pub fn strategy(&self) -> PokeStrategy {
        self.strategy
    }

    #[must_use]
    pub fn fold_ttl_secs(&self) -> u64 {
        self.fold_ttl_secs
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1..=3_600).contains(&self.fold_ttl_secs) {
            return Err(anyhow::anyhow!(
                "poke.fold_ttl_secs 必须在 1 到 3600 之间（当前 {}）",
                self.fold_ttl_secs
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{PokeConfig, PokeStrategy};

    #[test]
    fn default_is_coalesce_and_valid() {
        let config = PokeConfig::default();
        assert_eq!(config.strategy(), PokeStrategy::Coalesce);
        assert_eq!(config.fold_ttl_secs(), 180);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn strategy_names_are_the_config_spellings() {
        for (strategy, name) in [
            (PokeStrategy::Immediate, "immediate"),
            (PokeStrategy::Coalesce, "coalesce"),
            (PokeStrategy::Quiet, "quiet"),
        ] {
            assert_eq!(strategy.as_str(), name);
            let encoded = kovi::toml::to_string(&PokeConfig {
                strategy,
                fold_ttl_secs: 180,
            })
            .expect("serialize");
            assert!(
                encoded.contains(&format!("strategy = \"{name}\"")),
                "{encoded}"
            );
            let decoded: PokeConfig = kovi::toml::from_str(&encoded).expect("round trip");
            assert_eq!(decoded.strategy(), strategy);
        }
    }

    #[test]
    fn unknown_strategy_is_rejected() {
        let error = kovi::toml::from_str::<PokeConfig>("strategy = \"sometimes\"\n")
            .expect_err("未知策略不能静默落成默认");
        let message = error.to_string();
        assert!(
            message.contains("strategy") || message.contains("sometimes"),
            "{message}"
        );
    }

    #[test]
    fn fold_ttl_outside_the_window_is_rejected() {
        let zero = PokeConfig {
            fold_ttl_secs: 0,
            ..PokeConfig::default()
        };
        assert!(zero.validate().is_err());
        let too_long = PokeConfig {
            fold_ttl_secs: 3_601,
            ..PokeConfig::default()
        };
        assert!(too_long.validate().is_err());
    }
}
