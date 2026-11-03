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
use std::time::{Duration as StdDuration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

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
    /// 这次登录要新增的账号叫什么（可选备注名）。
    ///
    /// 存在**这里**而不是兑换那一刻的入参上：网页登录那条路是浏览器自己去回调的，
    /// 兑换发生时前端早就把请求发出去了，只有"发起登录时"那一次能拿到人填的备注名。
    pub label: Option<String>,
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
/// `/oauth/callback/<state>`，`state` 随机且一次性。`label` 是这次要新增的账号的备注名
/// （可空），它跟着 `state` 一起存着，等兑换成功时落到那个新账号上。
pub(crate) fn begin(
    provider_id: &str,
    callback_base: &str,
    label: Option<&str>,
) -> Result<(String, String)> {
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
            label: label
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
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

/// 落盘的一条凭据，同时也是**一个账号**。
///
/// 多账号是后加的（2026-10-02）：同一家供应商能登好几个账号（大号 + 小号 + 备用），
/// 后台能来回切；而在这之前一家只能有一条凭据，换账号只能"退出登录再登一次"。
/// 现在的形状是：
///
/// ```json
/// {"providers":{"openrouter":{
///   "active":"<account_id>",
///   "accounts":[{"id":"<id>","label":"默认","api_key":"…","obtained_at":"…"}]
/// }}}
/// ```
///
/// `id` 与 `label` 都带 `#[serde(default)]`：**旧格式里没有这两项**（见 [`ProviderEntry`]），
/// 缺了要能读出来，而不是把整份文件判成坏的。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct StoredCredential {
    /// 账号的稳定标识，只由我们自己生成（随机），接口里用它指代一个账号。
    ///
    /// 旧格式没有这一项，读出来时**按 key 派生**一个（见 [`synthesized_id`]）：随机一个
    /// 的话每次读都变，"切到这个账号"就永远指不到它。
    #[serde(default)]
    pub id: String,
    /// 人写的备注名（"小号"、"同事的"）。空串＝没写。
    #[serde(default)]
    pub label: String,
    /// 换回来的 API key。**这是密钥，任何日志与接口都不得回显。**
    pub api_key: String,
    pub obtained_at: DateTime<Utc>,
    /// 供应商展示名，落盘时记下来是为了让人打开文件就能看懂这是哪家。
    #[serde(default)]
    pub provider_name: String,
}

/// 一家供应商的全部账号，以及当前正在使用的是哪一个。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProviderAccounts {
    /// 当前使用的账号 id。
    #[serde(default)]
    active: Option<String>,
    /// **这一项刻意不给 `#[serde(default)]`。** 正是"必须真的有 accounts 数组"把新格式与
    /// 旧格式区分开；给了默认值之后任何 JSON 对象都能落进这一支，于是旧格式会被静默读成
    /// "这家有零个账号"——那是最坏的一种读坏：文件明明在，人却登不进去，还没有任何报错。
    accounts: Vec<StoredCredential>,
}

/// 文件里一家供应商的那一格。**两种形状都必须能读。**
///
/// 线上那份 `runtime/oauth.json`（2026-10-02 之前写下的）是旧形状：一家一条凭据，
/// 没有 `accounts`。那是用户当时唯一能用的凭据，读坏了就等于让人登不进去——所以这里
/// 不是"顺手兼容一下"，是硬性要求，并且有用例拿**旧格式原文**直接喂进来守着。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum ProviderEntry {
    /// 新格式：一家多个账号。
    Multi(ProviderAccounts),
    /// **旧格式**：一家一条凭据 = 只有一个账号，且它就是这个供应商当前使用的账号。
    Legacy(StoredCredential),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CredentialFile {
    #[serde(default)]
    providers: HashMap<String, ProviderEntry>,
}

/// 新账号的 id：随机，不与 key 相关（否则换个账号就能从 id 反推点什么）。
fn new_account_id() -> String {
    Uuid::new_v4().simple().to_string()
}

/// 旧格式（或手写的新格式）里那条没有 id 的凭据：**按 key 派生一个稳定的 id**。
///
/// 必须是确定的：同一个文件读两次要得到同一个 id，否则列表里那个"切换"按钮指向的
/// 是一个每次都变的影子。v5 是"命名空间 + 名字"的 SHA-1，输入是 key 本身，
/// 输出不泄漏 key（它是单向的，且 122 bit 的取值空间里撞不出可利用的规律）。
fn synthesized_id(api_key: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, api_key.as_bytes())
        .simple()
        .to_string()
}

/// 缺 id 的账号补一个稳定 id。**读路径上唯一的改写**，而且只改内存里的这一份。
fn normalize_account(mut account: StoredCredential) -> StoredCredential {
    if account.id.trim().is_empty() {
        account.id = synthesized_id(&account.api_key);
    }
    account
}

/// 决定这一家当前用的是哪个账号。
///
/// `declared` 来自文件里的 `active`。它可能没写、可能是空串、也可能指向一个**已经不在
/// 列表里的账号**（手改过文件，或者那个账号刚被删掉）。这三种情况一律回退到第一个，
/// 一个都没有时返回 `None`——**这里绝不能 panic，也绝不能因此判定"没有凭据"**：
/// 文件是我们自己写的，但它是磁盘上的数据，不是编译期能保证的东西。
fn resolve_active(declared: Option<&str>, accounts: &[StoredCredential]) -> Option<String> {
    let declared = declared.map(str::trim).filter(|id| !id.is_empty());
    if let Some(id) = declared
        && let Some(account) = accounts.iter().find(|account| account.id == id)
    {
        return Some(account.id.clone());
    }
    accounts.first().map(|account| account.id.clone())
}

/// 把文件里的一格读成统一形态：一串账号 + 当前用的是哪一个。
///
/// **读取是只读的**：`GET /api/oauth/providers` 不该顺手改用户的文件（只读挂载、
/// 权限收紧、"读一次就变样"的意外都从这里来）。真正的落盘迁移发生在下一次写入
/// （`store_account` / `activate` / `remove_account` 都会把这一格写成新格式）。
fn accounts_of(entry: &ProviderEntry) -> ProviderAccounts {
    let (declared, raw): (Option<String>, Vec<StoredCredential>) = match entry {
        ProviderEntry::Multi(multi) => (multi.active.clone(), multi.accounts.clone()),
        // 旧格式：那唯一的一条就是当前使用的（`declared` 留空，由 resolve_active 落到它）。
        ProviderEntry::Legacy(credential) => (None, vec![credential.clone()]),
    };
    let accounts: Vec<StoredCredential> = raw
        .into_iter()
        .map(normalize_account)
        // 空 key 不算一个账号：它只可能是一次写坏的一半，列在页面上只会让人以为
        // 多了一个能用的，点过去还会把模型弄哑。
        .filter(|account| !account.api_key.trim().is_empty())
        .collect();
    ProviderAccounts {
        active: resolve_active(declared.as_deref(), &accounts),
        accounts,
    }
}

/// 给接口与页面看的一个账号：**这里没有 `api_key`，也不该有**。
///
/// 单独一个类型不是洁癖：`GET /api/oauth/providers` 会把这一串直接序列化出去，而
/// [`StoredCredential`] 里带着一把可直接使用的密钥。类型里没有那个字段，"哪天忘了
/// 脱敏"这件事就不可能发生（另有一条用例把整段响应序列化出来，断言里面找不到 key）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountSummary {
    pub id: String,
    pub label: String,
    pub obtained_at: DateTime<Utc>,
    /// 是不是这一家当前正在使用的那一个。
    pub active: bool,
}

/// 把一条凭据包成"当前使用的那个账号"的摘要。
///
/// 三个调用方（刚落盘的、刚切过去的、文件里此刻生效的）要的都是这一种；[`summarize`]
/// 拿它当底，再按 `active` 逐个改。
fn summary_of(account: &StoredCredential) -> AccountSummary {
    AccountSummary {
        id: account.id.clone(),
        label: account.label.clone(),
        obtained_at: account.obtained_at,
        active: true,
    }
}

fn summarize(accounts: &ProviderAccounts) -> Vec<AccountSummary> {
    accounts
        .accounts
        .iter()
        .map(|account| {
            let mut summary = summary_of(account);
            summary.active = accounts.active.as_deref() == Some(account.id.as_str());
            summary
        })
        .collect()
}

/// 删掉一个账号之后发生了什么。
///
/// **接口必须把"接下来用哪个"说清楚**：凭据文件一改就生效（`ServerConfig::resolved_api_key`
/// 每次都重新读），删掉正在用的那个等于当场换了一把钥匙。不说清楚，留下的现象就是最难查的
/// 那种"我什么都没动，它忽然就不回话了"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Removal {
    /// 真的删掉了（`false` = 这个 id 本来就不在这家下面，什么都没改）。
    pub removed: bool,
    /// 删掉的是不是"当时正在使用"的那一个。
    pub was_active: bool,
    /// 删完之后正在使用的是哪个（一个都不剩时是 `None`）。
    pub active: Option<AccountSummary>,
    /// 这家还剩几个账号。
    pub remaining: usize,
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
///
/// **必须是原子替换**（临时文件 + `rename`），与仓库里另两处私有文件同一条纪律
/// （`admin::config_api::write_atomically_private`、`group_access` 的名单文件）。
///
/// 为什么这一处不能直接 `O_TRUNC` 写目标文件（2026-10-03 评审 §9.1）：
///
/// 1. `open(..., O_TRUNC)` 在**打开那一刻**就把已有内容清零，与后面写成功与否无关。
///    一次失败的"添加账户"（磁盘满 / EIO / 只读目录）会把同一份文件里的**其它账号
///    一起清掉**，而这份凭据没有任何备份。
/// 2. `load()` 在**每一次模型调用**上都会重新读这个文件（`ServerConfig::resolved_api_key`
///    每次都读）。写入过程中存在"文件为 0 字节"的窗口，此刻正在取密钥的那次调用会
///    把空文件当成"没有凭据"（见 [`read_file_at`] 的空文件分支）⇒ 偶发的
///    "未配置主模型密钥"，且极难复现。
///
/// `rename` 在同一目录内是原子的，所以读者要么看到旧内容、要么看到新内容。
fn write_file_at(path: &std::path::Path, file: &CredentialFile) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建 {} 失败", parent.display()))?;
    }
    let body = serde_json::to_vec_pretty(file).context("序列化 OAuth 凭据失败")?;
    // 临时文件名带进程号：同机多进程时共用 `.tmp` 会互相踩（`group_access` 的注释）。
    let temp = path.with_extension(format!("json.tmp.{}", std::process::id()));

    let write = || -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // 文件从出现的第一刻就是 0600，中间没有"先建后 chmod"的窗口。
            options.mode(0o600);
        }
        let mut handle = options
            .open(&temp)
            .with_context(|| format!("写入 {} 失败", temp.display()))?;
        handle
            .write_all(&body)
            .with_context(|| format!("写入 {} 失败", temp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("收紧 {} 权限失败", temp.display()))?;
        }
        std::fs::rename(&temp, path).with_context(|| format!("替换 {} 失败", path.display()))?;
        Ok(())
    };

    let result = write();
    if result.is_err() {
        // 失败时不留垃圾；目标文件仍是替换前那一份（内容完整）。
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// 读取某家供应商**当前使用**的那个账号的凭据。
///
/// 返回值就是"这一轮该用哪把 key"，所以 [`crate::config::ServerConfig::resolved_api_key`]
/// 完全不必知道多账号这回事——它拿到的永远是当前在用的那一个。一个账号都没有时是 `None`。
pub(crate) fn load(provider_id: &str) -> Option<StoredCredential> {
    load_at(&credential_path(), provider_id)
}

/// 凭据文件**读不出来**时的最近一次上报时刻。
///
/// 为什么必须节流：`load` 在每一次模型调用上都会走（`resolved_api_key` 每次都读文件），
/// 逐次打一行 `[ERROR]` 会把这条结论自己淹掉——2026-09-23 那次两天没有人发现模型全站
/// 不可用，成因之一就是"同一条错误被每个调用点各说一遍"（全量评审 §1.2）。
static LAST_READ_ERROR_AT: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

/// 同一条读失败最多每 10 分钟说一次。
const READ_ERROR_REPORT_WINDOW: StdDuration = StdDuration::from_secs(600);

/// 把"凭据文件读不出来"报出来（节流）。
///
/// 这是**唯一**会把这类失败说出口的地方：读路径返回 `None` 之后，上层只会看到
/// "这台机器上没有凭据"，而面板与健康检查都会照着那句话去说——文件坏掉时那句
/// 是错的（凭据很可能还在，只是 JSON 截断了），所以必须在源头留一行。
fn report_read_error(path: &std::path::Path, error: &anyhow::Error) {
    let now = Instant::now();
    let Ok(mut last) = LAST_READ_ERROR_AT.lock() else {
        return;
    };
    if last.is_some_and(|at| now.duration_since(at) < READ_ERROR_REPORT_WINDOW) {
        return;
    }
    *last = Some(now);
    eprintln!(
        "[ERROR] OAuth 凭据文件读不出来，本次按「没有凭据」处理（{}）——\
         若是文件损坏或属主漂移，去这里看一眼；密钥来源会因此回落到环境变量: {error}",
        path.display()
    );
}

/// 从已解析的凭据文件里挑出这一家当前在用的账号（读路径与诊断路径共用同一份选法）。
fn select_active(file: CredentialFile, provider_id: &str) -> Option<StoredCredential> {
    let accounts = accounts_of(file.providers.get(provider_id)?);
    let active = accounts.active?;
    accounts
        .accounts
        .into_iter()
        .find(|account| account.id == active)
}

/// 指定路径下的读取（用例用）。
///
/// **"没有凭据"与"读不出来"在这里合流成 `None`**——这是给取密钥那条热路径用的
/// 签名，它只需要"有没有可用凭据"。读失败会由 [`report_read_error`] 说一次；
/// 需要区分两者的调用方用 [`load_at_checked`]（诊断 / 面板）。
pub(crate) fn load_at(path: &std::path::Path, provider_id: &str) -> Option<StoredCredential> {
    match load_at_checked(path, provider_id) {
        Ok(found) => found,
        Err(error) => {
            report_read_error(path, &error);
            None
        }
    }
}

/// 与 [`load_at`] 同一份读取，但把"读不出来"如实返回。
///
/// 为什么要有它：调用方要能把"这台机器上没有凭据"（`Ok(None)`，面板该提示去登录）
/// 与"凭据文件坏了"（`Err`，面板该提示去看文件）分开说。以前两者同形，于是唯一的
/// 报错点落在被坏文件挡住的**写路径**上——要一次完整 OAuth 往返之后才现形。
pub(crate) fn load_at_checked(
    path: &std::path::Path,
    provider_id: &str,
) -> Result<Option<StoredCredential>> {
    Ok(select_active(read_file_at(path)?, provider_id))
}

/// 某家供应商的全部账号（**没有 key**），当前使用的那一个带 `active = true`。
///
/// 用例用的包装：读不到文件或这一家一个账号都没有时返回空表。生产路径走
/// [`accounts_at_checked`]——`GET /api/oauth/providers` 要把坏文件报成
/// `credential_error`，不能在这里吞掉。
///
/// 文件**坏了**也会说一次（节流），见 [`report_read_error`]。
#[cfg(test)]
pub(crate) fn accounts_at(path: &std::path::Path, provider_id: &str) -> Vec<AccountSummary> {
    match accounts_at_checked(path, provider_id) {
        Ok(accounts) => accounts,
        Err(error) => {
            report_read_error(path, &error);
            Vec::new()
        }
    }
}

/// 列出某家供应商的账号；文件读不出来时返回 `Err`（面板要和"没有账号"分开说）。
pub(crate) fn accounts_at_checked(
    path: &std::path::Path,
    provider_id: &str,
) -> Result<Vec<AccountSummary>> {
    let file = read_file_at(path)?;
    Ok(file
        .providers
        .get(provider_id)
        .map(|entry| summarize(&accounts_of(entry)))
        .unwrap_or_default())
}

/// 没给备注名时给一个认得出的默认名：第一个叫「默认」，之后按序号。
fn default_label(existing: &[StoredCredential]) -> String {
    if existing.is_empty() {
        "默认".to_owned()
    } else {
        format!("账号 {}", existing.len() + 1)
    }
}

/// 落盘一个**新账号**，并把它设为当前使用的那个（登录一次表达的正是"就用这一把"）。
///
/// 注意这里是**新增**而不是覆盖：同一家登录第二次会多出一个账号，而不是把上一个顶掉。
/// 这正是多账号的用途——大号、小号、备用都留着，随时切。
pub(crate) fn store_account(
    provider_id: &str,
    api_key: &str,
    label: Option<&str>,
) -> Result<AccountSummary> {
    store_account_at(&credential_path(), provider_id, api_key, label)
}

/// 指定路径下的落盘（用例用）。
pub(crate) fn store_account_at(
    path: &std::path::Path,
    provider_id: &str,
    api_key: &str,
    label: Option<&str>,
) -> Result<AccountSummary> {
    let provider = provider(provider_id)
        .ok_or_else(|| anyhow::anyhow!("未知的 OAuth 供应商: {provider_id}"))?;
    let api_key = api_key.trim();
    if api_key.is_empty() {
        bail!("换回来的凭据为空，拒绝落盘");
    }
    let mut file = read_file_at(path)?;
    let mut current = file
        .providers
        .get(provider_id)
        .map(accounts_of)
        .unwrap_or_default();
    let account = StoredCredential {
        id: new_account_id(),
        label: label
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| default_label(&current.accounts)),
        api_key: api_key.to_owned(),
        obtained_at: Utc::now(),
        provider_name: provider.display_name.to_owned(),
    };
    let summary = summary_of(&account);
    current.accounts.push(account);
    current.active = Some(summary.id.clone());
    // 写回时一律落到新格式：旧格式的迁移就发生在这一次写入上（读取本身不动磁盘）。
    file.providers
        .insert(provider_id.to_owned(), ProviderEntry::Multi(current));
    write_file_at(path, &file)?;
    Ok(summary)
}

/// 切换某一家当前使用的账号。
///
/// 返回切过去的那个账号；**这个 id 不在这家下面时返回 `None`，且一个字节都不写**
/// （另一个标签页刚把它删掉、或者界面拿的是旧列表，都该得到"没有改动"而不是一次误写）。
pub(crate) fn activate(provider_id: &str, account_id: &str) -> Result<Option<AccountSummary>> {
    let switched = activate_at(&credential_path(), provider_id, account_id)?;
    if switched.is_some() {
        // 换号等于换钥匙：旧号的连续失败不能继续挡新号。
        crate::host::llm::health::reset_state();
    }
    Ok(switched)
}

/// 指定路径下的切换（用例用）。
pub(crate) fn activate_at(
    path: &std::path::Path,
    provider_id: &str,
    account_id: &str,
) -> Result<Option<AccountSummary>> {
    let account_id = account_id.trim();
    let mut file = read_file_at(path)?;
    let Some(entry) = file.providers.get(provider_id) else {
        return Ok(None);
    };
    let mut current = accounts_of(entry);
    let Some(account) = current
        .accounts
        .iter()
        .find(|account| account.id == account_id)
    else {
        return Ok(None);
    };
    let summary = summary_of(account);
    if current.active.as_deref() == Some(account_id) {
        // 已经是在用的那一个：不写盘。写一次会改 mtime，而"文件动过了"对别的东西是有信号的。
        return Ok(Some(summary));
    }
    current.active = Some(account_id.to_owned());
    file.providers
        .insert(provider_id.to_owned(), ProviderEntry::Multi(current));
    write_file_at(path, &file)?;
    Ok(Some(summary))
}

/// 删掉某家的一个账号，并说清楚**接下来用哪个**。
///
/// 删的正好是当前使用的那个时，回退顺序与 [`resolve_active`] 完全一致（剩下的第一个）——
/// 判定只有一份，别处不该另写一个"删完之后该用谁"。
pub(crate) fn remove_account(provider_id: &str, account_id: &str) -> Result<Removal> {
    let removal = remove_account_at(&credential_path(), provider_id, account_id)?;
    if removal.removed {
        // 删掉当前账号会当场换钥匙（resolve_active 回退到下一个）。
        crate::host::llm::health::reset_state();
    }
    Ok(removal)
}

/// 指定路径下的删除（用例用）。
pub(crate) fn remove_account_at(
    path: &std::path::Path,
    provider_id: &str,
    account_id: &str,
) -> Result<Removal> {
    let account_id = account_id.trim();
    let mut file = read_file_at(path)?;
    let mut current = file
        .providers
        .get(provider_id)
        .map(accounts_of)
        .unwrap_or_default();
    let active_before = current.active.clone();
    let before = current.accounts.len();
    current.accounts.retain(|account| account.id != account_id);
    if current.accounts.len() == before {
        // 删一个本来就不在的账号**不是错误**：两个标签页里都点过一次删除、或者照着
        // 一份旧列表点了一下，都该得到"没有改动"，而不是 500。
        return Ok(Removal {
            removed: false,
            was_active: false,
            active: active_of(&current),
            remaining: before,
        });
    }
    // 删掉当前使用的那个等于当场换钥匙，所以 active 必须跟着重算（而不是留一个悬空的 id）。
    current.active = resolve_active(active_before.as_deref(), &current.accounts);
    let remaining = current.accounts.len();
    if remaining == 0 {
        // 一个都不剩：整格摘掉，别在文件里留一个空壳（`"openrouter": {}` 那种）。
        file.providers.remove(provider_id);
    } else {
        file.providers.insert(
            provider_id.to_owned(),
            ProviderEntry::Multi(current.clone()),
        );
    }
    write_file_at(path, &file)?;
    Ok(Removal {
        removed: true,
        was_active: active_before.as_deref() == Some(account_id),
        active: active_of(&current),
        remaining,
    })
}

/// 这一家此刻正在用的那个账号（没有就是 `None`）。
fn active_of(accounts: &ProviderAccounts) -> Option<AccountSummary> {
    let active = accounts.active.as_deref()?;
    accounts
        .accounts
        .iter()
        .find(|account| account.id == active)
        .map(summary_of)
}

/// 删掉某家的**全部**账号（退出登录）。返回**真的删掉了几个**。
///
/// 返回条数而不是 bool：接口要靠它说清"这一次到底删掉了什么"（一个都没有时删了 0 个，
/// 而不是含糊的"成功"）。想只删一个用 [`remove_account`]。
pub(crate) fn forget(provider_id: &str) -> Result<usize> {
    let removed = forget_at(&credential_path(), provider_id)?;
    if removed > 0 {
        crate::host::llm::health::reset_state();
    }
    Ok(removed)
}

/// 指定路径下的删除（用例用）。
pub(crate) fn forget_at(path: &std::path::Path, provider_id: &str) -> Result<usize> {
    let mut file = read_file_at(path)?;
    let removed = match file.providers.get(provider_id) {
        Some(entry) => accounts_of(entry).accounts.len(),
        None => 0,
    };
    if removed > 0 {
        file.providers.remove(provider_id);
        write_file_at(path, &file)?;
    }
    Ok(removed)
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

/// 一次走完的登录：哪一家、新增了哪个账号（**里面没有 key**）。
///
/// 返回结构而不是一个 provider id：两个调用方（浏览器回调页与粘贴那条路）都要说出
/// "新增的账号叫什么"，而账号的 id 与备注名只有这里知道。
#[derive(Debug, Clone)]
pub(crate) struct CompletedLogin {
    pub provider_id: String,
    pub account: AccountSummary,
}

/// 走完一次登录：校验 `state` → 兑换 → **新增一个账号**并设为当前使用。
///
/// `label` 是这一次额外给的备注名（粘贴那条路可以带上）；它优先于发起登录时记下的那个。
pub(crate) async fn complete(
    state: &str,
    code: &str,
    label: Option<&str>,
) -> Result<CompletedLogin> {
    let Some(login) = take_pending(state) else {
        bail!("这次登录已经过期或不存在，请重新发起");
    };
    match exchange_code(login.provider_id, code, &login.verifier).await {
        Ok(key) => {
            let label = label.or(login.label.as_deref());
            let account = store_account(login.provider_id, &key, label)?;
            // 新账号成了当前使用的那一个：把旧号的冷却清掉。
            crate::host::llm::health::reset_state();
            Ok(CompletedLogin {
                provider_id: login.provider_id.to_owned(),
                account,
            })
        }
        Err(error) => {
            // 兑换失败把这条放回去：用户可能只是粘错了一次，不该被迫重点一遍授权。
            restore_pending(state, login);
            Err(error)
        }
    }
}

/// 直接吃"用户粘回来的那串"：解析 → [`complete`]。
pub(crate) async fn complete_from_redirect(
    input: &str,
    label: Option<&str>,
) -> Result<CompletedLogin> {
    let (code, state) =
        parse_redirect(input).ok_or_else(|| anyhow::anyhow!("没能从这串内容里认出授权码"))?;
    let Some(state) = state else {
        bail!("这段内容里没有 state，无法确认是哪一次登录；请粘贴完整的回调 URL");
    };
    complete(&state, &code, label).await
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
            begin("openrouter", "http://127.0.0.1:6098", None).expect("应能开始登录");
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
        let (state, _) = begin("openrouter", "http://127.0.0.1:6098", None).expect("开始登录");
        assert!(take_pending(&state).is_some(), "第一次应取到");
        assert!(take_pending(&state).is_none(), "取走即作废，不能重放");
    }

    /// 发起登录时填的备注名要跟着 `state` 一起存下来：网页登录那条路的兑换发生在
    /// **浏览器回调里**，那一刻拿不到前端手里的输入，只有"发起登录"那一次能拿到它。
    #[test]
    fn the_label_rides_along_with_the_pending_login() {
        let (state, _) =
            begin("openrouter", "http://127.0.0.1:6098", Some("  小号  ")).expect("开始登录");
        assert_eq!(
            take_pending(&state)
                .expect("state 应能兑现")
                .label
                .as_deref(),
            Some("小号"),
            "备注名要去掉首尾空白后带回"
        );
        let (blank, _) =
            begin("openrouter", "http://127.0.0.1:6098", Some("   ")).expect("开始登录");
        assert!(
            take_pending(&blank)
                .expect("state 应能兑现")
                .label
                .is_none(),
            "只填空格等于没填"
        );
    }

    #[test]
    fn unknown_provider_is_rejected() {
        assert!(provider("nope").is_none());
        assert!(begin("nope", "http://127.0.0.1:6098", None).is_err());
        assert!(store_account("nope", "key", None).is_err());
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
        // **先清空再建。** 上一次跑到中途炸掉（变异验证里就有这种轮）会把这个目录连同
        // 里面的 `oauth.json` 留在原地，而下次跑到同一个 pid 时，用例会从一份"上辈子"
        // 的凭据文件开始——症状是随机某一条红，且单跑永远绿。
        let _ = std::fs::remove_dir_all(&dir);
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
        let stored =
            store_account_at(&path, "openrouter", "  sk-test-key  ", None).expect("应能落盘");
        let loaded = load_at(&path, "openrouter").expect("应能读回");
        assert_eq!(loaded.api_key, "sk-test-key", "落盘时该去掉首尾空白");
        assert_eq!(loaded.provider_name, "OpenRouter");
        assert_eq!(loaded.id, stored.id, "读回来的必须是刚写下的那个账号");
        assert_eq!(loaded.label, "默认", "没给备注名时给一个认得出的默认名");
        assert!(load_at(&path, "openrouter").is_some());

        assert_permissions_are_0600(&path);

        assert_eq!(forget_at(&path, "openrouter").expect("应能删除"), 1);
        assert!(
            load_at(&path, "openrouter").is_none(),
            "删掉之后不该还认得出"
        );
        assert_eq!(forget_at(&path, "openrouter").expect("再删一次也不报错"), 0);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// **写失败不能动到已有凭据。**
    ///
    /// 2026-10-03 评审 §9.1：这一处原来是 `open(target, O_TRUNC)` 直接写目标文件——
    /// `O_TRUNC` 在**打开那一刻**就清空，与后面写成功与否无关。于是磁盘满 / EIO /
    /// 只读目录这类失败会把同一份文件里的**其它账号一起清掉**（这份凭据没有备份），
    /// 而且 `load()` 在每次模型调用上都会读它，写入窗口里那次调用会读到 0 字节文件、
    /// 当成"没有凭据"。
    ///
    /// 构造一个**必然失败**的写：目录设为不可写 ⇒ 临时文件建不出来。
    /// 旧实现会在同一个目录里直接 `O_TRUNC` 目标文件（那只要求文件可写，目录只读
    /// 挡不住它），于是这一写会"成功"并把旧凭据换掉 ⇒ 下面的断言红。
    #[test]
    fn a_failed_write_keeps_the_previous_credentials() {
        // 权限位是 unix 语义；本仓库只在 Linux / macOS 上跑（CI 是 ubuntu）。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let dir = temp_dir("atomic-write");
            let path = credential_path_in(&dir);
            store_account_at(&path, "openrouter", "sk-or-v1-keep-me", Some("保留"))
                .expect("先写一份");
            let before = std::fs::read(&path).expect("读回旧凭据");

            let mut read_only = std::fs::metadata(&dir).expect("目录元数据").permissions();
            read_only.set_mode(0o500);
            std::fs::set_permissions(&dir, read_only).expect("收紧目录权限");
            // root 不受权限位约束，那种环境下这一格验不了（CI 与本机都不是 root）。
            if std::fs::write(dir.join("probe"), b"x").is_ok() {
                let _ = std::fs::remove_file(dir.join("probe"));
                let mut restore = std::fs::metadata(&dir).expect("目录元数据").permissions();
                restore.set_mode(0o700);
                std::fs::set_permissions(&dir, restore).expect("还原目录权限");
                std::fs::remove_dir_all(&dir).ok();
                println!("[SKIP] 以 root 运行，权限位挡不住写入，这一格无法验证");
                return;
            }

            let result = store_account_at(&path, "openrouter", "sk-or-v1-new", Some("新的"));
            let mut restore = std::fs::metadata(&dir).expect("目录元数据").permissions();
            restore.set_mode(0o700);
            std::fs::set_permissions(&dir, restore).expect("还原目录权限");

            assert!(result.is_err(), "目录不可写时这一写必须失败");
            let after = std::fs::read(&path).expect("旧凭据必须还在原处");
            assert_eq!(after, before, "写失败不能改到已有凭据（O_TRUNC 会先清空）");
            let residue: Vec<String> = std::fs::read_dir(&dir)
                .expect("列目录")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".tmp."))
                .collect();
            assert!(residue.is_empty(), "失败后不该留下临时文件：{residue:?}");

            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// 空 key 必须被拒绝——否则一次失败的兑换会写进一条"看着像登录成功"的空凭据。
    #[test]
    fn empty_credentials_are_refused() {
        let dir = temp_dir("empty");
        let path = credential_path_in(&dir);
        assert!(store_account_at(&path, "openrouter", "   ", None).is_err());
        assert!(load_at(&path, "openrouter").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 凭据文件含可直接使用的 key，权限必须是 0600。
    ///
    /// 新加的多账号写入路径与原来共用 [`write_file_at`]，这条断言跟着它走：多账号
    /// 读起来再顺手，也不该把文件权限放宽一格。
    fn assert_permissions_are_0600(path: &std::path::Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)
                .expect("凭据文件应存在")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "凭据文件含可直接使用的 key，必须是 0600（实际 {mode:o}）"
            );
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    /// **旧格式原文**：服务器上那份 `runtime/oauth.json` 的真实形状（2026-10-02，
    /// 加多账号之前）。一家一条凭据——没有 `accounts`、没有 `id`、没有 `active`。
    const LEGACY_FILE: &str = r#"{"providers":{"openrouter":{"api_key":"sk-or-v1-legacy-key","obtained_at":"2026-10-02T08:10:07Z","provider_name":"OpenRouter"}}}"#;

    /// **线上那份旧格式必须继续能读，而且读出来就是"唯一且当前使用的"那个账号。**
    ///
    /// 这是本次改动里唯一不可接受的结果：读坏了就等于把用户唯一能用的凭据弄没，
    /// 人还登不进去。所以这里不构造结构体、不写新格式——**原文喂进去**。
    #[test]
    fn legacy_file_reads_as_the_only_and_active_account() {
        let dir = temp_dir("legacy");
        let path = credential_path_in(&dir);
        std::fs::write(&path, LEGACY_FILE).expect("写入旧格式凭据");

        // 1) 读得出那把 key，字段一个不差。
        let loaded = load_at(&path, "openrouter").expect("旧格式必须能读出来");
        assert_eq!(loaded.api_key, "sk-or-v1-legacy-key");
        assert_eq!(loaded.provider_name, "OpenRouter");
        assert_eq!(loaded.obtained_at.to_rfc3339(), "2026-10-02T08:10:07+00:00");

        // 2) 它就是"唯一且当前使用的"那一个。
        let accounts = accounts_at(&path, "openrouter");
        assert_eq!(accounts.len(), 1, "旧格式读出来只有一个账号");
        assert!(accounts[0].active, "旧格式里那一个就是当前使用的");
        assert!(!accounts[0].id.is_empty(), "要有 id 才切得动");
        // id 必须每次读都一样：否则"切换"按钮指向的是一个每次都变的影子。
        assert_eq!(
            accounts_at(&path, "openrouter")[0].id,
            accounts[0].id,
            "没有 id 的凭据要派生一个稳定的 id"
        );
        let legacy_id = accounts[0].id.clone();

        // 3) **读不改盘**：看一眼不该顺手重写用户的凭据文件。
        let before = std::fs::read_to_string(&path).expect("读文件");
        assert!(load_at(&path, "openrouter").is_some());
        assert_eq!(accounts_at(&path, "openrouter").len(), 1);
        assert_eq!(
            std::fs::read_to_string(&path).expect("再读一次"),
            before,
            "读取路径不能动磁盘"
        );

        // 4) 加第二个账号：**新增**而不是覆盖，新账号接手成为当前使用的。
        let added = store_account_at(&path, "openrouter", "sk-or-v1-second", Some("小号"))
            .expect("新增账号");
        assert_eq!(added.label, "小号");
        assert_eq!(
            load_at(&path, "openrouter").expect("读当前使用的").api_key,
            "sk-or-v1-second",
            "刚登的那个应当接手"
        );

        // 5) **旧账号还在**，而且切回去仍然拿得到原来那把 key。
        let accounts = accounts_at(&path, "openrouter");
        assert_eq!(accounts.len(), 2, "加账号是新增，旧账号不该被顶掉");
        let still_there = accounts
            .iter()
            .find(|account| account.id == legacy_id)
            .expect("旧账号必须还在列表里");
        assert!(!still_there.active, "加完之后当前使用的是新账号");
        assert_eq!(
            still_there.obtained_at.to_rfc3339(),
            "2026-10-02T08:10:07+00:00"
        );
        let switched = activate_at(&path, "openrouter", &legacy_id)
            .expect("切回旧账号")
            .expect("旧账号还在，应能切回去");
        assert_eq!(switched.label, "", "旧格式里没有备注名，读出来就是空的");
        assert_eq!(
            load_at(&path, "openrouter").expect("读当前使用的").api_key,
            "sk-or-v1-legacy-key",
            "旧账号切回来必须还是原来那把 key"
        );

        // 6) 落盘迁移：文件已经是新格式，而旧凭据一个字节都没丢。
        let raw = std::fs::read_to_string(&path).expect("读文件");
        assert!(
            raw.contains("\"accounts\""),
            "写一次之后就应当是新格式：{raw}"
        );
        assert!(
            raw.contains("sk-or-v1-legacy-key"),
            "迁移必须带着旧凭据一起走：{raw}"
        );
        assert!(raw.contains("sk-or-v1-second"));
        assert_permissions_are_0600(&path);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 切换 = 真的换了当前使用的那个；切一个不存在的 id 不写盘、不改状态。
    #[test]
    fn activate_repoints_which_account_is_in_use() {
        let dir = temp_dir("activate");
        let path = credential_path_in(&dir);
        let first = store_account_at(&path, "openrouter", "key-one", Some("大号")).expect("账号一");
        let second =
            store_account_at(&path, "openrouter", "key-two", Some("小号")).expect("账号二");
        assert_eq!(
            load_at(&path, "openrouter").expect("当前使用").api_key,
            "key-two",
            "最后加的那个才是当前使用的"
        );

        let switched = activate_at(&path, "openrouter", &first.id)
            .expect("切换")
            .expect("这个账号在，应能切");
        assert_eq!(switched.label, "大号");
        assert_eq!(
            load_at(&path, "openrouter").expect("当前使用").api_key,
            "key-one",
            "切完之后 load 必须给出被切到的那个账号"
        );
        let accounts = accounts_at(&path, "openrouter");
        assert_eq!(accounts.iter().filter(|account| account.active).count(), 1);
        assert!(
            accounts
                .iter()
                .find(|a| a.id == first.id)
                .expect("大号还在")
                .active
        );
        assert!(
            !accounts
                .iter()
                .find(|a| a.id == second.id)
                .expect("小号还在")
                .active
        );

        // 不存在的 id：既不该写盘，也不该把 active 弄丢。
        let before = std::fs::read_to_string(&path).expect("读文件");
        assert!(
            activate_at(&path, "openrouter", "no-such-account")
                .expect("不该报错")
                .is_none()
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("再读"),
            before,
            "切一个不存在的账号不该动文件"
        );
        assert_eq!(
            load_at(&path, "openrouter").expect("当前使用").api_key,
            "key-one",
            "失败的切换不该改变当前使用的账号"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 删掉当前使用的那个：必须**当场说清接下来用哪个**（文件一改就生效）。
    #[test]
    fn removing_the_active_account_names_the_successor() {
        let dir = temp_dir("remove-active");
        let path = credential_path_in(&dir);
        let first = store_account_at(&path, "openrouter", "key-one", Some("大号")).expect("账号一");
        let second =
            store_account_at(&path, "openrouter", "key-two", Some("小号")).expect("账号二");

        let removal = remove_account_at(&path, "openrouter", &second.id).expect("删除");
        assert!(removal.removed);
        assert!(removal.was_active, "删掉的是当前正在用的那个");
        assert_eq!(removal.remaining, 1);
        let successor = removal.active.expect("还剩一个，应当有接手的");
        assert_eq!(successor.id, first.id, "接手的是剩下的第一个");
        assert_eq!(
            load_at(&path, "openrouter").expect("当前使用").api_key,
            "key-one",
            "删掉当前使用的那个之后，模型取的必须是接手的那把 key"
        );

        // 删掉最后一个：没有接手的了，说清楚。
        let removal = remove_account_at(&path, "openrouter", &first.id).expect("删除");
        assert!(removal.removed && removal.was_active);
        assert_eq!(removal.remaining, 0);
        assert!(removal.active.is_none(), "一个都不剩时不该编一个接手的出来");
        assert!(load_at(&path, "openrouter").is_none());
        assert!(accounts_at(&path, "openrouter").is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 删一个不存在的账号：**不是错误**，也不该动文件。
    #[test]
    fn removing_an_unknown_account_changes_nothing() {
        let dir = temp_dir("remove-unknown");
        let path = credential_path_in(&dir);
        store_account_at(&path, "openrouter", "key-one", None).expect("账号一");
        let before = std::fs::read_to_string(&path).expect("读文件");

        let removal = remove_account_at(&path, "openrouter", "no-such-account").expect("不该报错");
        assert!(!removal.removed, "没删到东西就得如实说");
        assert!(!removal.was_active);
        assert_eq!(removal.remaining, 1);
        assert!(removal.active.is_some(), "当前使用的那个不受影响");
        assert_eq!(
            std::fs::read_to_string(&path).expect("再读"),
            before,
            "不该动文件"
        );

        // 一家根本没有凭据时也一样：0 个，不报错。
        let removal = remove_account_at(&path, "openrouter", "").expect("空 id 也不该报错");
        assert!(!removal.removed);
        assert_eq!(removal.remaining, 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// `active` 指向一个不存在的账号（手改过文件、或者那个账号刚被删）**不能 panic**，
    /// 也不能因此读不出凭据：回退到第一个。
    #[test]
    fn a_dangling_active_heals_to_the_first_account() {
        let dir = temp_dir("dangling");
        let path = credential_path_in(&dir);
        std::fs::write(
            &path,
            r#"{"providers":{"openrouter":{"active":"ghost","accounts":[
                {"id":"a1","label":"一号","api_key":"key-one","obtained_at":"2026-10-02T08:10:07Z"},
                {"id":"a2","label":"二号","api_key":"key-two","obtained_at":"2026-10-02T09:10:07Z"}]}}}"#,
        )
        .expect("写入");

        assert_eq!(
            load_at(&path, "openrouter")
                .expect("悬空的 active 不该把凭据弄丢")
                .api_key,
            "key-one",
            "回退到第一个账号"
        );
        let accounts = accounts_at(&path, "openrouter");
        assert_eq!(accounts.len(), 2);
        assert!(accounts[0].active, "回退之后第一个就是当前使用的");

        // 一个账号都没有：没有凭据，而不是一条错误的凭据。
        std::fs::write(
            &path,
            r#"{"providers":{"openrouter":{"active":"ghost","accounts":[]}}}"#,
        )
        .expect("写入空账号表");
        assert!(load_at(&path, "openrouter").is_none());
        assert!(accounts_at(&path, "openrouter").is_empty());
        // 空 key 的账号不算一个能用的账号。
        std::fs::write(
            &path,
            r#"{"providers":{"openrouter":{"active":"a1","accounts":[
                {"id":"a1","api_key":"   ","obtained_at":"2026-10-02T08:10:07Z"}]}}}"#,
        )
        .expect("写入空 key");
        assert!(
            load_at(&path, "openrouter").is_none(),
            "空 key 不是能用的凭据"
        );
        assert!(
            accounts_at(&path, "openrouter").is_empty(),
            "空 key 不该占一行"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 退出登录 = 删掉这家的**全部**账号，并如实报出删了几个。
    #[test]
    fn forget_removes_every_account_of_the_provider() {
        let dir = temp_dir("forget-all");
        let path = credential_path_in(&dir);
        store_account_at(&path, "openrouter", "key-one", None).expect("账号一");
        store_account_at(&path, "openrouter", "key-two", None).expect("账号二");
        assert_eq!(accounts_at(&path, "openrouter").len(), 2);

        assert_eq!(forget_at(&path, "openrouter").expect("应能删除"), 2);
        assert!(accounts_at(&path, "openrouter").is_empty());
        assert!(load_at(&path, "openrouter").is_none());
        assert_eq!(forget_at(&path, "openrouter").expect("再删一次"), 0);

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
