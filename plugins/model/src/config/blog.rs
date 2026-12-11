// SPDX-License-Identifier: GPL-3.0-only
//! 创作能力（博客 `blog_*` / QQ 空间 `qzone_*`）的宿主配置。
//!
//! 两组都默认关闭：发布是把内容送到公开页面，部署者要明确打开。
//! 博客令牌只从环境变量读——`bot.conf.toml` 是提交进仓库的文件，不能放凭据。

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// `[blog]`：主人的博客（yunshen.life）创作后端。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct BlogConfig {
    /// 是否安装博客后端。关闭时 `blog_*` 工具仍在 schema 里，调用会明确报「没开启」。
    enabled: bool,
    /// 站点根地址，例如 `https://yunshen.life`（不要带末尾斜杠）。
    base_url: String,
    /// 创作令牌所在的环境变量名。令牌值不写进配置文件。
    token_env: String,
    /// 单次 HTTP 超时。
    request_timeout_ms: u64,
    /// 一条内容最多几张图（与博客说说九宫格上限一致）。
    max_images: usize,
    /// 每天最多发几条说说。
    max_moments_per_day: u32,
    /// 每天最多建几篇草稿。
    max_articles_per_day: u32,
    /// 每天最多投几条摘抄。
    max_quotes_per_day: u32,
}

impl Default for BlogConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "https://yunshen.life".to_string(),
            token_env: "YUNSHEN_BLOG_WRITER_TOKEN".to_string(),
            request_timeout_ms: 15_000,
            max_images: 9,
            max_moments_per_day: 5,
            max_articles_per_day: 2,
            max_quotes_per_day: 5,
        }
    }
}

impl BlogConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn token_env(&self) -> &str {
        &self.token_env
    }

    /// 超时夹在 1–60 秒：太短会把正常上传当失败，太长会让一个回合卡死。
    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms.clamp(1_000, 60_000))
    }

    /// 图片张数夹在 1–9：博客说说的硬上限是 9。
    pub fn max_images(&self) -> usize {
        self.max_images.clamp(1, 9)
    }

    /// 每天额度：0 表示不许发这一类。上限再往上夹到 20，防止抄错配置变成刷屏。
    pub fn max_moments_per_day(&self) -> u32 {
        self.max_moments_per_day.min(20)
    }

    pub fn max_articles_per_day(&self) -> u32 {
        self.max_articles_per_day.min(20)
    }

    pub fn max_quotes_per_day(&self) -> u32 {
        self.max_quotes_per_day.min(20)
    }
}

/// `[qzone]`：QQ 空间说说（NapCat `send_qzone_msg`）。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct QzoneConfig {
    /// 是否允许发 QQ 空间说说。
    enabled: bool,
    /// 查看权限：1 所有人 / 4 好友 / 16 部分好友 / 64 仅自己 / 128 部分好友不可见。
    /// 机器人侧只支持 1、4、64（16/128 需要 `target_uins`，这里没有名单可填）。
    ugc_right: u8,
    /// 每天最多发几条。
    max_per_day: u32,
}

impl Default for QzoneConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ugc_right: 1,
            max_per_day: 3,
        }
    }
}

impl QzoneConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn ugc_right(&self) -> u8 {
        self.ugc_right
    }

    /// 每天额度：0 表示不许发。
    pub fn max_per_day(&self) -> u32 {
        self.max_per_day.min(20)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off() {
        let blog = BlogConfig::default();
        assert!(!blog.enabled());
        assert_eq!(blog.base_url(), "https://yunshen.life");
        assert_eq!(blog.token_env(), "YUNSHEN_BLOG_WRITER_TOKEN");
        assert!(!QzoneConfig::default().enabled());
    }

    /// 变异：把 clamp 的上界改成 99 ⇒ 超时断言红。一个回合里上传一张大图
    /// 本来就可能慢，超过 60 秒只会把整轮对话卡住。
    #[test]
    fn clamps_are_bounded() {
        let blog = BlogConfig {
            request_timeout_ms: 600_000,
            max_images: 20,
            ..Default::default()
        };
        assert_eq!(blog.request_timeout(), Duration::from_secs(60));
        assert_eq!(blog.max_images(), 9);
        let blog = BlogConfig {
            request_timeout_ms: 1,
            max_images: 0,
            ..Default::default()
        };
        assert_eq!(blog.request_timeout(), Duration::from_secs(1));
        assert_eq!(blog.max_images(), 1);
        let qzone = QzoneConfig {
            max_per_day: 999,
            ..Default::default()
        };
        assert_eq!(qzone.max_per_day(), 20);
    }

    /// 配置是 TOML 反序列化的：写错的键名要退化成默认值而不是拒绝启动
    /// （与仓库其他段一致，未知键只在启动时告警）。
    #[test]
    fn empty_section_uses_defaults() {
        let blog: BlogConfig = kovi::toml::from_str("").expect("空段应可解析");
        assert_eq!(blog, BlogConfig::default());
        let qzone: QzoneConfig = kovi::toml::from_str("ugc_right = 64").expect("应可解析");
        assert_eq!(qzone.ugc_right(), 64);
        assert!(!qzone.enabled());
    }
}
