use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct VisionConfig {
    /// 视觉 Provider：auto、intrinsic、builtin 或 mcp。
    provider: String,
    /// MCP 服务名；必须对应 tools.mcp_servers 中的服务。
    mcp_server: String,
    /// MCP 服务中接收图片分析请求的工具名。
    mcp_tool: String,
    /// 视觉 Provider 单次调用超时秒数。
    timeout_secs: u64,
    /// 近期窗口配图：`auto` = 配得上视觉端点时启用；`always` / `never` 强制。
    captioning: String,
    /// 配图端点：`auto` / `host` / `builtin` / `intrinsic` / 档案 id。
    /// `host` 与 `auto` 在 `[server_config]` 可用时复用同一把 DeepSeek key，
    /// **不**把主回复改成原生视觉。
    captioning_profile: String,
    /// true = 只在开口候选时后台排队（省调用）；false = 观察到图就后台配。
    /// 本轮依赖配文时（引用图、转发里的图、这条消息自己的图）回复路径会有界等待。
    captioning_lazy: bool,
    /// 单张配图超时（毫秒）。超时 fail-soft，历史里留下 `[图片，未查看]`。
    captioning_timeout_ms: u64,
    /// 一天最多配几张图。0 = 不限制张数。
    captioning_daily_cap: u32,
    /// 每分钟最多配几张。0 = 不限速。
    captioning_rate_per_minute: u32,
    /// 后台配图队列上限，满了丢最旧的待处理项。
    captioning_queue_size: u32,
    /// 一次开口候选最多把几张近期配图叠进历史。
    captioning_max_images: u32,
    /// 近期窗口最多保留多少条入站图。
    captioning_window_images: u32,
    /// 配图正文上限（汉字）。提示词也按这个数要求模型。
    captioning_max_chars: u32,
    /// 送进配图模型前的像素上限；更大的图先缩小。
    captioning_max_pixels: u32,
    /// 是否用 OneBot `get_forward_msg` 展开转发。关掉则只留 `[转发消息]`。
    forward_expand_enabled: bool,
    /// 展开转发的超时（毫秒）。超时 fail-soft。
    forward_expand_timeout_ms: u64,
    /// 转发展开最多保留几条节点。
    forward_expand_max_nodes: u32,
    /// 转发展开写入历史的最长字符。
    forward_expand_max_chars: u32,
}

impl VisionConfig {
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// 视觉功能是否显式关闭。关闭时宿主跳过图片分析:不解析、不调用
    /// Provider、不构造"截图分析失败"错误,主模型按纯文本上下文处理。
    pub fn disabled(&self) -> bool {
        self.provider == "disabled"
    }

    pub fn mcp_server(&self) -> &str {
        &self.mcp_server
    }

    pub fn mcp_tool(&self) -> &str {
        &self.mcp_tool
    }

    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs
    }

    pub fn captioning(&self) -> &str {
        &self.captioning
    }

    pub fn captioning_profile(&self) -> &str {
        &self.captioning_profile
    }

    pub fn captioning_lazy(&self) -> bool {
        self.captioning_lazy
    }

    pub fn captioning_timeout_ms(&self) -> u64 {
        self.captioning_timeout_ms
    }

    pub fn captioning_daily_cap(&self) -> u32 {
        self.captioning_daily_cap
    }

    pub fn captioning_rate_per_minute(&self) -> u32 {
        self.captioning_rate_per_minute
    }

    pub fn captioning_queue_size(&self) -> u32 {
        self.captioning_queue_size
    }

    pub fn captioning_max_images(&self) -> u32 {
        self.captioning_max_images
    }

    pub fn captioning_window_images(&self) -> u32 {
        self.captioning_window_images
    }

    pub fn captioning_max_chars(&self) -> u32 {
        self.captioning_max_chars
    }

    pub fn captioning_max_pixels(&self) -> u32 {
        self.captioning_max_pixels
    }

    pub fn forward_expand_enabled(&self) -> bool {
        self.forward_expand_enabled
    }

    pub fn forward_expand_timeout_ms(&self) -> u64 {
        self.forward_expand_timeout_ms
    }

    pub fn forward_expand_max_nodes(&self) -> u32 {
        self.forward_expand_max_nodes
    }

    pub fn forward_expand_max_chars(&self) -> u32 {
        self.forward_expand_max_chars
    }

    /// Mode check only. `auto` still needs a caption endpoint (host DeepSeek,
    /// builtin `VISION_API_URL`, intrinsic, or a named profile).
    ///
    /// Independent of `vision.provider = disabled`: that switch is the
    /// `#看图` / 主回复视觉链，配图走另一条网关。
    pub fn captioning_enabled_effective(&self) -> bool {
        !matches!(
            self.captioning.as_str(),
            "never" | "off" | "disabled" | "false"
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_captioning_for_test(
        &mut self,
        captioning: &str,
        profile: &str,
        lazy: bool,
        timeout_ms: u64,
        daily_cap: u32,
        rate_per_minute: u32,
        queue_size: u32,
    ) {
        self.captioning = captioning.to_owned();
        self.captioning_profile = profile.to_owned();
        self.captioning_lazy = lazy;
        self.captioning_timeout_ms = timeout_ms;
        self.captioning_daily_cap = daily_cap;
        self.captioning_rate_per_minute = rate_per_minute;
        self.captioning_queue_size = queue_size;
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !matches!(
            self.provider.as_str(),
            "auto" | "intrinsic" | "builtin" | "mcp" | "disabled"
        ) {
            return Err(anyhow::anyhow!(
                "vision.provider 必须是 auto、intrinsic、builtin、mcp 或 disabled"
            ));
        }
        if self.timeout_secs == 0 || self.timeout_secs > 120 {
            return Err(anyhow::anyhow!(
                "vision.timeout_secs 必须在 1 到 120 秒之间"
            ));
        }
        if !self.mcp_server.is_empty() && !is_safe_identifier(&self.mcp_server) {
            return Err(anyhow::anyhow!(
                "vision.mcp_server 必须只包含字母、数字、下划线或短横线"
            ));
        }
        if self.mcp_tool.trim().is_empty() || self.mcp_tool.chars().any(char::is_control) {
            return Err(anyhow::anyhow!("vision.mcp_tool 必须是非空工具名"));
        }
        if self.provider == "mcp" && self.mcp_server.is_empty() {
            return Err(anyhow::anyhow!(
                "vision.provider = mcp 时必须配置 vision.mcp_server"
            ));
        }
        if !matches!(
            self.captioning.as_str(),
            "auto" | "always" | "never" | "on" | "off" | "true" | "false" | "disabled"
        ) {
            return Err(anyhow::anyhow!(
                "vision.captioning 必须是 auto、always 或 never"
            ));
        }
        if self.captioning_timeout_ms == 0 || self.captioning_timeout_ms > 60_000 {
            return Err(anyhow::anyhow!(
                "vision.captioning_timeout_ms 必须在 1 到 60000 毫秒之间"
            ));
        }
        if self.captioning_daily_cap > 10_000 {
            return Err(anyhow::anyhow!(
                "vision.captioning_daily_cap 不能超过 10000（0 = 不限制）"
            ));
        }
        if self.captioning_rate_per_minute > 60 {
            return Err(anyhow::anyhow!(
                "vision.captioning_rate_per_minute 不能超过 60（0 = 不限速）"
            ));
        }
        if !(1..=64).contains(&self.captioning_queue_size) {
            return Err(anyhow::anyhow!(
                "vision.captioning_queue_size 必须在 1 到 64 之间"
            ));
        }
        if !(1..=8).contains(&self.captioning_max_images) {
            return Err(anyhow::anyhow!(
                "vision.captioning_max_images 必须在 1 到 8 之间"
            ));
        }
        if !(1..=32).contains(&self.captioning_window_images) {
            return Err(anyhow::anyhow!(
                "vision.captioning_window_images 必须在 1 到 32 之间"
            ));
        }
        if !(16..=160).contains(&self.captioning_max_chars) {
            return Err(anyhow::anyhow!(
                "vision.captioning_max_chars 必须在 16 到 160 之间"
            ));
        }
        if !(10_000..=4_000_000).contains(&self.captioning_max_pixels) {
            return Err(anyhow::anyhow!(
                "vision.captioning_max_pixels 必须在 10000 到 4000000 之间"
            ));
        }
        if self
            .captioning_profile
            .chars()
            .any(|character| character.is_control())
        {
            return Err(anyhow::anyhow!(
                "vision.captioning_profile 不能包含控制字符"
            ));
        }
        if self.forward_expand_timeout_ms == 0 || self.forward_expand_timeout_ms > 15_000 {
            return Err(anyhow::anyhow!(
                "vision.forward_expand_timeout_ms 必须在 1 到 15000 毫秒之间"
            ));
        }
        if !(1..=16).contains(&self.forward_expand_max_nodes) {
            return Err(anyhow::anyhow!(
                "vision.forward_expand_max_nodes 必须在 1 到 16 之间"
            ));
        }
        if !(32..=4_000).contains(&self.forward_expand_max_chars) {
            return Err(anyhow::anyhow!(
                "vision.forward_expand_max_chars 必须在 32 到 4000 之间"
            ));
        }
        Ok(())
    }
}

fn is_safe_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            provider: "auto".to_string(),
            mcp_server: String::new(),
            mcp_tool: "analyze_image".to_string(),
            timeout_secs: 60,
            captioning: "auto".to_string(),
            captioning_profile: "auto".to_string(),
            captioning_lazy: false,
            captioning_timeout_ms: 20_000,
            captioning_daily_cap: 200,
            captioning_rate_per_minute: 8,
            captioning_queue_size: 16,
            captioning_max_images: 4,
            captioning_window_images: 8,
            captioning_max_chars: 80,
            captioning_max_pixels: 1_000_000,
            forward_expand_enabled: true,
            forward_expand_timeout_ms: 1_500,
            forward_expand_max_nodes: 8,
            forward_expand_max_chars: 800,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::VisionConfig;

    #[test]
    fn defaults_prefer_builtin_with_optional_mcp_fallback() {
        let config = VisionConfig::default();
        assert_eq!(config.provider(), "auto");
        assert_eq!(config.mcp_tool(), "analyze_image");
        assert!(config.validate().is_ok());
    }

    #[test]
    fn mcp_provider_requires_a_server() {
        let config = VisionConfig {
            provider: "mcp".to_string(),
            ..VisionConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn captioning_defaults_are_background_auto_with_kill_switch() {
        let config = VisionConfig::default();
        assert_eq!(config.captioning(), "auto");
        assert_eq!(config.captioning_profile(), "auto");
        assert!(!config.captioning_lazy());
        assert_eq!(config.captioning_timeout_ms(), 20_000);
        assert_eq!(config.captioning_daily_cap(), 200);
        assert_eq!(config.captioning_rate_per_minute(), 8);
        assert_eq!(config.captioning_queue_size(), 16);
        assert_eq!(config.captioning_max_chars(), 80);
        assert_eq!(config.captioning_max_images(), 4);
        assert!(config.forward_expand_enabled());
        assert!(config.captioning_enabled_effective());
        assert!(config.validate().is_ok());

        let disabled = VisionConfig {
            captioning: "never".to_string(),
            ..VisionConfig::default()
        };
        assert!(!disabled.captioning_enabled_effective());

        let vision_off = VisionConfig {
            provider: "disabled".to_string(),
            ..VisionConfig::default()
        };
        assert!(
            vision_off.captioning_enabled_effective(),
            "主视觉链关掉时，DeepSeek 配图仍可单独开"
        );
    }

    #[test]
    fn intrinsic_provider_is_valid_without_external_config() {
        let config = VisionConfig {
            provider: "intrinsic".to_string(),
            ..VisionConfig::default()
        };
        assert_eq!(config.provider(), "intrinsic");
        assert!(config.validate().is_ok());
    }
}
