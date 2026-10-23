//! 高风险 QQ 动作的单次同意窗口。
//!
//! 缺省与 `docs/consent-ttl-actions.md` 一致。没写这些键时用缺省，不改变
//! `bot.conf.override.toml` 的合并方式。

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// 主人单次同意的有效期。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct ConsentConfig {
    /// `group.message.send` 的单次确认窗（秒）。
    group_message_ttl_secs: u64,
    /// `private.message.send` 的单次确认窗（秒）。
    private_message_ttl_secs: u64,
    /// `call.start` 的单次确认窗（秒）。
    call_ttl_secs: u64,
}

impl Default for ConsentConfig {
    fn default() -> Self {
        Self {
            group_message_ttl_secs: 10 * 60,
            private_message_ttl_secs: 10 * 60,
            call_ttl_secs: 5 * 60,
        }
    }
}

impl ConsentConfig {
    #[must_use]
    pub const fn group_message_ttl_secs(&self) -> u64 {
        self.group_message_ttl_secs
    }

    #[must_use]
    pub const fn private_message_ttl_secs(&self) -> u64 {
        self.private_message_ttl_secs
    }

    #[must_use]
    pub const fn call_ttl_secs(&self) -> u64 {
        self.call_ttl_secs
    }

    #[must_use]
    pub const fn group_message_ttl(&self) -> Duration {
        Duration::from_secs(self.group_message_ttl_secs)
    }

    #[must_use]
    pub const fn private_message_ttl(&self) -> Duration {
        Duration::from_secs(self.private_message_ttl_secs)
    }

    #[must_use]
    pub const fn call_ttl(&self) -> Duration {
        Duration::from_secs(self.call_ttl_secs)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        for (name, value) in [
            (
                "consent.group_message_ttl_secs",
                self.group_message_ttl_secs,
            ),
            (
                "consent.private_message_ttl_secs",
                self.private_message_ttl_secs,
            ),
            ("consent.call_ttl_secs", self.call_ttl_secs),
        ] {
            if !(30..=3_600).contains(&value) {
                return Err(anyhow::anyhow!("{name} 必须在 30 到 3600 秒之间"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ConsentConfig;

    #[test]
    fn defaults_match_the_spec() {
        let config = ConsentConfig::default();
        assert_eq!(config.group_message_ttl_secs(), 600);
        assert_eq!(config.private_message_ttl_secs(), 600);
        assert_eq!(config.call_ttl_secs(), 300);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn omitted_keys_keep_the_defaults() {
        let config: ConsentConfig =
            kovi::toml::from_str("call_ttl_secs = 300\n").expect("只写一个键也应能解析");
        assert_eq!(config.group_message_ttl_secs(), 600);
        assert_eq!(config.private_message_ttl_secs(), 600);
        assert_eq!(config.call_ttl_secs(), 300);
    }

    #[test]
    fn zero_does_not_disable_the_gate() {
        let config = ConsentConfig {
            group_message_ttl_secs: 0,
            ..ConsentConfig::default()
        };
        assert!(config.validate().is_err());
    }
}
