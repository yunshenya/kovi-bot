// SPDX-License-Identifier: GPL-3.0-only
//! 威胁情报查询（`threat_lookup`）的配置。
//!
//! 默认关闭：查询会把指标发到第三方（VirusTotal / abuse.ch / NIST / CISA），
//! 部署者要先确认这些服务的地区、保留与训练政策。
//!
//! 凭据只从环境变量读：`bot.conf.toml` 是提交进仓库的文件，不能放 key。

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// `threat_lookup` 的宿主配置。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ThreatIntelConfig {
    /// 是否启用查询后端。关闭时工具仍在 schema 里，但调用会明确报「未开启」。
    enabled: bool,
    /// VirusTotal API key 的环境变量名。
    virustotal_key_env: String,
    /// abuse.ch（URLhaus / ThreatFox / MalwareBazaar）Auth-Key 的环境变量名。
    abusech_key_env: String,
    /// NVD API key 的环境变量名；留空或读不到时按无 key 的低配额档走。
    nvd_key_env: String,
    /// 单次上游请求超时。
    request_timeout_ms: u64,
}

impl Default for ThreatIntelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            virustotal_key_env: "VT_API_KEY".to_string(),
            abusech_key_env: "ABUSECH_AUTH_KEY".to_string(),
            nvd_key_env: "NVD_API_KEY".to_string(),
            request_timeout_ms: 8_000,
        }
    }
}

impl ThreatIntelConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn virustotal_key_env(&self) -> &str {
        &self.virustotal_key_env
    }

    pub fn abusech_key_env(&self) -> &str {
        &self.abusech_key_env
    }

    pub fn nvd_key_env(&self) -> &str {
        &self.nvd_key_env
    }

    /// 超时夹在 1–30 秒：太短会把正常查询当失败，太长会让一个回合卡在
    /// 三个串行上游上。
    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms.clamp(1_000, 30_000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_and_read_keys_from_env_names() {
        let config = ThreatIntelConfig::default();
        assert!(!config.enabled(), "默认必须是关闭的");
        assert_eq!(config.virustotal_key_env(), "VT_API_KEY");
        assert_eq!(config.abusech_key_env(), "ABUSECH_AUTH_KEY");
        assert_eq!(config.nvd_key_env(), "NVD_API_KEY");
        assert_eq!(config.request_timeout(), Duration::from_millis(8_000));
    }

    /// 变异：去掉 clamp 的上界 ⇒ 300_000 那条红。
    #[test]
    fn request_timeout_is_clamped() {
        let lower = ThreatIntelConfig {
            request_timeout_ms: 1,
            ..ThreatIntelConfig::default()
        };
        assert_eq!(lower.request_timeout(), Duration::from_secs(1));
        let upper = ThreatIntelConfig {
            request_timeout_ms: 300_000,
            ..ThreatIntelConfig::default()
        };
        assert_eq!(upper.request_timeout(), Duration::from_secs(30));
    }

    /// 缺省段（旧配置里没有 `[threat_intel]`）必须能反序列化出关闭状态，
    /// 否则升级后老配置会直接加载失败。
    #[test]
    fn missing_section_deserializes_to_default() {
        let config: ThreatIntelConfig = toml_edit::de::from_str("").unwrap();
        assert_eq!(config, ThreatIntelConfig::default());
    }
}
