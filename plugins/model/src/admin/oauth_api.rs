//! **OAuth 登录的后台入口**：点一次登录，换一把长期凭据，不必手抄 API key。
//!
//! 两条路都能走完同一次登录，用哪条取决于浏览器够不够得着这台机器：
//!
//! | 路 | 怎么走 | 什么时候用 |
//! |---|---|---|
//! | **回调** | 后台给出授权地址；浏览器授权后跳到 `http://<admin>/oauth/callback/<state>`，由 [`callback`] 自动兑现 | 浏览器能访问管理后台（例如开了 SSH 隧道） |
//! | **粘回** | 浏览器打不开回调地址时，把地址栏那串 URL 复制出来，交给 [`complete`] | 没有隧道、或浏览器在另一台机器上 |
//!
//! 两条路最后都落在 `yunxi::oauth::complete`，所以**安全性质只有一份**：`state` 一次性、
//! 绑定 PKCE verifier、30 分钟过期。
//!
//! **一家供应商可以有多个账号**（2026-10-02 加）：`login` / `complete` 每次**新增**一个
//! 账号并设为当前使用，`accounts/activate` 切换、`accounts/remove` 删一个、`logout`
//! 删掉全部。既有字段一个都没少，只多出 `accounts` / `active_account_id` 这些。
//!
//! 这里**不回显任何密钥**：账号清单走的是 `yunxi::oauth::AccountSummary`，那个类型里
//! 根本没有 `api_key` 字段，所以"哪天忘了脱敏"这件事不可能发生。

use std::path::Path;

use axum::Json;
use axum::extract::{Path as UrlPath, Query};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::yunxi::oauth;

/// 列出可用的供应商，各自有哪些账号、当前用的是哪一个。
///
/// **只报状态，不报密钥**——后台页面需要知道"能不能点登录、现在用的是哪个"，
/// 不需要知道 key 是什么。
pub(crate) async fn providers() -> Result<Json<Value>, ApiError> {
    // `[server_config] oauth_provider` 指的是哪家。**这一项必须报出来**：登录成功与
    // "这把 key 正在被使用"是两件事——配置没指向它时，凭据躺在磁盘上却一点作用都没有，
    // 而现象正是最难查的那种"我登录了却没生效"。
    let configured = crate::config::get()
        .server_config()
        .oauth_provider()
        .to_owned();
    Ok(Json(payload_at(&oauth::credential_path(), &configured)))
}

/// 组装这份响应。**单独抽出来是为了可测**：它要的只是一个凭据文件路径，用例给一个
/// 临时目录就行——不必碰真实的 `runtime/oauth.json`，也不必改进程级环境变量
/// （那条路的代价见 `yunxi::oauth::credential_path_in` 的说明）。
fn payload_at(credential_path: &Path, configured_provider: &str) -> Value {
    // **"没有凭据"与"读不出来"必须分开说**（2026-10-03 评审 §9.2）。
    //
    // 以前两者同形：文件损坏/属主漂移时，这一页会显示"这台机器上没有凭据——
    // 现在等于没有密钥。点下面的「添加账户」补一个"，而**凭据很可能还在文件里**
    // （只是 JSON 截断了）。运维照着那句话去重新授权，走完一遍浏览器流程，
    // 最后才在写路径上撞见真正的错误。
    //
    // 所以：整份文件的读取失败在这里如实报出来，让面板把话说对。
    let mut credential_error: Option<String> = None;
    let rows: Vec<Value> = oauth::provider_ids()
        .into_iter()
        .filter_map(|id| {
            oauth::provider(id).map(|provider| {
                let accounts = match oauth::accounts_at_checked(credential_path, id) {
                    Ok(accounts) => accounts,
                    Err(error) => {
                        credential_error.get_or_insert_with(|| error.to_string());
                        Vec::new()
                    }
                };
                let active = accounts.iter().find(|account| account.active);
                json!({
                    "id": provider.id,
                    "name": provider.display_name,
                    // 既有字段原样保留（前端与别处都在读）。多账号之后 `connected` 的含义
                    // 是"这家至少有一个能用的账号"，`obtained_at` 说的是当前在用的那个。
                    "connected": !accounts.is_empty(),
                    "obtained_at": active.map(|account| account.obtained_at.to_rfc3339()),
                    "configured": configured_provider == provider.id,
                    // 新增：每个账号一行，**里面没有 api_key**。
                    "active_account_id": active.map(|account| account.id.clone()),
                    "accounts": accounts.iter().map(account_json).collect::<Vec<Value>>(),
                })
            })
        })
        .collect();
    json!({
        "providers": rows,
        "configured_provider": configured_provider,
        "pending": oauth::pending_count(),
        // 读得出凭据文件时为 null；读不出来时是那句错误（面板据此改口径）。
        "credential_error": credential_error,
        // 报的是**这一份响应用的那个文件**（生产里就是 runtime/oauth.json；用例注入了
        // 临时目录时报临时目录），而不是另外去读一次进程级的默认路径。
        "credential_file": credential_path.display().to_string(),
        "note": "已登录但 configured=false 时凭据不会被使用——把 [server_config] 的 oauth_provider 指向它。",
    })
}

/// 一个账号在接口上的样子：id / 备注名 / 登录时间 / 是不是当前在用的。
///
/// **没有 `api_key`，也不该有。** 用例里有一条把整段响应序列化出来，断言里面
/// 找不到那把 key 的任何影子。
fn account_json(account: &oauth::AccountSummary) -> Value {
    json!({
        "id": account.id,
        "label": display_label(account),
        "obtained_at": account.obtained_at.to_rfc3339(),
        "active": account.active,
    })
}

/// 备注名是**可选**的：手写的文件里可能是空的，那就给一句人看得懂的说法，
/// 而不是让页面显示一行空白（空白行会被当成"这里坏了"）。
fn display_label(account: &oauth::AccountSummary) -> String {
    let label = account.label.trim();
    if label.is_empty() {
        "未命名账号".to_owned()
    } else {
        label.to_owned()
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoginRequest {
    pub provider: String,
    /// 管理后台对外可达的根地址（例如 `http://127.0.0.1:6098`）。
    ///
    /// 由调用方给而不是服务端猜：服务端知道自己 bind 在哪，但**不知道运维是从哪台机器、
    /// 走哪条隧道**访问它的。让前端把它实际用的 origin 传上来，回调地址才与浏览器一致。
    #[serde(default)]
    pub callback_base: Option<String>,
    /// 这次要新增的账号叫什么叫（备注名，可空）。
    ///
    /// 必须在这里给：网页登录那条路的兑换发生在**浏览器回调里**，那一刻前端早就把请求
    /// 发出去了，只有"发起登录"这一趟能拿到人填的备注名，所以它跟着 `state` 一起存着。
    #[serde(default)]
    pub label: Option<String>,
}

/// 开始一次登录，返回浏览器该打开的地址。
pub(crate) async fn login(Json(request): Json<LoginRequest>) -> Result<Json<Value>, ApiError> {
    let callback_base = request
        .callback_base
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(default_callback_base);
    let (state, authorize_url) =
        oauth::begin(&request.provider, &callback_base, request.label.as_deref())
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(Json(json!({
        "provider": request.provider,
        "state": state,
        "authorize_url": authorize_url,
        "callback_base": callback_base,
        "label": request.label,
        "instructions": "在浏览器里打开 authorize_url 完成授权。如果回调页面打不开（浏览器够不到管理后台），把地址栏里那串完整 URL 复制出来，交给 POST /api/oauth/complete。",
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct CompleteRequest {
    /// 完整回调 URL、`code=...` 片段，或裸授权码。
    pub input: String,
    /// 这次新增的账号的备注名（可空）。发起登录时已经给过的话，这里不必再给。
    #[serde(default)]
    pub label: Option<String>,
}

/// 用粘回来的回调地址走完登录：**新增**一个账号并设为当前使用。
pub(crate) async fn complete(
    Json(request): Json<CompleteRequest>,
) -> Result<Json<Value>, ApiError> {
    let login = oauth::complete_from_redirect(&request.input, request.label.as_deref())
        .await
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(Json(json!({
        "provider": login.provider_id,
        "connected": true,
        "account_id": login.account.id,
        "label": display_label(&login.account),
        "note": "凭据已作为新账号落盘，并已设为当前使用。配置里的 oauth_provider 指向它时，下一次取密钥就是这一把。",
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ActivateRequest {
    pub provider: String,
    pub account_id: String,
}

/// 切换这家当前使用的账号。
///
/// 文件一改就生效（`ServerConfig::resolved_api_key` 每次都重新读），所以这一步**不需要
/// 重载配置**；前端要跟着重拉 `/api/model`，让"当前生效"那张卡上的密钥来源一起更新。
pub(crate) async fn activate_account(
    Json(request): Json<ActivateRequest>,
) -> Result<Json<Value>, ApiError> {
    let switched = oauth::activate(&request.provider, &request.account_id)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let Some(account) = switched else {
        // 拿旧列表点了一下、或者另一个标签页刚把它删了：说明白，别报 500。
        return Err(ApiError::bad_request(format!(
            "{} 下面没有这个账号（可能已经在别处删掉了），当前使用的账号没有变。",
            request.provider
        )));
    };
    Ok(Json(json!({
        "provider": request.provider,
        "activated": true,
        "account_id": account.id,
        "label": display_label(&account),
        "note": "已经切到这一个；下一次取密钥就生效，配置不用动。",
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct RemoveRequest {
    pub provider: String,
    pub account_id: String,
}

/// 删掉一个账号，并**在返回里说清接下来用哪个**。
///
/// 删一个不存在的账号不是错误：那是两个标签页都点过删除的正常结果，报 500 只会让人
/// 以为凭据文件坏了。
pub(crate) async fn remove_account(
    Json(request): Json<RemoveRequest>,
) -> Result<Json<Value>, ApiError> {
    let removal = oauth::remove_account(&request.provider, &request.account_id)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(Json(json!({
        "provider": request.provider,
        "removed": removal.removed,
        "was_active": removal.was_active,
        "remaining": removal.remaining,
        "active_account_id": removal.active.as_ref().map(|account| account.id.clone()),
        "active_label": removal.active.as_ref().map(display_label),
        "note": removal_note(&request.provider, &removal),
    })))
}

/// 删除之后那句"接下来用哪个"。**这句话是这个接口的主要产出**：删掉正在使用的那个
/// 等于当场换了一把钥匙，而密钥来源不在这一页上（在"当前生效"那张卡里）。
fn removal_note(provider_id: &str, removal: &oauth::Removal) -> String {
    match (&removal.active, removal.removed, removal.was_active) {
        (_, false, _) => match &removal.active {
            Some(account) => format!(
                "这个账号本来就不在 {provider_id} 下面，没有改动；当前使用的仍然是「{}」。",
                display_label(account)
            ),
            None => format!("这个账号本来就不在 {provider_id} 下面，没有改动。"),
        },
        (Some(account), true, true) => format!(
            "删掉的正是当前使用的那个，已经换用「{}」。配置不用动，下一次取密钥就是它。",
            display_label(account)
        ),
        (Some(account), true, false) => {
            format!("已经删掉；当前使用的仍然是「{}」。", display_label(account))
        }
        (None, true, _) => format!(
            "已经删掉，{provider_id} 下面一个账号都不剩了。配置里的 oauth_provider 若还指着它，\
             取密钥会失败——再登一个，或者把那一项清掉。"
        ),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct LogoutRequest {
    pub provider: String,
}

/// 忘掉某家的**全部**账号（退出登录）。
///
/// 语义与从前一致（整家清空），只是现在要如实报出**删掉了几个**：多账号之后
/// "成功"这两个字太含糊，人需要知道刚才那一下是不是把备用账号也一起带走了。
pub(crate) async fn logout(Json(request): Json<LogoutRequest>) -> Result<Json<Value>, ApiError> {
    let removed =
        oauth::forget(&request.provider).map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(Json(json!({
        "provider": request.provider,
        "removed": removed > 0,
        "removed_accounts": removed,
        "note": if removed > 0 {
            format!(
                "已经删掉 {} 的全部 {removed} 个账号；若 [server_config] 的 oauth_provider 仍指向它，\
                 取密钥会失败，重新登录一次才能恢复。",
                request.provider
            )
        } else {
            format!("{} 本来就没有登录过，没有改动。", request.provider)
        },
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct CallbackQuery {
    pub code: Option<String>,
    /// 校验用不到它：`state` 走路径参数（那是我们拼进 `callback_url` 的那一段）。
    /// 留在结构里只会让人以为它参与了校验。
    #[serde(default)]
    pub error: Option<String>,
}

/// **浏览器回调落点。这是唯一一个不需要登录态的接口。**
///
/// 它必须匿名可达——回调是浏览器直接跳过来的，带不上会话 cookie。安全性由 `state` 提供：
/// 随机、一次性、30 分钟过期，且与这次登录的 PKCE verifier 绑定；没有待处理登录的 `state`
/// 一律拒绝。响应是给人看的 HTML，不是 JSON。
pub(crate) async fn callback(
    UrlPath(state): UrlPath<String>,
    Query(query): Query<CallbackQuery>,
) -> axum::response::Html<String> {
    if let Some(error) = query.error.as_deref() {
        return axum::response::Html(page(
            "授权失败",
            &format!("供应商返回了错误：{}", escape_html(error)),
            false,
        ));
    }
    let Some(code) = query.code.as_deref().filter(|value| !value.is_empty()) else {
        return axum::response::Html(page(
            "授权未完成",
            "回调里没有授权码。请回到后台重新发起一次登录。",
            false,
        ));
    };
    match oauth::complete(&state, code, None).await {
        Ok(login) => axum::response::Html(page(
            "登录成功",
            &escape_html(&format!(
                "已为 {} 新增账号「{}」，并设为当前使用。可以关掉这个页面回到后台。\
                 若配置里的 oauth_provider 指向它，下一次取密钥就是这一把。",
                login.provider_id,
                display_label(&login.account),
            )),
            true,
        )),
        Err(error) => {
            axum::response::Html(page("登录失败", &escape_html(&error.to_string()), false))
        }
    }
}

/// 没给 `callback_base` 时的兜底：用管理后台自己的 host/port。
///
/// 这只在"浏览器就在这台机器上"时才对；跨机器访问必须由前端传实际 origin。
fn default_callback_base() -> String {
    let config = crate::config::get();
    let admin = config.admin();
    format!("http://{}:{}", admin.host(), admin.port())
}

/// 极简结果页。**不引用任何外部资源**，也不回显授权码。
fn page(title: &str, body: &str, ok: bool) -> String {
    let accent = if ok { "#2f855a" } else { "#c53030" };
    format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\
         <title>{title}</title></head>\
         <body style=\"font-family:system-ui,-apple-system,sans-serif;max-width:36rem;\
         margin:4rem auto;padding:0 1rem;line-height:1.7\">\
         <h1 style=\"color:{accent};font-size:1.4rem\">{title}</h1><p>{body}</p></body></html>",
        title = escape_html(title),
        body = body,
        accent = accent,
    )
}

/// 结果页里会带上供应商返回的文本，必须转义——否则一个恶意错误串就能在这页上执行脚本。
fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每条用例自己的临时目录——**绝不碰进程级环境变量**（那条路的代价见
    /// `yunxi::oauth::credential_path_in` 的说明）。
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kovi-oauth-api-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        // 先清空再建：上一次跑挂在这一步留下的残file不该影响这一次（理由见
        // `yunxi::oauth` 用例里同一个 helper）。
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// **结果页必须转义。** 回调页会把供应商返回的错误原样显示，不转义等于把一段
    /// 可控文本变成我们域名下的脚本。
    #[test]
    fn callback_pages_escape_untrusted_text() {
        let rendered = page("登录失败", &escape_html("<script>alert(1)</script>"), false);
        assert!(!rendered.contains("<script>"), "未转义的脚本标签会真的执行");
        assert!(rendered.contains("&lt;script&gt;"));
        assert!(escape_html("a&b\"c'd") == "a&amp;b&quot;c&#39;d");
    }

    /// 回调页里**不能出现授权码**：它是会进浏览器历史、截图与日志的东西。
    #[test]
    fn the_result_page_never_echoes_the_code() {
        let rendered = page("登录成功", "已保存凭据。", true);
        assert!(!rendered.contains("code="));
        assert!(rendered.contains("已保存凭据"));
    }

    /// **接口这一层绝不能带出 api_key。**
    ///
    /// 这条不是"小心一点"的问题：`GET /api/oauth/providers` 的结果会进浏览器缓存、
    /// 截图与前端日志，一旦带上密钥就等于把它搬出了这台机器。判据写死成"整段响应里
    /// 找不到那把 key"——以后往账号里加字段时，它会当场红。
    #[test]
    fn the_providers_payload_never_carries_an_api_key() {
        let dir = temp_dir("payload");
        let path = oauth::credential_path_in(&dir);
        oauth::store_account_at(&path, "openrouter", "sk-or-v1-secret-one", Some("大号"))
            .expect("账号一");
        let second =
            oauth::store_account_at(&path, "openrouter", "sk-or-v1-secret-two", Some("小号"))
                .expect("账号二");

        let payload = payload_at(&path, "openrouter");
        let rendered = payload.to_string();
        assert!(
            !rendered.contains("secret-one") && !rendered.contains("secret-two"),
            "响应里出现了 key：{rendered}"
        );
        assert!(
            !rendered.contains("sk-or-v1-"),
            "响应里出现了 key 前缀：{rendered}"
        );

        let row = &payload["providers"][0];
        assert_eq!(row["id"], json!("openrouter"));
        assert_eq!(row["connected"], json!(true));
        assert_eq!(row["configured"], json!(true));
        assert_eq!(row["active_account_id"], json!(second.id));
        let accounts = row["accounts"].as_array().expect("accounts 应是数组");
        assert_eq!(accounts.len(), 2, "两个账号都要列出来");
        assert_eq!(accounts[0]["label"], json!("大号"));
        assert_eq!(accounts[0]["active"], json!(false));
        assert_eq!(accounts[1]["label"], json!("小号"));
        assert_eq!(accounts[1]["active"], json!(true));
        assert!(
            accounts[0]["obtained_at"].is_string(),
            "每个账号要报登录时间"
        );
        for account in accounts {
            assert!(
                account.get("api_key").is_none(),
                "账号对象里不该有 api_key：{account}"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    /// **坏文件不能被说成"没有凭据"。**
    ///
    /// 2026-10-03 评审 §9.2：以前读路径用 `.ok()?` 把"读不出来"吞成"从没登录过"，
    /// 面板于是显示"这台机器上没有凭据——点下面的「添加账户」补一个"，而凭据很可能
    /// 还在文件里（只是 JSON 截断了）。运维照那句话去重新授权，走完一遍浏览器流程，
    /// 最后才在写路径上撞见真正的错误。
    ///
    /// 判据：半截 JSON ⇒ `credential_error` 有值、`connected` 为 false。
    #[test]
    fn a_corrupt_credential_file_is_reported_as_unreadable_not_as_absent() {
        let dir = temp_dir("corrupt-payload");
        let path = oauth::credential_path_in(&dir);
        std::fs::write(&path, r#"{"providers":{"openrouter":{"accounts":"#).expect("写入半截凭据");

        let payload = payload_at(&path, "openrouter");
        let row = &payload["providers"][0];
        assert_eq!(row["connected"], json!(false));
        assert!(
            payload["credential_error"].is_string(),
            "读不出来必须如实报出来，而不是显示成\"没有凭据\"：{payload}"
        );
        let error = payload["credential_error"]
            .as_str()
            .expect("错误应是字符串");
        assert!(
            error.contains("oauth.json"),
            "错误里要指得出是哪个文件：{error}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 读完一份**正常**的凭据之后，`credential_error` 必须是 null——否则面板会
    /// 对着一份好文件报"读不出来"，那是另一种误导。
    #[test]
    fn a_readable_credential_file_reports_no_error() {
        let dir = temp_dir("readable-payload");
        let path = oauth::credential_path_in(&dir);
        oauth::store_account_at(&path, "openrouter", "sk-or-v1-ok", Some("默认")).expect("账号");

        let payload = payload_at(&path, "openrouter");
        assert_eq!(payload["credential_error"], json!(null));
        assert_eq!(payload["providers"][0]["connected"], json!(true));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// **线上那份旧格式**（2026-10-02 之前写的 `oauth.json`）在接口上必须显示成
    /// "只有一个账号，且它就是当前使用的"——这正是加多账号之前那台机器的状态。
    #[test]
    fn a_legacy_file_shows_up_as_one_active_account() {
        let dir = temp_dir("legacy-payload");
        let path = oauth::credential_path_in(&dir);
        std::fs::write(
            &path,
            r#"{"providers":{"openrouter":{"api_key":"sk-or-v1-legacy-key","obtained_at":"2026-10-02T08:10:07Z","provider_name":"OpenRouter"}}}"#,
        )
        .expect("写入旧格式凭据");

        let payload = payload_at(&path, "openrouter");
        let rendered = payload.to_string();
        assert!(
            !rendered.contains("legacy-key"),
            "旧凭据也不能回显：{rendered}"
        );
        let row = &payload["providers"][0];
        assert_eq!(row["connected"], json!(true), "旧格式读出来就是已登录");
        assert_eq!(row["configured"], json!(true));
        let accounts = row["accounts"].as_array().expect("accounts 应是数组");
        assert_eq!(accounts.len(), 1, "旧格式只有一个账号");
        assert_eq!(accounts[0]["active"], json!(true), "它就是当前使用的");
        assert_eq!(
            accounts[0]["label"],
            json!("未命名账号"),
            "旧格式里没有备注名，接口要给一句人看得懂的说法，而不是空字符串"
        );
        assert_eq!(
            accounts[0]["obtained_at"],
            json!("2026-10-02T08:10:07+00:00")
        );
        assert_eq!(row["active_account_id"], accounts[0]["id"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 删除之后那句"接下来用哪个"必须真的说清楚——**它是这个接口的主要产出**。
    #[test]
    fn removal_notes_name_what_is_used_next() {
        let dir = temp_dir("notes");
        let path = oauth::credential_path_in(&dir);
        let first =
            oauth::store_account_at(&path, "openrouter", "key-one", Some("大号")).expect("账号一");
        let second =
            oauth::store_account_at(&path, "openrouter", "key-two", Some("小号")).expect("账号二");

        let removal = oauth::remove_account_at(&path, "openrouter", &second.id).expect("删除");
        let note = removal_note("openrouter", &removal);
        assert!(note.contains("大号"), "要指名接下来用哪个：{note}");

        let removal = oauth::remove_account_at(&path, "openrouter", "ghost").expect("删除");
        let note = removal_note("openrouter", &removal);
        assert!(note.contains("没有改动"), "没删到东西要如实说：{note}");
        assert!(note.contains("大号"), "并说明当前用的还是它：{note}");

        let removal = oauth::remove_account_at(&path, "openrouter", &first.id).expect("删除");
        let note = removal_note("openrouter", &removal);
        assert!(
            note.contains("一个账号都不剩"),
            "没有可用的了要说清：{note}"
        );
        assert!(
            note.contains("oauth_provider"),
            "并说清配置还指着它意味着什么：{note}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
