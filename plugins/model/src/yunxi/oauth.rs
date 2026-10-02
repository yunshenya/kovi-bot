//! **通用 OAuth 登录框架**：用一次浏览器授权换一把长期凭据，运维不必手抄 API key。
//!
//! 为什么要有它：`[server_config]` 现在只认"显式 key / 环境变量 key"两种来源，换供应商
//! 就意味着去对方后台建 key、复制、SSH 改 `.env`、重启。而多数供应商本来就提供**官方
//! 的授权流程**给第三方应用用——走完它拿到的东西，本质上仍然是一把 key，只是没人需要
//! 手动搬运。
//!
//! 设计要点：
//!
//! 1. **供应商是一份数据，不是一段代码**（[`OAuthProvider`]）。新增一家 = 加一条定义
//!    加一个 [`CredentialKind`] 分支，不用动流程本身。
//! 2. **回调走管理后台已有的那个端口**，不另开监听：`callback_url` 指到
//!    `http://<admin host>:<admin port>/oauth/callback/<state>`。浏览器够得着它
//!    （SSH 隧道）时自动完成；够不着时把地址栏那串 URL 粘回
//!    [`complete_from_redirect`]，两条路等价。
//! 3. **凭据落盘在 `runtime/oauth.json`（0600）**，与 `bot.conf.override.toml` 同一个
//!    目录、同样不随发布重写。
//!
//! 明确**没有**做的事：不实现"冒充第一方客户端"的流程。OpenAI Codex / Anthropic /
//! Copilot 的 OAuth 都要求以它们官方客户端（例如 Codex CLI 的 client id）的身份登录，
//! 那是冒用，代价是用户自己的账号被处置；本模块只收官方面向第三方开放的那类流程。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result, bail};
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 授权码流程的形态。目前只有 PKCE 一种，留成枚举是为了让"供应商是数据"这件事
/// 在类型上成立——加设备码（RFC 8628）时这里加一个分支，调用方不用改。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlowShape {
    /// 授权码 + PKCE（S256），回调带回 `code` 与 `state`。
    AuthorizationCodePkce,
}

/// 换回来的凭据是什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialKind {
    /// **永久 API key**：换一次就长期可用，没有刷新一说。
    ///
    /// OpenRouter 就是这一类——它把授权码换成"用户可控的永久 key"，而不是一对会过期的
    /// access/refresh。这类供应商接进来最省事，也不需要后台刷新任务。
    PermanentApiKey,
}

/// 一家供应商的静态定义。全部是常量，没有运行期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OAuthProvider {
    /// 稳定的内部标识，也是凭据文件里的键与配置里写的值。
    pub id: &'static str,
    pub display_name: &'static str,
    /// 浏览器打开的授权页。
    pub authorize_url: &'static str,
    /// 用授权码换凭据的接口。
    pub token_url: &'static str,
    pub flow: FlowShape,
    pub credential: CredentialKind,
}

/// **OpenRouter**：官方为第三方应用提供的授权码 + PKCE 流程。
///
/// 它换回来的是一把**永久、用户可控的 key**（官方描述见其 OAuth 文档），所以既不需要
/// 刷新调度，也不需要自定义请求头——拿到的 key 直接就是标准 `Authorization: Bearer`，
/// 与手抄一把 key 在使用上没有任何区别。这也是本项目选择它作为第一家、并且**只**启用
/// 它的原因。
pub(crate) const OPENROUTER: OAuthProvider = OAuthProvider {
    id: "openrouter",
    display_name: "OpenRouter",
    authorize_url: "https://openrouter.ai/auth",
    token_url: "https://openrouter.ai/api/v1/auth/keys",
    flow: FlowShape::AuthorizationCodePkce,
    credential: CredentialKind::PermanentApiKey,
};

/// 全部已启用供应商。**顺序即后台展示顺序。**
pub(crate) const PROVIDERS: &[OAuthProvider] = &[OPENROUTER];

pub(crate) fn provider(id: &str) -> Option<&'static OAuthProvider> {
    PROVIDERS.iter().find(|candidate| candidate.id == id)
}

pub(crate) fn provider_ids() -> Vec<&'static str> {
    PROVIDERS.iter().map(|candidate| candidate.id).collect()
}

// ---------------------------------------------------------------------------
// PKCE（RFC 7636）
// ---------------------------------------------------------------------------

/// `code_verifier`：43–128 个 unreserved 字符。这里取 48 字节随机数做 base64url，
/// 得到 64 个字符，落在区间内且熵足够。
pub(crate) fn pkce_verifier() -> String {
    let bytes: [u8; 48] = rand::rng().random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// `code_challenge` = BASE64URL-ENCODE(SHA256(ASCII(code_verifier)))，**无填充**。
pub(crate) fn pkce_challenge(verifier: &str) -> String {
    let digest: [u8; 32] = Sha256::digest(verifier.as_bytes()).into();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// `state`：既做 CSRF 绑定，也做回调路径里那一段随机串。
pub(crate) fn random_state() -> String {
    let bytes: [u8; 24] = rand::rng().random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

// ---------------------------------------------------------------------------
// 进行中的登录
// ---------------------------------------------------------------------------

/// 一次尚未完成的登录。只在内存里——进程重启就作废，这是有意的：
/// 半小时没走完的授权本来就应该重来。
#[derive(Debug, Clone)]
pub(crate) struct PendingLogin {
    pub provider_id: &'static str,
    pub verifier: String,
    pub created_at: DateTime<Utc>,
}

/// 待处理登录的超时。授权页停留太久之后，`state` 不该还能被兑现。
const PENDING_TTL: Duration = Duration::minutes(30);

static PENDING: LazyLock<Mutex<HashMap<String, PendingLogin>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn prune_expired(pending: &mut HashMap<String, PendingLogin>, now: DateTime<Utc>) {
    pending.retain(|_, login| now.signed_duration_since(login.created_at) < PENDING_TTL);
}

/// 开始一次登录：生成 PKCE 与 `state`，返回**浏览器该打开的地址**。
///
/// `callback_base` 是管理后台对外可达的根（例如 `http://127.0.0.1:6098`）；回调路径是
/// `/oauth/callback/<state>`，`state` 随机且一次性。
pub(crate) fn begin(provider_id: &str, callback_base: &str) -> Result<(String, String)> {
    let provider = provider(provider_id)
        .ok_or_else(|| anyhow::anyhow!("未知的 OAuth 供应商: {provider_id}"))?;
    if provider.flow != FlowShape::AuthorizationCodePkce {
        bail!("供应商 {provider_id} 的流程尚未实现");
    }
    let base = callback_base.trim_end_matches('/');
    if base.is_empty() {
        bail!("OAuth 回调根地址为空");
    }

    let state = random_state();
    let verifier = pkce_verifier();
    let challenge = pkce_challenge(&verifier);
    let callback_url = format!("{base}/oauth/callback/{state}");

    let mut authorize = url::Url::parse(provider.authorize_url)
        .with_context(|| format!("授权地址无法解析: {}", provider.authorize_url))?;
    {
        let mut query = authorize.query_pairs_mut();
        query.append_pair("callback_url", &callback_url);
        query.append_pair("code_challenge", &challenge);
        query.append_pair("code_challenge_method", "S256");
    }

    let now = Utc::now();
    let mut pending = PENDING
        .lock()
        .map_err(|_| anyhow::anyhow!("OAuth 待处理表已中毒"))?;
    prune_expired(&mut pending, now);
    pending.insert(
        state.clone(),
        PendingLogin {
            provider_id: provider.id,
            verifier,
            created_at: now,
        },
    );
    Ok((state, authorize.to_string()))
}

/// 取走一条待处理登录。**取走即删除**：授权码只能用一次，`state` 同理。
pub(crate) fn take_pending(state: &str) -> Option<PendingLogin> {
    let now = Utc::now();
    let mut pending = PENDING.lock().ok()?;
    prune_expired(&mut pending, now);
    pending.remove(state)
}

/// 还回一条（交换失败时用）：让用户可以直接重试，不必重新点一遍授权。
pub(crate) fn restore_pending(state: &str, login: PendingLogin) {
    if let Ok(mut pending) = PENDING.lock() {
        pending.insert(state.to_owned(), login);
    }
}

/// 当前有几条待处理登录（诊断用）。
pub(crate) fn pending_count() -> usize {
    let now = Utc::now();
    PENDING
        .lock()
        .map(|mut pending| {
            prune_expired(&mut pending, now);
            pending.len()
        })
        .unwrap_or(0)
}

/// 从"用户粘回来的东西"里取出 `code` 与 `state`。
///
/// 接受两种输入，因为两者的来源不同、都不该让用户去分辨：
/// - **完整回调 URL**（浏览器地址栏里那串，`http://127.0.0.1:6098/oauth/callback/<state>?code=...`）；
/// - **裸授权码**（有些供应商的页面直接显示一段 code）。
///
/// 裸码没有 `state`，这时按 `None` 返回，由调用方决定是否放行——它意味着"调用者放弃了
/// CSRF 绑定"，只在用户手动粘贴时出现。
pub(crate) fn parse_redirect(input: &str) -> Option<(String, Option<String>)> {
    let value = input.trim();
    if value.is_empty() {
        return None;
    }
    // 完整 URL：优先按 URL 解析。
    if let Ok(parsed) = url::Url::parse(value) {
        let code = parsed
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())?;
        let state = parsed
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned())
            .or_else(|| {
                // OpenRouter 不在 query 里回 state，state 在回调路径上。
                parsed
                    .path_segments()
                    .and_then(|mut segments| segments.next_back().map(str::to_owned))
                    .filter(|last| *last != "callback" && !last.is_empty())
            });
        return Some((code, state));
    }
    // `code=...&state=...` 这种被截断的片段。
    if value.contains("code=") {
        let params: HashMap<_, _> = url::form_urlencoded::parse(value.as_bytes())
            .into_owned()
            .collect();
        let code = params.get("code")?.clone();
        return Some((code, params.get("state").cloned()));
    }
    // 裸授权码。
    Some((value.to_owned(), None))
}

// ---------------------------------------------------------------------------
// 凭据存储
// ---------------------------------------------------------------------------

/// 落盘的一条凭据。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct StoredCredential {
    /// 换回来的 API key。**这是密钥，任何日志与接口都不得回显。**
    pub api_key: String,
    pub obtained_at: DateTime<Utc>,
    /// 供应商展示名，落盘时记下来是为了让人打开文件就能看懂这是哪家。
    #[serde(default)]
    pub provider_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CredentialFile {
    #[serde(default)]
    providers: HashMap<String, StoredCredential>,
}

/// 凭据文件位置：与运行时覆盖配置同一个目录，同样不随发布重写。
pub(crate) fn credential_path() -> PathBuf {
    credential_path_in(&crate::config::runtime_dir())
}

/// 在给定目录下解析凭据文件。
///
/// **存在的理由是让用例不必改进程级环境变量。** 决定这个目录的 `KOVI_READY_FILE`
/// 是进程全局的，测试里 `set_var` 会**污染并行跑着的别的用例**（本仓库
/// `ServerConfig::resolve_api_key` 的注释里已经记过这条：并行用例会互相看见）。
/// 2026-10-02 试过那条路，结果是一跑全量就有**随机一条**别的用例变红——每次还不是
/// 同一条。改成路径注入之后，用例只碰自己的临时目录。
pub(crate) fn credential_path_in(dir: &std::path::Path) -> PathBuf {
    dir.join(OAUTH_CREDENTIAL_FILE)
}

pub(crate) const OAUTH_CREDENTIAL_FILE: &str = "oauth.json";

fn read_file_at(path: &std::path::Path) -> Result<CredentialFile> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CredentialFile::default());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("读取 {} 失败", path.display()));
        }
    };
    if raw.trim().is_empty() {
        return Ok(CredentialFile::default());
    }
    serde_json::from_str(&raw).with_context(|| format!("解析 {} 失败", path.display()))
}

/// 写入凭据文件。**权限固定 0600**：它里面有可直接使用的 API key。
fn write_file_at(path: &std::path::Path, file: &CredentialFile) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建 {} 失败", parent.display()))?;
    }
    let body = serde_json::to_vec_pretty(file).context("序列化 OAuth 凭据失败")?;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options
        .open(path)
        .with_context(|| format!("写入 {} 失败", path.display()))?;
    handle
        .write_all(&body)
        .with_context(|| format!("写入 {} 失败", path.display()))?;
    // `mode(0o600)` 只作用于**新建**；文件已存在且权限被放宽过时，这里把它收回来。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, permissions)
            .with_context(|| format!("收紧 {} 权限失败", path.display()))?;
    }
    Ok(())
}

/// 读取某家供应商的凭据。
pub(crate) fn load(provider_id: &str) -> Option<StoredCredential> {
    load_at(&credential_path(), provider_id)
}

/// 指定路径下的读取（用例用）。
pub(crate) fn load_at(path: &std::path::Path, provider_id: &str) -> Option<StoredCredential> {
    read_file_at(path).ok()?.providers.get(provider_id).cloned()
}

/// 落盘一条凭据，覆盖同名供应商。
pub(crate) fn store(provider_id: &str, api_key: &str) -> Result<()> {
    store_at(&credential_path(), provider_id, api_key)
}

/// 指定路径下的落盘（用例用）。
pub(crate) fn store_at(path: &std::path::Path, provider_id: &str, api_key: &str) -> Result<()> {
    let provider = provider(provider_id)
        .ok_or_else(|| anyhow::anyhow!("未知的 OAuth 供应商: {provider_id}"))?;
    let api_key = api_key.trim();
    if api_key.is_empty() {
        bail!("换回来的凭据为空，拒绝落盘");
    }
    let mut file = read_file_at(path)?;
    file.providers.insert(
        provider_id.to_owned(),
        StoredCredential {
            api_key: api_key.to_owned(),
            obtained_at: Utc::now(),
            provider_name: provider.display_name.to_owned(),
        },
    );
    write_file_at(path, &file)
}

/// 删掉某家的凭据（退出登录）。返回是否真的删掉了东西。
pub(crate) fn forget(provider_id: &str) -> Result<bool> {
    forget_at(&credential_path(), provider_id)
}

/// 指定路径下的删除（用例用）。
pub(crate) fn forget_at(path: &std::path::Path, provider_id: &str) -> Result<bool> {
    let mut file = read_file_at(path)?;
    let removed = file.providers.remove(provider_id).is_some();
    if removed {
        write_file_at(path, &file)?;
    }
    Ok(removed)
}

/// 已登录的供应商清单（**只有 id 与时间，没有 key**）。
pub(crate) fn connected() -> Vec<(String, DateTime<Utc>)> {
    let Ok(file) = read_file_at(&credential_path()) else {
        return Vec::new();
    };
    let mut rows: Vec<(String, DateTime<Utc>)> = file
        .providers
        .iter()
        .filter(|(_, credential)| !credential.api_key.trim().is_empty())
        .map(|(id, credential)| (id.clone(), credential.obtained_at))
        .collect();
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    rows
}

// ---------------------------------------------------------------------------
// 兑换
// ---------------------------------------------------------------------------

/// 用授权码换凭据。
///
/// 只实现了 [`CredentialKind::PermanentApiKey`]：响应里的 `key` 就是要长期使用的
/// API key。加新形态（会过期的 access/refresh）时，这里返回的类型要跟着扩。
pub(crate) async fn exchange_code(provider_id: &str, code: &str, verifier: &str) -> Result<String> {
    let provider = provider(provider_id)
        .ok_or_else(|| anyhow::anyhow!("未知的 OAuth 供应商: {provider_id}"))?;
    match provider.credential {
        CredentialKind::PermanentApiKey => {}
    }
    if code.trim().is_empty() || verifier.trim().is_empty() {
        bail!("授权码或 code_verifier 为空");
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .context("构造 OAuth HTTP 客户端失败")?;
    let response = client
        .post(provider.token_url)
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "code": code,
            "code_verifier": verifier,
            "code_challenge_method": "S256",
        }))
        .send()
        .await
        .with_context(|| format!("请求 {} 失败", provider.token_url))?;

    let status = response.status();
    let body = response.text().await.unwrap_or_else(|_| String::new());
    if !status.is_success() {
        // 错误体里可能有供应商的说明，但**绝不该带上我们发出去的 verifier**。
        bail!(
            "OAuth 兑换失败（HTTP {status}）：{}",
            truncate_for_error(&body, 300)
        );
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&body).context("OAuth 兑换返回的不是 JSON")?;
    let key = parsed
        .get("key")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("OAuth 兑换响应里没有 key"))?;
    Ok(key.to_owned())
}

/// 错误信息截断：错误会进日志，不该把整段响应体（可能含敏感内容）打进去。
fn truncate_for_error(body: &str, limit: usize) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_owned();
    }
    let head: String = trimmed.chars().take(limit).collect();
    format!("{head}…")
}

/// 走完一次登录：校验 `state` → 兑换 → 落盘。返回是否成功。
pub(crate) async fn complete(state: &str, code: &str) -> Result<String> {
    let Some(login) = take_pending(state) else {
        bail!("这次登录已经过期或不存在，请重新发起");
    };
    match exchange_code(login.provider_id, code, &login.verifier).await {
        Ok(key) => {
            store(login.provider_id, &key)?;
            Ok(login.provider_id.to_owned())
        }
        Err(error) => {
            // 兑换失败把这条放回去：用户可能只是粘错了一次，不该被迫重点一遍授权。
            restore_pending(state, login);
            Err(error)
        }
    }
}

/// 直接吃"用户粘回来的那串"：解析 → [`complete`]。
pub(crate) async fn complete_from_redirect(input: &str) -> Result<String> {
    let (code, state) =
        parse_redirect(input).ok_or_else(|| anyhow::anyhow!("没能从这串内容里认出授权码"))?;
    let Some(state) = state else {
        bail!("这段内容里没有 state，无法确认是哪一次登录；请粘贴完整的回调 URL");
    };
    complete(&state, &code).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **PKCE 的算法必须与 RFC 7636 的样例对拍。**
    ///
    /// 用附录 B 给的那对值：verifier 是那串固定字符串，challenge 必须是它 SHA-256 的
    /// base64url（无填充）。写错填充、写错字母表（`+`/`/` 而非 `-`/`_`）都会在这里红。
    #[test]
    fn pkce_challenge_matches_the_rfc_7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    /// verifier 必须落在 RFC 允许的 43–128 个 unreserved 字符里，且每次不同。
    #[test]
    fn pkce_verifiers_are_unreserved_and_unique() {
        let first = pkce_verifier();
        let second = pkce_verifier();
        assert_ne!(first, second, "两次生成的 verifier 不该相同");
        for value in [&first, &second] {
            assert!(
                (43..=128).contains(&value.len()),
                "verifier 长度 {} 超出 RFC 7636 的范围",
                value.len()
            );
            assert!(
                value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c)),
                "verifier 含 unreserved 之外的字符: {value}"
            );
        }
    }

    #[test]
    fn authorize_url_carries_pkce_and_the_callback() {
        let (state, authorize) =
            begin("openrouter", "http://127.0.0.1:6098").expect("应能开始登录");
        let parsed = url::Url::parse(&authorize).expect("授权地址应是合法 URL");
        assert_eq!(
            parsed.origin().ascii_serialization(),
            "https://openrouter.ai"
        );
        assert_eq!(parsed.path(), "/auth");
        let params: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            params.get("callback_url").map(String::as_str),
            Some(format!("http://127.0.0.1:6098/oauth/callback/{state}").as_str())
        );
        let challenge = params.get("code_challenge").expect("要带 code_challenge");
        assert!(!challenge.is_empty());
        // challenge 必须就是这次 pending 里那个 verifier 的摘要——不是另算一个。
        let login = take_pending(&state).expect("state 应能兑现");
        assert_eq!(
            pkce_challenge(&login.verifier),
            *challenge,
            "URL 里的 challenge 必须正是这次 verifier 的摘要，否则兑换会被供应商拒绝"
        );
    }

    #[test]
    fn pending_state_is_single_use() {
        let (state, _) = begin("openrouter", "http://127.0.0.1:6098").expect("开始登录");
        assert!(take_pending(&state).is_some(), "第一次应取到");
        assert!(take_pending(&state).is_none(), "取走即作废，不能重放");
    }

    #[test]
    fn unknown_provider_is_rejected() {
        assert!(provider("nope").is_none());
        assert!(begin("nope", "http://127.0.0.1:6098").is_err());
        assert!(store("nope", "key").is_err());
    }

    /// 粘贴回来的三种形态都要认出来：完整 URL、被截断的 `code=` 片段、裸码。
    ///
    /// 这一格是给**没有隧道**的运维用的：浏览器打不开 `127.0.0.1:6098`，他只能把地址栏
    /// 那串复制回来。认不出来就等于这条路走不通。
    #[test]
    fn pasted_redirects_are_parsed_in_all_three_shapes() {
        let full = "http://127.0.0.1:6098/oauth/callback/abc123?code=THE_CODE";
        assert_eq!(
            parse_redirect(full),
            Some(("THE_CODE".to_owned(), Some("abc123".to_owned())))
        );
        // 带 state 查询参数的那一种。
        let with_state = "http://127.0.0.1:6098/oauth/callback/x?code=C2&state=st2";
        assert_eq!(
            parse_redirect(with_state),
            Some(("C2".to_owned(), Some("st2".to_owned())))
        );
        // 片段。
        assert_eq!(
            parse_redirect("code=C3&state=st3"),
            Some(("C3".to_owned(), Some("st3".to_owned())))
        );
        // 裸码。
        assert_eq!(
            parse_redirect("  BARE_CODE  "),
            Some(("BARE_CODE".to_owned(), None))
        );
        assert_eq!(parse_redirect("   "), None);
    }

    /// 每条用例自己的临时目录——**绝不碰进程级环境变量**。
    ///
    /// 曾用 `set_var("KOVI_READY_FILE", …)` 把运行时目录指过去，代价是并行跑全量时
    /// **随机一条别的用例**变红（每次还不是同一条）：那是进程全局，谁都看得见。
    /// 本仓库 `ServerConfig::resolve_api_key` 的注释早就记过这条坑。
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("kovi-oauth-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 凭据落盘 → 读回 → 权限 0600；`forget` 之后读不到。
    ///
    /// 用独立临时目录，避免碰到真实的 `runtime/oauth.json`。
    #[test]
    fn credentials_round_trip_and_are_not_world_readable() {
        let dir = temp_dir("roundtrip");
        let path = credential_path_in(&dir);

        assert!(load_at(&path, "openrouter").is_none(), "一开始不该有凭据");
        store_at(&path, "openrouter", "  sk-test-key  ").expect("应能落盘");
        let loaded = load_at(&path, "openrouter").expect("应能读回");
        assert_eq!(loaded.api_key, "sk-test-key", "落盘时该去掉首尾空白");
        assert_eq!(loaded.provider_name, "OpenRouter");
        assert!(load_at(&path, "openrouter").is_some());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("凭据文件应存在")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "凭据文件含可直接使用的 key，必须是 0600（实际 {mode:o}）"
            );
        }

        assert!(forget_at(&path, "openrouter").expect("应能删除"));
        assert!(
            load_at(&path, "openrouter").is_none(),
            "删掉之后不该还认得出"
        );
        assert!(!forget_at(&path, "openrouter").expect("再删一次也不报错"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 空 key 必须被拒绝——否则一次失败的兑换会写进一条"看着像登录成功"的空凭据。
    #[test]
    fn empty_credentials_are_refused() {
        let dir = temp_dir("empty");
        let path = credential_path_in(&dir);
        assert!(store_at(&path, "openrouter", "   ").is_err());
        assert!(load_at(&path, "openrouter").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 错误信息截断：整段响应体不该进日志。
    #[test]
    fn error_bodies_are_truncated() {
        let long = "x".repeat(1000);
        let rendered = truncate_for_error(&long, 300);
        assert!(rendered.chars().count() <= 301, "截断后不该超过上限");
        assert!(rendered.ends_with('…'));
        assert_eq!(truncate_for_error("  short  ", 300), "short");
    }
}
