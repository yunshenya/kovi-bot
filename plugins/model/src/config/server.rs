//! # 服务器配置模块
//!
//! 管理AI模型服务器的连接配置

use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use tracing::info;
use url::Url;

/// 主模型密钥的来源。
///
/// 只用于诊断与后台展示；取密钥本身一律走
/// [`ServerConfig::resolved_api_key`]，免得两处各判一次先后顺序。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeySource {
    /// 直接写在配置里（管理后台填的那把）。
    Config,
    /// 来自这个环境变量。
    Environment(String),
    /// 来自 OAuth 登录换回来的凭据（参数是供应商 id）。
    OAuth(String),
    /// 两边都没有。
    Missing,
}

impl ApiKeySource {
    /// 给人看的一句话。`#系统信息`、健康检查与后台概览共用这一处措辞，
    /// 免得三处各写一套、说法还不一样。
    pub fn describe(&self, enabled: bool, requires_auth: bool) -> String {
        if !enabled {
            return "外部模型已禁用".to_string();
        }
        if !requires_auth {
            return "无需密钥".to_string();
        }
        match self {
            Self::Config => "已配置（写在配置里）".to_string(),
            Self::Environment(name) => format!("已配置（环境变量 {name}）"),
            Self::OAuth(provider) => format!("已配置（OAuth 登录：{provider}）"),
            Self::Missing => "未配置".to_string(),
        }
    }
}

/// 服务器配置结构体
///
/// 包含连接AI模型服务器所需的配置信息
#[derive(Deserialize, Debug, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ServerConfig {
    /// 是否启用外部强模型。关闭后 Core/Intrinsic 仍可独立运行。
    enabled: bool,
    /// AI模型服务器API地址
    url: String,
    /// 使用的模型名称
    model_name: String,
    /// 对话网关仅支持带原生工具调用的 chat_completions。
    wire_api: String,
    /// 当前主模型是否可以直接接收图片
    supports_vision: bool,
    /// 读取主模型 Token 的环境变量名
    api_key_env: String,
    /// 主模型 API Key。留空时回退到 `api_key_env` 指向的环境变量。
    ///
    /// 允许直接写在这里是为了管理后台能配：运维不该为了换一把 key 去 SSH 改
    /// systemd 环境变量再重启。它被标注为密钥（后台只回显掩码、写回时留空表示
    /// 不改），并且只该写在运行时覆盖文件（0600）里，不要提交进仓库。
    api_key: String,
    /// 用哪家 OAuth 供应商的登录凭据（空串＝不用 OAuth）。
    ///
    /// 取值的解析顺序见 [`ServerConfig::resolve_api_key`]：**显式 key → OAuth 凭据 →
    /// 环境变量**。放在环境变量**之前**是有意的——用户去后台点一次"登录"表达的是
    /// "就用这一把"，此时若被一个从前的环境变量顶掉，看到的就是"我登录了却没生效"，
    /// 而那正是最难查的一类配置问题。登录之后后台会显示密钥来源，可自查。
    oauth_provider: String,
    /// 是否要求主模型携带 Bearer Token
    requires_auth: bool,
    /// 可选的自定义请求头 x-openai-actor-authorization
    actor_authorization: String,
    /// Provider reasoning mode. `auto` leaves the provider default untouched;
    /// `disabled` reserves the output budget for visible text. This is useful
    /// for DeepSeek v4, whose hidden reasoning otherwise counts against
    /// `max_tokens` and can leave an otherwise successful stream without text.
    #[serde(default = "default_thinking_mode")]
    thinking_mode: String,
    /// 单次回复允许模型生成的最大 token 数
    max_output_tokens: u32,
    /// 单次 HTTP 请求超时秒数
    request_timeout_secs: u64,
    /// 可重试错误的额外重试次数
    max_retries: u8,
    /// 流式请求里带上 `stream_options.include_usage`，让上游在最后一个 chunk 报用量。
    ///
    /// # 为什么默认关
    ///
    /// 这是**唯一**一处会改动出网请求体的读数开关：`stream_options` 是 OpenAI 兼容
    /// 协议里的可选字段，个别端点对未知字段是硬拒（400）而不是忽略。关着 = 报文与
    /// 之前一个字都不差，此时精确用量只统计非流式调用（那批本来就会返回 `usage`）。
    ///
    /// 打开前先用 `scripts/probe-model-endpoint.py` 确认端点接受它。打开后流式调用的
    /// 输入/输出/缓存命中 token 才会进那三张"精确"卡。
    #[serde(default)]
    stream_include_usage: bool,
}

fn default_thinking_mode() -> String {
    // The built-in model is DeepSeek v4. Operators using a provider with a
    // different reasoning contract can opt into `auto` explicitly.
    "disabled".to_string()
}

impl ServerConfig {
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    pub fn model_name(&self) -> &str {
        self.model_name.as_str()
    }

    pub fn wire_api(&self) -> &str {
        self.wire_api.as_str()
    }

    pub fn supports_vision(&self) -> bool {
        self.supports_vision
    }

    pub fn api_key_env(&self) -> &str {
        self.api_key_env.as_str()
    }

    /// 配了哪家 OAuth 供应商的登录凭据（空串＝没配）。
    pub fn oauth_provider(&self) -> &str {
        self.oauth_provider.as_str()
    }

    /// 直接配置的 API Key（空串表示没配，回退环境变量）。
    pub fn api_key(&self) -> &str {
        self.api_key.as_str()
    }

    /// 这一轮实际要用的 API Key。
    ///
    /// 顺序是**配置里的 key → 环境变量 → 没有**：后台填的那把必须能立刻生效，
    /// 否则"配了却不生效"会比没配更难查；环境变量保留为兜底，老部署不受影响。
    pub fn resolved_api_key(&self) -> Option<String> {
        self.resolve_api_key(&|name| std::env::var(name).ok()).0
    }

    /// 密钥从哪来（诊断与后台展示用）。取密钥一律走 [`Self::resolved_api_key`]。
    pub fn api_key_source(&self) -> ApiKeySource {
        self.resolve_api_key(&|name| std::env::var(name).ok()).1
    }

    /// 密钥解析的唯一实现：先看配置，再看 OAuth 登录凭据，最后看环境变量。
    ///
    /// 环境那一路是注入的，测试可以直接喂一张假表——不去改进程级环境变量
    /// （edition 2024 里那是 `unsafe`，并行用例还会互相看见）。
    /// OAuth 那一路同理，走注入的 `oauth_lookup`。
    fn resolve_api_key(
        &self,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> (Option<String>, ApiKeySource) {
        self.resolve_api_key_with(lookup, &|provider| {
            crate::yunxi::oauth::load(provider)
                .map(|credential| credential.api_key)
                .filter(|key| !key.trim().is_empty())
        })
    }

    /// 可注入版：`oauth_lookup` 让用例不必真的去写一份 `runtime/oauth.json`。
    fn resolve_api_key_with(
        &self,
        lookup: &dyn Fn(&str) -> Option<String>,
        oauth_lookup: &dyn Fn(&str) -> Option<String>,
    ) -> (Option<String>, ApiKeySource) {
        let configured = self.api_key.trim();
        if !configured.is_empty() {
            return (Some(configured.to_string()), ApiKeySource::Config);
        }
        // OAuth 登录换回来的凭据。只有配置点名了供应商才会去查——否则一台机器上
        // 恰好存在的 `oauth.json` 会悄悄改变密钥来源。
        let oauth_provider = self.oauth_provider.trim();
        if !oauth_provider.is_empty()
            && let Some(key) = oauth_lookup(oauth_provider)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        {
            return (Some(key), ApiKeySource::OAuth(oauth_provider.to_string()));
        }
        let env_name = self.api_key_env.trim();
        if env_name.is_empty() {
            return (None, ApiKeySource::Missing);
        }
        // 环境变量那一路也要 trim：`export KEY=…` 与 .env 文件常带尾随空格/换行，
        // 那样的一把 key 会在 reqwest 构造 header 时失败，被网关归类成"网络"
        // 错误（且 retryable=false），把一个纯配置问题指成连通性问题。
        // 两路必须一模一样：先 trim，再判空。
        let from_environment = lookup(env_name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        match from_environment {
            Some(value) => (Some(value), ApiKeySource::Environment(env_name.to_string())),
            None => (None, ApiKeySource::Missing),
        }
    }

    /// 密钥缺失时给人看的一句话：说清楚三个位置都可以配，别让人只盯着环境变量。
    ///
    /// **必须把 OAuth 那一句带上**（2026-10-03 评审 §9.3）：解析顺序是
    /// `api_key` → OAuth 凭据 → `api_key_env`，而这句话原来只说了第一与第三路。
    /// 于是 `oauth_provider` 已经配置、只是凭据没了（主动 logout / 删掉最后一个账号 /
    /// 凭据文件坏掉）时，`[HEALTH]` 每 5 分钟打一次、模型调用每次都把它当失败原因返回，
    /// 内容却是"环境变量 X 也没有值"——运维会去查环境变量，而真正该看的是 OAuth 面板。
    pub fn missing_api_key_message(&self) -> String {
        let env_name = self.api_key_env.trim();
        let provider = self.oauth_provider.trim();
        let mut sources: Vec<String> = vec!["server.api_key 为空".to_string()];
        if !provider.is_empty() {
            sources.push(format!("OAuth 凭据（{provider}）没有或读不出来"));
        }
        if env_name.is_empty() {
            sources.push("server.api_key_env 也没写".to_string());
        } else {
            sources.push(format!("环境变量 {env_name} 也没有值"));
        }
        format!("未配置主模型密钥（{}）", sources.join("，"))
    }

    pub fn requires_auth(&self) -> bool {
        self.requires_auth
    }

    pub fn actor_authorization(&self) -> &str {
        self.actor_authorization.as_str()
    }

    pub fn thinking_mode(&self) -> &str {
        self.thinking_mode.as_str()
    }

    /// 是否在流式请求里要求上游上报用量（默认关，见字段文档）。
    pub fn stream_include_usage(&self) -> bool {
        self.stream_include_usage
    }

    pub fn endpoint(&self) -> String {
        Self::endpoint_for(&self.url, &self.wire_api)
    }

    pub(crate) fn endpoint_for(url: &str, wire_api: &str) -> String {
        let base_url = url.trim().trim_end_matches('/');
        let suffix = if wire_api == "responses" {
            "/responses"
        } else {
            "/chat/completions"
        };
        if base_url.ends_with(suffix) {
            base_url.to_string()
        } else {
            format!("{base_url}{suffix}")
        }
    }

    /// 保存、探针、自动切换与实际发送共用同一份协议能力。
    pub(crate) fn validate_chat_protocol(wire_api: &str) -> Result<(), &'static str> {
        match wire_api {
            "chat_completions" => Ok(()),
            _ => {
                Err("server_config.wire_api 仅支持 chat_completions，请选择支持原生工具调用的端点")
            }
        }
    }

    pub(crate) fn validate_chat_target(wire_api: &str, url: &str) -> anyhow::Result<()> {
        Self::validate_chat_protocol(wire_api).map_err(anyhow::Error::msg)?;
        validate_model_url(url)
    }

    pub fn max_output_tokens(&self) -> u32 {
        self.max_output_tokens
    }

    pub fn request_timeout_secs(&self) -> u64 {
        self.request_timeout_secs
    }

    pub fn max_retries(&self) -> u8 {
        self.max_retries
    }

    /// 验证服务器配置
    pub fn validate(&self) -> anyhow::Result<()> {
        // 已关闭的旧配置可保留 responses，但重新启用前必须改为可执行的协议。
        if self.enabled || self.wire_api != "responses" {
            Self::validate_chat_protocol(&self.wire_api).map_err(anyhow::Error::msg)?;
        }
        if !matches!(self.thinking_mode.as_str(), "auto" | "disabled") {
            return Err(anyhow::anyhow!(
                "server.thinking_mode 只支持 auto 或 disabled"
            ));
        }
        if self.max_output_tokens < 128 {
            return Err(anyhow::anyhow!("server.max_output_tokens 不能小于 128"));
        }
        if self.request_timeout_secs == 0 {
            return Err(anyhow::anyhow!("server.request_timeout_secs 必须大于 0"));
        }

        if !self.enabled {
            info!("外部强模型已禁用，使用本地 Core/Intrinsic 能力");
            return Ok(());
        }

        if self.url.is_empty() {
            return Err(anyhow::anyhow!("服务器URL不能为空"));
        }

        validate_model_url(&self.url)?;

        if self.model_name.is_empty() {
            return Err(anyhow::anyhow!("模型名称不能为空"));
        }
        if self.api_key.trim().is_empty() && self.api_key_env.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "server.api_key 与 server.api_key_env 至少要有一个：前者直接写密钥（管理后台用），后者指向存放密钥的环境变量"
            ));
        }

        println!(
            "[INFO] 服务器配置验证通过: URL={}, Model={}",
            self.url, self.model_name
        );
        Ok(())
    }
}

fn validate_model_url(raw_url: &str) -> anyhow::Result<()> {
    let url = Url::parse(raw_url).map_err(|_| anyhow::anyhow!("服务器URL格式无效"))?;
    if url.path().trim_end_matches('/').ends_with("/responses") {
        anyhow::bail!(
            "Chat Completions 不能使用 /responses 地址，请改填服务商的基础地址或完整的 /chat/completions 地址"
        );
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(anyhow::anyhow!("服务器URL不能携带用户名或密码"));
    }
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(url.host_str().unwrap_or_default()) => Ok(()),
        "http" => Err(anyhow::anyhow!(
            "非本机模型端点必须使用 HTTPS，避免 API Token 明文传输"
        )),
        _ => Err(anyhow::anyhow!(
            "服务器URL只支持 HTTPS；本机回环地址可使用 HTTP"
        )),
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            url: "https://api.deepseek.com/chat/completions".to_string(),
            model_name: "deepseek-v4-flash".to_string(),
            wire_api: "chat_completions".to_string(),
            supports_vision: false,
            api_key_env: "BOT_API_TOKEN".to_string(),
            api_key: String::new(),
            oauth_provider: String::new(),
            requires_auth: true,
            actor_authorization: String::new(),
            // The built-in model is DeepSeek v4, whose hidden reasoning can
            // consume the whole visible-output budget when left implicit.
            // Providers that support their own reasoning defaults can opt back
            // into `auto` in bot.conf.toml.
            thinking_mode: default_thinking_mode(),
            max_output_tokens: 1_200,
            request_timeout_secs: 60,
            max_retries: 2,
            // 关着 = 当前生产收到的报文一个字都不变。要用自建端点时再打开。
            // 同样默认关：改的是出网请求体，个别端点对未知字段是硬拒。
            stream_include_usage: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiKeySource, ServerConfig};

    #[test]
    fn deepseek_default_is_text_only() {
        let config = ServerConfig::default();
        assert!(config.enabled());
        assert_eq!(config.model_name(), "deepseek-v4-flash");
        assert_eq!(config.wire_api(), "chat_completions");
        assert!(!config.supports_vision());
        assert_eq!(config.api_key_env(), "BOT_API_TOKEN");
        assert!(config.requires_auth());
        assert_eq!(config.thinking_mode(), "disabled");
    }

    #[test]
    fn responses_endpoint_is_appended_to_a_provider_base_url() {
        let config = ServerConfig {
            url: "https://example.com/v1".to_string(),
            wire_api: "responses".to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(config.endpoint(), "https://example.com/v1/responses");
        assert!(config.validate().is_err());
        assert!(
            ServerConfig {
                enabled: false,
                ..config
            }
            .validate()
            .is_ok()
        );
    }

    /// **OAuth 登录换回来的凭据排在环境变量之前。**
    ///
    /// 顺序不是随意的：用户去后台点一次"登录"，表达的是"就用这一把"。若被一个从前
    /// 留下的环境变量顶掉，看到的现象是"我登录了却没生效"——难查。所以三路是
    /// **显式 key → OAuth → 环境变量**，而且登录之后后台会报出密钥来源，可自查。
    ///
    /// 反过来也要挡住：**没点名供应商时绝不去翻 `oauth.json`**，否则一台机器上恰好
    /// 存在的那份文件会悄悄改掉密钥来源。
    #[test]
    fn oauth_credentials_outrank_the_environment_but_only_when_named() {
        let env_name = "KOVI_TEST_KEY_OAUTH_ORDER";
        let lookup = |name: &str| (name == env_name).then(|| "from-env".to_string());
        let oauth = |provider: &str| (provider == "openrouter").then(|| "from-oauth".to_string());

        // 显式 key 仍然最高。
        let explicit = ServerConfig {
            api_key: "from-config".to_string(),
            oauth_provider: "openrouter".to_string(),
            api_key_env: env_name.to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(
            explicit.resolve_api_key_with(&lookup, &oauth).1,
            ApiKeySource::Config
        );

        // OAuth 压过环境变量。
        let logged_in = ServerConfig {
            api_key: String::new(),
            oauth_provider: "openrouter".to_string(),
            api_key_env: env_name.to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(
            logged_in.resolve_api_key_with(&lookup, &oauth),
            (
                Some("from-oauth".to_string()),
                ApiKeySource::OAuth("openrouter".to_string())
            )
        );
        assert!(
            ApiKeySource::OAuth("openrouter".to_string())
                .describe(true, true)
                .contains("openrouter"),
            "后台要能看出这把 key 是登录来的，而不是显示成未配置"
        );

        // 没点名供应商：不许去翻凭据文件，老老实实用环境变量。
        let unnamed = ServerConfig {
            api_key: String::new(),
            oauth_provider: String::new(),
            api_key_env: env_name.to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(
            unnamed.resolve_api_key_with(&lookup, &oauth).1,
            ApiKeySource::Environment(env_name.to_string())
        );

        // 点名了但这家没登录过：退回环境变量，而不是变成"缺密钥"。
        let not_logged_in = ServerConfig {
            api_key: String::new(),
            oauth_provider: "some-other".to_string(),
            api_key_env: env_name.to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(
            not_logged_in.resolve_api_key_with(&lookup, &oauth).1,
            ApiKeySource::Environment(env_name.to_string())
        );

        // 三路都空 ⇒ 缺失，不能拿空串冒充一把 key。
        let nothing = ServerConfig {
            api_key: "   ".to_string(),
            oauth_provider: "openrouter".to_string(),
            api_key_env: String::new(),
            ..ServerConfig::default()
        };
        assert_eq!(
            nothing.resolve_api_key_with(&lookup, &|_| None).1,
            ApiKeySource::Missing
        );
    }

    /// **切账号之后解析出来的 key 必须跟着换。**
    ///
    /// 这是多账号全部意义的落点：后台点一下「切换」，`resolved_api_key()` 下一次调用
    /// 就得给出另一个账号的 key（它每次都重新读凭据文件，所以不必重载配置）。
    ///
    /// 这里接进去的是**真的** `oauth::load_at`，不是假闭包——只有凭据文件的位置是注入
    /// 的（用例绝不碰进程级环境变量，见 `yunxi::oauth::credential_path_in` 那段说明）。
    /// 于是这一条同时钉住了两件事：`load` 给的永远是"当前使用的那个账号"，以及切换
    /// 之后解析器不用做任何事就跟着变了。
    #[test]
    fn switching_the_active_account_changes_the_resolved_key() {
        let dir = std::env::temp_dir().join(format!("kovi-oauth-resolve-{}", std::process::id()));
        // 先清空再建：上一轮（比如变异验证里故意弄红的那一轮）跑挂时会把凭据文件留在
        // 这里，而"一开始没有 key"这条断言会因此随机变红。
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let path = crate::yunxi::oauth::credential_path_in(&dir);
        let lookup = |_: &str| -> Option<String> { None };
        let config = ServerConfig {
            oauth_provider: "openrouter".to_string(),
            api_key_env: "KOVI_TEST_KEY_NOWHERE".to_string(),
            ..ServerConfig::default()
        };
        let resolve = || {
            config.resolve_api_key_with(&lookup, &|provider| {
                crate::yunxi::oauth::load_at(&path, provider).map(|credential| credential.api_key)
            })
        };

        // 一个账号都没有：没有 key（而不是一把空 key）。
        assert_eq!(resolve().0, None, "没登录时不该解析出 key");

        let first =
            crate::yunxi::oauth::store_account_at(&path, "openrouter", "key-one", Some("大号"))
                .expect("账号一");
        assert_eq!(
            resolve(),
            (
                Some("key-one".to_string()),
                ApiKeySource::OAuth("openrouter".to_string())
            )
        );

        // 再登一个：新账号接手。解析器一行都不用改——它拿到的只是"当前使用的那个"。
        crate::yunxi::oauth::store_account_at(&path, "openrouter", "key-two", Some("小号"))
            .expect("账号二");
        assert_eq!(resolve().0, Some("key-two".to_string()));

        // 切回第一个：**不重载配置**，下一次解析就该换回来。
        crate::yunxi::oauth::activate_at(&path, "openrouter", &first.id)
            .expect("切换")
            .expect("这个账号还在，应能切");
        assert_eq!(
            resolve().0,
            Some("key-one".to_string()),
            "切完账号之后，解析出来的必须是另一个账号的 key"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn configured_api_key_wins_over_the_environment() {
        let env_name = "KOVI_TEST_KEY_FALLBACK";
        let lookup = |name: &str| (name == env_name).then(|| "from-env".to_string());

        let from_env = ServerConfig {
            api_key: String::new(),
            api_key_env: env_name.to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(
            from_env.resolve_api_key(&lookup),
            (
                Some("from-env".to_string()),
                ApiKeySource::Environment(env_name.to_string())
            )
        );

        let from_config = ServerConfig {
            api_key: "from-config".to_string(),
            api_key_env: env_name.to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(
            from_config.resolve_api_key(&lookup),
            (Some("from-config".to_string()), ApiKeySource::Config)
        );

        // 两边都没有时是"缺失"，而不是空串冒充一把 key。
        let missing = ServerConfig {
            api_key: "   ".to_string(),
            api_key_env: "KOVI_TEST_KEY_UNSET".to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(missing.resolve_api_key(&lookup).0, None);
        assert_eq!(missing.resolve_api_key(&lookup).1, ApiKeySource::Missing);
        assert!(
            missing
                .missing_api_key_message()
                .contains("未配置主模型密钥")
        );
        assert!(
            !missing.missing_api_key_message().contains("OAuth"),
            "没有配置 OAuth provider 时不应凭空添加 OAuth 诊断"
        );

        let oauth_missing = ServerConfig {
            api_key: "   ".to_string(),
            api_key_env: "KOVI_TEST_KEY_UNSET".to_string(),
            oauth_provider: "openrouter".to_string(),
            ..ServerConfig::default()
        };
        let message = oauth_missing.missing_api_key_message();
        assert!(
            message.contains("OAuth 凭据（openrouter）没有或读不出来"),
            "OAuth 缺失时诊断必须指向 OAuth 面板：{message}"
        );
        assert!(
            message.contains("环境变量 KOVI_TEST_KEY_UNSET 也没有值"),
            "环境变量这一条也必须保留：{message}"
        );

        // 环境变量名没写、配置也没写：一样是缺失，不能 panic。
        let blank = ServerConfig {
            api_key: String::new(),
            api_key_env: String::new(),
            ..ServerConfig::default()
        };
        assert_eq!(blank.resolve_api_key(&lookup).1, ApiKeySource::Missing);
    }

    /// 环境变量里的密钥必须跟配置里那把一样先 trim。
    ///
    /// `export KEY=…` 与 .env 文件常带尾随空格/换行；那样的一把 key 交给
    /// `bearer_auth` 会让 reqwest 在构造 header 时失败，网关把 builder error
    /// 归类成 `category="网络"`、`retryable=false` —— 一个纯配置问题被报成
    /// 网络问题，运维会去查连通性而不是查密钥。
    #[test]
    fn environment_api_key_is_trimmed_like_the_configured_one() {
        let env_name = "KOVI_TEST_KEY_PADDED";
        let config = ServerConfig {
            api_key: String::new(),
            api_key_env: env_name.to_string(),
            ..ServerConfig::default()
        };

        let padded = |name: &str| (name == env_name).then(|| "  sk-from-env\n".to_string());
        assert_eq!(
            config.resolve_api_key(&padded),
            (
                Some("sk-from-env".to_string()),
                ApiKeySource::Environment(env_name.to_string())
            )
        );

        // 配置里那把一直是 trim 过的，两路行为要对齐。
        let from_config = ServerConfig {
            api_key: "  sk-from-config\n".to_string(),
            api_key_env: env_name.to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(
            from_config.resolve_api_key(&padded),
            (Some("sk-from-config".to_string()), ApiKeySource::Config)
        );

        // 只有空白仍然是"没配"，不能被 trim 成空串冒充一把 key。
        let blank = |name: &str| (name == env_name).then(|| " \n\t ".to_string());
        assert_eq!(
            config.resolve_api_key(&blank),
            (None, ApiKeySource::Missing)
        );
    }

    /// 展示用的措辞只有一处：禁用、无需密钥、已配置、未配置四种说法。
    #[test]
    fn api_key_source_reads_as_one_sentence() {
        assert_eq!(
            ApiKeySource::Config.describe(true, true),
            "已配置（写在配置里）"
        );
        assert_eq!(
            ApiKeySource::Environment("BOT_API_TOKEN".to_string()).describe(true, true),
            "已配置（环境变量 BOT_API_TOKEN）"
        );
        assert_eq!(ApiKeySource::Missing.describe(true, true), "未配置");
        assert_eq!(
            ApiKeySource::Missing.describe(false, true),
            "外部模型已禁用"
        );
        assert_eq!(ApiKeySource::Missing.describe(true, false), "无需密钥");
    }

    /// 直接写密钥时不再强制要求环境变量名，但两个都空要说清楚。
    #[test]
    fn a_configured_key_replaces_the_environment_variable_name() {
        let configured = ServerConfig {
            api_key: "sk-test".to_string(),
            api_key_env: String::new(),
            ..ServerConfig::default()
        };
        assert!(configured.validate().is_ok());

        let neither = ServerConfig {
            api_key: String::new(),
            api_key_env: String::new(),
            ..ServerConfig::default()
        };
        let error = neither.validate().expect_err("两个都空必须拒绝");
        assert!(error.to_string().contains("server.api_key"));
    }

    #[test]
    fn plaintext_remote_model_endpoint_is_rejected() {
        let remote = ServerConfig {
            url: "http://example.com/v1".to_string(),
            ..ServerConfig::default()
        };
        assert!(remote.validate().is_err());

        let loopback = ServerConfig {
            url: "http://127.0.0.1:11434/v1".to_string(),
            ..ServerConfig::default()
        };
        assert!(loopback.validate().is_ok());
    }

    #[test]
    fn disabled_external_model_does_not_require_endpoint_or_token() {
        let config = ServerConfig {
            enabled: false,
            url: String::new(),
            model_name: String::new(),
            api_key_env: String::new(),
            ..ServerConfig::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn missing_thinking_mode_uses_the_safe_builtin_default() {
        let value: kovi::toml::Value = kovi::toml::from_str(
            r#"
                enabled = true
                url = "https://example.com/v1"
                model_name = "example"
                wire_api = "chat_completions"
                supports_vision = false
                api_key_env = "BOT_API_TOKEN"
                requires_auth = true
                actor_authorization = ""
                max_output_tokens = 1200
                request_timeout_secs = 60
                max_retries = 2
            "#,
        )
        .expect("valid server config TOML");
        let config: ServerConfig = value.try_into().expect("server config should deserialize");
        assert_eq!(config.thinking_mode(), "disabled");
    }

    #[test]
    fn unsupported_thinking_mode_is_rejected() {
        let config = ServerConfig {
            thinking_mode: "sometimes".to_string(),
            ..ServerConfig::default()
        };
        assert!(config.validate().is_err());
    }
}
