use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Minecraft 具身后端（Node + mineflayer sidecar）的配置。
///
/// 默认关闭：sidecar 没跑时打开这个开关，只会让 `mc_bot_*` 工具每次调用都
/// 返回连接错误。sidecar 只监听回环地址，它的 token 是控制面凭据，不要
/// 把它暴露到公网。
///
/// token 的解析顺序：环境变量（`token_env`）→ 文件（`token_file`）。
/// 文件为空时回退到 `$HOME/.mc-agent/api-token`（sidecar 首次启动生成，0600）。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct MinecraftConfig {
    /// 是否启用 MC 具身后端。
    enabled: bool,
    /// sidecar 的 HTTP 地址。只应指向回环地址。
    agent_url: String,
    /// token 的环境变量名（优先于文件）。
    token_env: String,
    /// token 文件；空字符串表示用 `$HOME/.mc-agent/api-token`。
    token_file: String,
    /// 单次 HTTP 调用超时。
    request_timeout_ms: u64,
    /// 主人在游戏里的名字；用来区分「主人让我做事」和「路人搭话」。
    /// 留空时任何游戏内请求都只回话、不动手。
    owner_name: String,
}

impl Default for MinecraftConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            agent_url: "http://127.0.0.1:6097".to_string(),
            token_env: "MC_AGENT_TOKEN".to_string(),
            token_file: String::new(),
            request_timeout_ms: 180_000,
            owner_name: String::new(),
        }
    }
}

impl MinecraftConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn agent_url(&self) -> &str {
        &self.agent_url
    }

    pub fn token_env(&self) -> &str {
        &self.token_env
    }

    pub fn token_file(&self) -> &str {
        &self.token_file
    }

    /// 主人在游戏里的名字（和 sidecar 的 `MC_OWNER_NAME` 是同一个）。
    pub fn owner_name(&self) -> &str {
        &self.owner_name
    }

    /// 超时夹在 500 ms–60 s：太短会把正常寻路当失败，太长会让一轮工具
    /// 调用卡死整个回合。
    pub fn request_timeout(&self) -> Duration {
        // 熔炼/挖通道/钓鱼是分钟级的动作；上限放到 10 分钟，默认 3 分钟，
        // 真正的单次预算在 surf::tools 里按动作给（最长 115 秒）。
        Duration::from_millis(self.request_timeout_ms.clamp(500, 600_000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_and_point_at_loopback() {
        let cfg = MinecraftConfig::default();
        assert!(!cfg.enabled(), "MC 具身后端默认必须关闭");
        assert_eq!(cfg.agent_url(), "http://127.0.0.1:6097");
        assert_eq!(cfg.token_env(), "MC_AGENT_TOKEN");
        assert_eq!(cfg.token_file(), "");
        assert_eq!(cfg.request_timeout(), Duration::from_millis(180_000));
    }

    #[test]
    fn parses_overrides_and_clamps_timeout() {
        let cfg: MinecraftConfig = kovi::toml::from_str(
            r#"
            enabled = true
            agent_url = "http://127.0.0.1:7000"
            request_timeout_ms = 1
            "#,
        )
        .expect("minecraft 配置应可解析");
        assert!(cfg.enabled());
        assert_eq!(cfg.agent_url(), "http://127.0.0.1:7000");
        assert_eq!(cfg.request_timeout(), Duration::from_millis(500));
    }
}
