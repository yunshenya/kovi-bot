// SPDX-License-Identifier: GPL-3.0-only
//! 抖音续火花（sidecar）的配置。
//!
//! 默认关闭：sidecar 没跑时打开这个开关，只会让每天的续火花任务在日志里
//! 报连接失败，不会影响 QQ 这边。
//!
//! 和 `[minecraft]` 一样，sidecar 只监听回环地址；它的 token 是控制面凭据，
//! 不要把它暴露到公网。token 的解析顺序：环境变量（`token_env`）→ 文件
//! （`token_file`）→ `$HOME/.douyin-spark-agent/api-token`。

use std::time::Duration;

use serde::{Deserialize, Serialize};
use surf::spark;

/// 一次发送最多等多久。浏览器要开关标签页、等输入框，比纯 HTTP 慢得多。
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 300_000;
/// 补跑窗口最多到 12 小时：再长就会跨进第二天的窗口，语义会打架。
const MAX_CATCH_UP_MINUTES: u32 = 720;
/// 重试间隔最多 3 小时。
const MAX_RETRY_MINUTES: u32 = 180;

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct DouyinSparkConfig {
    /// 是否启用每日续火花。
    enabled: bool,
    /// sidecar 的 HTTP 地址。只接受回环地址。
    agent_url: String,
    /// token 的环境变量名（优先于文件）。
    token_env: String,
    /// token 文件；空字符串表示用 `$HOME/.douyin-spark-agent/api-token`。
    token_file: String,
    /// 单次 HTTP 调用超时。
    request_timeout_ms: u64,
    /// 每天几点发（Asia/Shanghai），格式 `HH:MM`。
    send_hhmm: String,
    /// 要续火花的会话显示名（备注优先）。最多 20 个。
    targets: Vec<String>,
    /// 模型不可用时的兜底文案池；支持 `{name}` / `{days}` / `{date}`。
    templates: Vec<String>,
    /// 在发送时刻之后随机延后多少分钟（只延后，不提前）。
    jitter_minutes: u32,
    /// 错过发送时刻后还能补跑多久。
    catch_up_minutes: u32,
    /// 失败后隔多久重试一次。
    retry_minutes: u32,
    /// 是否让模型按人格写当天那句话；关掉就只用模板池。
    model_text: bool,
}

impl Default for DouyinSparkConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            agent_url: "http://127.0.0.1:6096".to_string(),
            token_env: "DY_SPARK_TOKEN".to_string(),
            token_file: String::new(),
            request_timeout_ms: 120_000,
            send_hhmm: spark::DEFAULT_HHMM.to_string(),
            targets: Vec::new(),
            templates: Vec::new(),
            jitter_minutes: 30,
            catch_up_minutes: 120,
            retry_minutes: 45,
            model_text: true,
        }
    }
}

impl DouyinSparkConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// sidecar 的基地址（去掉结尾的 `/`，拼接路径时不会出现 `//`）。
    pub fn agent_base(&self) -> &str {
        self.agent_url.trim().trim_end_matches('/')
    }

    pub fn token_env(&self) -> &str {
        &self.token_env
    }

    pub fn token_file(&self) -> &str {
        &self.token_file
    }

    /// 超时夹在 1–300 秒：太短会把正常的浏览器启动判成失败，太长会让
    /// 后台回合卡住一整天。
    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(
            self.request_timeout_ms
                .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
        )
    }

    /// `"22:00"` → `(22, 0, "22:00")`。非法值回落到默认值（校验会先拦下）。
    pub fn send_time(&self) -> (u32, u32, String) {
        spark::parse_hhmm(&self.send_hhmm)
    }

    /// 去掉空白与重复后的目标列表。配置里写了空串不该变成一个"发不出去的会话"。
    pub fn targets(&self) -> Vec<String> {
        let mut seen = Vec::new();
        for raw in &self.targets {
            let name = raw.trim();
            if name.is_empty() || seen.iter().any(|existing: &String| existing == name) {
                continue;
            }
            seen.push(name.to_string());
        }
        seen
    }

    pub fn templates(&self) -> &[String] {
        &self.templates
    }

    pub fn jitter_minutes(&self) -> u32 {
        self.jitter_minutes.min(spark::MAX_JITTER_MINUTES)
    }

    pub fn catch_up(&self) -> Duration {
        Duration::from_secs(u64::from(self.catch_up_minutes.min(MAX_CATCH_UP_MINUTES)) * 60)
    }

    pub fn retry(&self) -> Duration {
        Duration::from_secs(u64::from(self.retry_minutes.min(MAX_RETRY_MINUTES)) * 60)
    }

    pub fn model_text(&self) -> bool {
        self.model_text
    }

    /// 启动前校验。**只在启用时**校验：一个没启用的段写错，不该让整个机器人
    /// 起不来。反过来，打开之后配错必须当场说出来——这个功能出错的方式是
    /// 「一天没发」，静默失败要等到火花断了才发现。
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let url = url::Url::parse(self.agent_url.trim())
            .map_err(|error| anyhow::anyhow!("[douyin_spark].agent_url 不是合法 URL: {error}"))?;
        if url.scheme() != "http" {
            anyhow::bail!("[douyin_spark].agent_url 只接受 http://（sidecar 走回环，不需要 TLS）");
        }
        let host = url.host_str().unwrap_or_default();
        if !matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]") {
            anyhow::bail!(
                "[douyin_spark].agent_url 只允许回环地址（127.0.0.1 / localhost / ::1），\
                 当前是 {host}：token 发到别的机器等于把控制面交出去"
            );
        }
        if url.port().is_none() {
            anyhow::bail!("[douyin_spark].agent_url 缺少端口");
        }
        if !valid_hhmm(&self.send_hhmm) {
            anyhow::bail!(
                "[douyin_spark].send_hhmm 必须是 HH:MM（00:00–23:59），当前是 {:?}",
                self.send_hhmm
            );
        }
        if self.jitter_minutes > spark::MAX_JITTER_MINUTES {
            anyhow::bail!(
                "[douyin_spark].jitter_minutes 最多 {}，当前是 {}",
                spark::MAX_JITTER_MINUTES,
                self.jitter_minutes
            );
        }
        if self.catch_up_minutes > MAX_CATCH_UP_MINUTES {
            anyhow::bail!(
                "[douyin_spark].catch_up_minutes 最多 {MAX_CATCH_UP_MINUTES}，当前是 {}",
                self.catch_up_minutes
            );
        }
        if self.retry_minutes > MAX_RETRY_MINUTES {
            anyhow::bail!(
                "[douyin_spark].retry_minutes 最多 {MAX_RETRY_MINUTES}，当前是 {}",
                self.retry_minutes
            );
        }
        let targets = self.targets();
        if targets.len() > spark::MAX_TARGETS {
            anyhow::bail!(
                "[douyin_spark].targets 最多 {} 个，当前是 {}",
                spark::MAX_TARGETS,
                targets.len()
            );
        }
        for name in &targets {
            if name.chars().count() > 64 {
                anyhow::bail!("[douyin_spark].targets 里的会话名超过 64 字：{name}");
            }
            if name.chars().any(char::is_control) {
                anyhow::bail!("[douyin_spark].targets 里的会话名含控制字符：{name:?}");
            }
        }
        let (_, dropped) = spark::normalize_templates(&self.templates);
        if let Some(reason) = dropped.first() {
            anyhow::bail!("[douyin_spark].templates 不合法：{reason}");
        }
        Ok(())
    }
}

/// `HH:MM`，小时允许一位（`7:05`）。和 [`spark::parse_hhmm`] 的接受范围一致。
fn valid_hhmm(value: &str) -> bool {
    let mut parts = value.trim().split(':');
    let (Some(hh), Some(mm), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if hh.is_empty() || hh.len() > 2 || mm.len() != 2 {
        return false;
    }
    let (Ok(hh), Ok(mm)) = (hh.parse::<u32>(), mm.parse::<u32>()) else {
        return false;
    };
    hh <= 23 && mm <= 59
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_and_point_at_loopback() {
        let cfg = DouyinSparkConfig::default();
        assert!(!cfg.enabled(), "续火花默认必须关闭");
        assert_eq!(cfg.agent_base(), "http://127.0.0.1:6096");
        assert_eq!(cfg.token_env(), "DY_SPARK_TOKEN");
        assert_eq!(cfg.send_time(), (22, 0, "22:00".to_string()));
        assert!(cfg.targets().is_empty());
        assert_eq!(cfg.request_timeout(), Duration::from_millis(120_000));
        cfg.validate().expect("默认配置必须合法");
    }

    #[test]
    fn parses_overrides_and_clamps_timeout() {
        let cfg: DouyinSparkConfig = kovi::toml::from_str(
            r#"
            enabled = true
            agent_url = "http://127.0.0.1:7000/"
            send_hhmm = "7:05"
            targets = [" 小明 ", "", "小明"]
            request_timeout_ms = 1
            "#,
        )
        .expect("douyin_spark 配置应可解析");
        assert!(cfg.enabled());
        assert_eq!(cfg.agent_base(), "http://127.0.0.1:7000");
        assert_eq!(cfg.send_time(), (7, 5, "07:05".to_string()));
        assert_eq!(cfg.targets(), vec!["小明".to_string()]);
        assert_eq!(cfg.request_timeout(), Duration::from_millis(MIN_TIMEOUT_MS));
    }

    #[test]
    fn disabled_section_does_not_block_startup() {
        // 没启用的段写错，不该让整个机器人起不来；打开之后才严格。
        let cfg = DouyinSparkConfig {
            enabled: false,
            agent_url: "不是 URL".to_string(),
            send_hhmm: "25:99".to_string(),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok(), "关闭时不该拦启动");
    }

    #[test]
    fn rejects_non_loopback_agents() {
        let cfg = DouyinSparkConfig {
            enabled: true,
            agent_url: "http://192.168.1.10:6096".to_string(),
            ..Default::default()
        };
        let error = cfg.validate().expect_err("非回环地址必须拒绝");
        assert!(error.to_string().contains("回环"), "{error}");
    }

    #[test]
    fn rejects_bad_send_time() {
        for bad in ["25:00", "22:00:00", "22:60", ""] {
            let cfg = DouyinSparkConfig {
                enabled: true,
                send_hhmm: bad.to_string(),
                ..Default::default()
            };
            assert!(cfg.validate().is_err(), "{bad} 应当被拒绝");
        }
        let ok = DouyinSparkConfig {
            enabled: true,
            send_hhmm: "7:05".to_string(),
            ..Default::default()
        };
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn rejects_too_many_targets() {
        let cfg = DouyinSparkConfig {
            enabled: true,
            targets: (0..=spark::MAX_TARGETS)
                .map(|index| format!("好友{index}"))
                .collect(),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_absurd_windows() {
        for cfg in [
            DouyinSparkConfig {
                enabled: true,
                jitter_minutes: spark::MAX_JITTER_MINUTES + 1,
                ..Default::default()
            },
            DouyinSparkConfig {
                enabled: true,
                catch_up_minutes: MAX_CATCH_UP_MINUTES + 1,
                ..Default::default()
            },
            DouyinSparkConfig {
                enabled: true,
                retry_minutes: MAX_RETRY_MINUTES + 1,
                ..Default::default()
            },
        ] {
            assert!(cfg.validate().is_err());
        }
    }

    #[test]
    fn rejects_overlong_template() {
        let cfg = DouyinSparkConfig {
            enabled: true,
            templates: vec!["字".repeat(spark::MAX_TEMPLATE_CHARS + 1)],
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }
}
