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
//! 这里**不回显任何密钥**：列出凭据只给 id 与时间，`oauth.json` 的内容永远不出这台机器。

use axum::Json;
use axum::extract::{Path, Query};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::yunxi::oauth;

/// 列出可用的供应商，以及各自登没登录。
///
/// **只报状态，不报密钥**——后台页面需要知道"能不能点登录"，不需要知道 key 是什么。
pub(crate) async fn providers() -> Result<Json<Value>, ApiError> {
    let connected: std::collections::HashMap<String, chrono::DateTime<chrono::Utc>> =
        oauth::connected().into_iter().collect();
    // `[server_config] oauth_provider` 指的是哪家。**这一项必须报出来**：登录成功与
    // "这把 key 正在被使用"是两件事——配置没指向它时，凭据躺在磁盘上却一点作用都没有，
    // 而现象正是最难查的那种"我登录了却没生效"。
    let configured = crate::config::get()
        .server_config()
        .oauth_provider()
        .to_owned();
    let rows: Vec<Value> = oauth::provider_ids()
        .into_iter()
        .filter_map(|id| {
            oauth::provider(id).map(|provider| {
                let obtained_at = connected.get(id);
                json!({
                    "id": provider.id,
                    "name": provider.display_name,
                    "connected": obtained_at.is_some(),
                    "obtained_at": obtained_at.map(|at| at.to_rfc3339()),
                    "configured": configured == provider.id,
                })
            })
        })
        .collect();
    Ok(Json(json!({
        "providers": rows,
        "configured_provider": configured,
        "pending": oauth::pending_count(),
        "credential_file": oauth::credential_path().display().to_string(),
        "note": "已登录但 configured=false 时凭据不会被使用——把 [server_config] 的 oauth_provider 指向它。",
    })))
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
    let (state, authorize_url) = oauth::begin(&request.provider, &callback_base)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(Json(json!({
        "provider": request.provider,
        "state": state,
        "authorize_url": authorize_url,
        "callback_base": callback_base,
        "instructions": "在浏览器里打开 authorize_url 完成授权。如果回调页面打不开（浏览器够不到管理后台），把地址栏里那串完整 URL 复制出来，交给 POST /api/oauth/complete。",
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct CompleteRequest {
    /// 完整回调 URL、`code=...` 片段，或裸授权码。
    pub input: String,
}

/// 用粘回来的回调地址走完登录。
pub(crate) async fn complete(
    Json(request): Json<CompleteRequest>,
) -> Result<Json<Value>, ApiError> {
    let provider = oauth::complete_from_redirect(&request.input)
        .await
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(Json(json!({
        "provider": provider,
        "connected": true,
        "note": "凭据已落盘。若 [server_config] 的 oauth_provider 指向它，配置重载后即生效。",
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct LogoutRequest {
    pub provider: String,
}

/// 忘掉某家的凭据（退出登录）。
pub(crate) async fn logout(Json(request): Json<LogoutRequest>) -> Result<Json<Value>, ApiError> {
    let removed =
        oauth::forget(&request.provider).map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(Json(json!({
        "provider": request.provider,
        "removed": removed,
        "note": "已经忘掉了；若 [server_config] 的 oauth_provider 仍指向它，重启/重载后会报未配置密钥。",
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
    Path(state): Path<String>,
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
    match oauth::complete(&state, code).await {
        Ok(provider) => axum::response::Html(page(
            "登录成功",
            &format!(
                "已为 {provider} 保存凭据。可以关掉这个页面回到后台。\
                 若配置里的 oauth_provider 指向它，重载配置后生效。"
            ),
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
}
