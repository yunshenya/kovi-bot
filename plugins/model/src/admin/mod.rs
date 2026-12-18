//! # 自带 Web 管理后台
//!
//! 参考 NapCat WebUI 的形态，在机器人进程内起一个只监听回环地址的小型
//! HTTP 服务：
//!
//! - **登录**：必须带 Token（环境变量 / 配置文件 / 首次自动生成并落盘），
//!   通过后换一个 HttpOnly 会话 Cookie；接口同时接受 `Authorization: Bearer`。
//! - **配置**：展示 `bot.conf.toml` 的全部参数（含未写进文件的默认值），
//!   按字段说明渲染表单，保存时用 `toml_edit` 按注释无损写回、先校验后落盘、
//!   再热替换内存里的配置。
//! - **记忆**：把 PostgreSQL 里的长期记忆、情节、人物、目标等按 Hindsight
//!   的方式展示为「可搜索的列表 + 详情」。
//!
//! 前端是无构建的静态资源（`include_str!` 内嵌），因此发布仍然只有一个二进制。

mod access_api;
mod assets;
mod auth;
mod config_api;
mod corpus_api;
mod memory_api;
pub(crate) mod model_api;
pub(crate) mod model_profiles;
mod oauth_api;
mod status_api;
mod surf_api;
mod task_api;
mod truth_api;

mod sticker_api;
mod token;

use crate::config::AdminConfig;
use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use kovi::RuntimeBot;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{error, info};

/// 后台运行期共享状态。
pub(crate) struct AdminState {
    /// 唯一登录 Token。进程生命周期内不变。
    token: String,
    /// 已登录会话。
    sessions: auth::Sessions,
    /// 登录失败限速。
    guard: auth::LoginGuard,
    /// 一次性登录挑战。
    challenges: auth::Challenges,
    /// 已保存但需要重启才生效的分区。
    pending_restart: Mutex<BTreeSet<String>>,
    /// 主机与进程的采样器（复用它才能算出 CPU 使用率）。
    monitor: Arc<status_api::SystemMonitor>,
    /// OneBot 侧信息（登录号、版本）的缓存，避免每次刷新都打服务端。
    onebot_cache: Mutex<Option<(Instant, Value)>>,
    /// 机器人句柄；只有通过它才能问到 OneBot 服务端的版本与登录状态。
    bot: Option<Arc<RuntimeBot>>,
    /// 后台启动时刻，用于概览页显示运行时长。
    started_at: Instant,
    /// 是否只监听回环地址。登录页与侧栏要如实写出绑定范围，配置放开到非回环
    /// 之后不能再显示"只监听回环地址"。
    loopback_only: bool,
}

impl AdminState {
    fn new(
        token: String,
        session_ttl_secs: u64,
        bot: Option<Arc<RuntimeBot>>,
        loopback_only: bool,
    ) -> Self {
        Self {
            token,
            sessions: auth::Sessions::new(session_ttl_secs),
            guard: auth::LoginGuard::default(),
            challenges: auth::Challenges::default(),
            pending_restart: Mutex::new(BTreeSet::new()),
            monitor: Arc::new(status_api::SystemMonitor::new()),
            onebot_cache: Mutex::new(None),
            bot,
            started_at: Instant::now(),
            loopback_only,
        }
    }

    pub(crate) fn loopback_only(&self) -> bool {
        self.loopback_only
    }

    #[cfg(test)]
    pub(crate) fn for_test(token: &str) -> Arc<Self> {
        // 测试里按"只监听回环"构造；绑定范围本身的渲染由 assets 的测试覆盖。
        Arc::new(Self::new(token.to_string(), 3_600, None, true))
    }

    /// 校验挑战应答：`proof == sha256(nonce + ":" + token)`。
    pub(crate) fn token_matches_proof(&self, nonce: &str, proof: &str) -> bool {
        if self.token.is_empty() || proof.is_empty() {
            return false;
        }
        constant_time_eq(&auth::login_proof(nonce, &self.token), proof)
    }

    /// 记录"改了但要重启才生效"的分区。
    pub(crate) fn note_pending_restart(&self, sections: &[String]) {
        if sections.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.pending_restart.lock() {
            for section in sections {
                guard.insert(section.clone());
            }
        }
    }

    pub(crate) fn pending_restart(&self) -> Vec<String> {
        self.pending_restart
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn token_matches(&self, candidate: &str) -> bool {
        // 配置失误导致 Token 为空时，绝不能退化成"空 Token 就能登录"。
        if self.token.is_empty() || candidate.is_empty() {
            return false;
        }
        constant_time_eq(&self.token, candidate)
    }
}

/// 常量时间字符串比较。
///
/// 逐字节累加差异而不是短路返回：短路会在响应时间上泄露"前缀匹配了多少位"，
/// 对 Token 与挑战应答这种可离线爆破的秘密不利。
pub(crate) fn constant_time_eq(expected: &str, actual: &str) -> bool {
    if expected.is_empty() || actual.is_empty() {
        return false;
    }
    let expected = expected.as_bytes();
    let actual = actual.as_bytes();
    // 长度差要按 `usize` 留在累加器里。截成 u8 之后，长度相差 256 的整数倍时
    // 这一位会归零（64 ^ 320 = 256 → 0），于是"长度不同"这个信号被抹掉。
    // 走到这里仍然需要猜中完整密钥，所以这是常量时间原语自身的缺陷，不是绕过；
    // 但原语不该有这种边角。
    let mut diff = expected.len() ^ actual.len();
    for index in 0..expected.len().max(actual.len()) {
        let left = expected.get(index).copied().unwrap_or(0);
        let right = actual.get(index).copied().unwrap_or(0);
        diff |= usize::from(left ^ right);
    }
    diff == 0
}

/// 接口错误：统一成 `{"error": "..."}`，不再把内部细节包装成 500 空响应。
///
/// `details` 是给前端**机器可读**的附加字段（例如危险写入要的确认回执）。
/// 它只承载"前端必须据它决定下一步"的信息，不承载实现细节——那类内容与 `message`
/// 同一条纪律：能进 `message` 的才能进这里。
#[derive(Debug)]
pub(crate) struct ApiError {
    status: StatusCode,
    message: String,
    details: serde_json::Map<String, Value>,
}

impl ApiError {
    /// 给人看的那句话。后台之外的调用方（自动切换）只需要这一句：状态码与附加字段
    /// 是 HTTP 的事，它没有响应要组装。
    pub(crate) fn message(&self) -> &str {
        self.message.as_str()
    }

    /// 无附加字段的错误。
    fn plain(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            details: serde_json::Map::new(),
        }
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::plain(StatusCode::BAD_REQUEST, message)
    }

    pub(crate) fn unauthorized(message: impl Into<String>) -> Self {
        Self::plain(StatusCode::UNAUTHORIZED, message)
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::plain(StatusCode::NOT_FOUND, message)
    }

    pub(crate) fn too_many_requests(message: impl Into<String>) -> Self {
        Self::plain(StatusCode::TOO_MANY_REQUESTS, message)
    }

    /// 乐观并发冲突：调用方拿着过期的文件版本提交改动。
    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::plain(StatusCode::CONFLICT, message)
    }

    /// 服务暂时不可用，且**原因本身就是给运维看的**（例如数据库连接池还没起来）。
    ///
    /// 与 [`ApiError::internal`] 的区别：这类消息里没有实现细节，说清楚比说"内部错误"
    /// 有用得多——运维看到"连接池尚未初始化"就知道该去查数据库配置，而不是去翻日志。
    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::plain(StatusCode::SERVICE_UNAVAILABLE, message)
    }

    /// 内部错误，但**结论本身必须如实告诉运维**（例如"设置已经切过去了，只是没能记下
    /// 正在用的是哪一套"——说成"内部错误"会让人以为整次切换都失败了）。
    ///
    /// 调用方必须保证 message 里没有绝对路径、SQL、连接串等实现细节：它会被原样回显，
    /// 这一点与 [`ApiError::internal`] 不同。
    pub(crate) fn internal_explained(message: impl Into<String>) -> Self {
        Self::plain(StatusCode::INTERNAL_SERVER_ERROR, message)
    }

    /// 内部错误：完整原因**只进服务端日志**，回给客户端的是一句通用说明 + 关联编号。
    ///
    /// 后台能改全部配置、读全部记忆，即使默认只监听回环，也不该把绝对路径、SQL 报错、
    /// 连接串细节交给浏览器——那些内容还会被截图、被粘贴外传。运维按编号去日志里找同一行。
    /// 用户**自己能纠正**的错误（参数不合法、TOML 语法、字段越界）走 `bad_request`，
    /// 那些原因照旧原样回显。
    pub(crate) fn internal(message: impl std::fmt::Display) -> Self {
        let reason = message.to_string();
        let id = next_error_id();
        error!("管理后台内部错误 #{id}: {reason}");
        Self::plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("内部错误（编号 {id}），详情见服务端日志"),
        )
    }
}

/// 内部错误的关联编号：日志里同一编号的那一行有完整原因。
fn next_error_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = self.details;
        body.insert("error".to_string(), Value::String(self.message));
        (self.status, Json(Value::Object(body))).into_response()
    }
}

/// 启动后台服务。
///
/// 由插件初始化在数据库就绪之后调用。任何失败都只打印日志：管理后台不可用
/// 不应该阻止机器人本体上线。
pub(crate) fn spawn(config: &AdminConfig, bot: Option<Arc<RuntimeBot>>) {
    if !config.enabled() {
        info!("管理后台已关闭 (admin.enabled = false)");
        return;
    }

    let token = match token::resolve(config) {
        Ok(token) => token,
        Err(error) => {
            error!("管理后台无法确定登录 Token，已停用: {error}");
            return;
        }
    };

    let address = match format!("{}:{}", config.host(), config.port()).parse::<SocketAddr>() {
        Ok(address) => address,
        Err(error) => {
            eprintln!(
                "[ERROR] admin.host/admin.port 不是可监听地址 ({}:{}): {error}",
                config.host(),
                config.port()
            );
            return;
        }
    };

    let state = Arc::new(AdminState::new(
        token.clone(),
        config.session_ttl_secs(),
        bot,
        address.ip().is_loopback(),
    ));
    let session_hours = config.session_ttl_secs() / 3_600;

    // 运行时覆盖配置可能装着 `server.api_key` 这类密钥（后台的模型页会往里写），
    // 历史版本可能以更宽的权限留下过它，启动时统一收紧到 0600。
    let tightened = config_api::tighten_private_config_permissions();
    if tightened > 0 {
        info!("运行时覆盖配置已收紧到 0600（{tightened} 个文件）");
    }

    kovi::tokio::spawn(async move {
        let listener = match kovi::tokio::net::TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(error) => {
                error!("管理后台无法监听 {address}: {error}");
                return;
            }
        };
        info!("芸汐管理后台已启动: http://{address}/");
        if !token::came_from_environment() {
            println!(
                "[INFO] 登录 Token 见 {}（首次自动生成，权限 600）",
                token::token_path().display()
            );
        }
        info!("登录会话有效期: {session_hours} 小时");
        if let Err(error) = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            error!("管理后台已退出: {error}");
        }
    });
}

/// 首页：带 `?token=` 时先换会话 Cookie 再跳转，否则返回登录页。
async fn index(
    axum::extract::State(state): axum::extract::State<Arc<AdminState>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<IndexQuery>,
) -> Response {
    if query
        .token
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty())
    {
        // 只认白名单里的落地页，避免把 `page` 变成任意跳转。
        let target = match query.page.as_deref() {
            Some("config") => "/#/config",
            Some("memory") => "/#/memory",
            Some("system") => "/#/system",
            Some("access") => "/#/access",
            _ => "/",
        };
        let secure = auth::is_secure_request(&headers);
        return match auth::login_via_link(&state, query.token.as_deref(), target, secure, peer.ip())
            .await
        {
            Ok(response) => response,
            // 链接里的 Token 不对时不要停在带 Token 的地址上，但要让登录页
            // 说清楚为什么没进去。
            Err(_) => axum::response::Redirect::to("/?error=token").into_response(),
        };
    }
    assets::index(state.loopback_only()).await
}

/// OneBot 服务端信息：登录号、在线状态、NapCat 版本。
///
/// 带 60 秒缓存：这些值几乎不变，而每次翻系统信息页都打一次服务端既没必要，
/// 也会在对端卡住时拖慢页面。3 秒超时保证"对端挂了"只表现为这一块未知。
async fn onebot_info(state: &Arc<AdminState>) -> Value {
    const TTL: std::time::Duration = std::time::Duration::from_secs(60);
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

    if let Ok(cache) = state.onebot_cache.lock()
        && let Some((at, value)) = cache.as_ref()
        && at.elapsed() < TTL
    {
        return value.clone();
    }

    let Some(bot) = state.bot.clone() else {
        return json!({ "available": false, "detail": "机器人句柄不可用" });
    };

    let call = async {
        let login = bot.get_login_info().await.ok();
        let version = bot.get_version_info().await.ok();
        let status = bot.get_status().await.ok();
        json!({
            "available": true,
            "login": login.map(|response| response.data),
            "version": version.map(|response| response.data),
            "status": status.map(|response| response.data),
        })
    };

    let value = match kovi::tokio::time::timeout(TIMEOUT, call).await {
        Ok(value) => value,
        Err(_) => json!({ "available": false, "detail": "OneBot 服务端 3 秒内没有响应" }),
    };
    if let Ok(mut cache) = state.onebot_cache.lock() {
        *cache = Some((Instant::now(), value.clone()));
    }
    value
}

#[derive(serde::Deserialize)]
struct McEventBody {
    from: String,
    text: String,
}

/// 游戏内聊天投递入口：只接受本机 sidecar，用管理 Token 走 `x-mc-token`。
///
/// 它把事件交给主人私聊那颗脑子（同一份会话与记忆），回复走 `mc_bot_chat`。
async fn mc_event(
    axum::extract::State(state): axum::extract::State<Arc<AdminState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<McEventBody>,
) -> Result<Json<Value>, ApiError> {
    let provided = headers
        .get("x-mc-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(&state.token, provided) {
        return Err(ApiError::unauthorized("x-mc-token 不正确"));
    }
    let from = body.from.trim().to_string();
    let text = body.text.trim().to_string();
    if from.is_empty() || text.is_empty() || from.chars().count() > 32 || text.chars().count() > 200
    {
        return Err(ApiError::bad_request("from/text 长度不合法"));
    }
    let Some(bot) = state.bot.clone() else {
        return Err(ApiError::unavailable("机器人尚未就绪"));
    };
    kovi::tokio::spawn(async move {
        crate::surf_entry::inject_game_event(bot, &from, &text).await;
    });
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(serde::Deserialize)]
struct McTickBody {
    card: String,
}

/// 情境卡长度上限。sidecar 平静时给 5 行、危险时给全量，两者都在几百字符
/// 量级；4000 是"明显写错了"的门槛，不是正常上限。
const MAX_TICK_CARD_CHARS: usize = 4000;

/// 游戏内自主决策入口：`POST /api/mc/tick`。
///
/// 鉴权与 `/api/mc/event` 一致：`Authorization: Bearer` 由 `require_session`
/// 中间件校验（和后台其他接口共用一条），这里再校验 `x-mc-token`——两句都
/// 通过才说明是那台机器上的 sidecar。
///
/// 返回 `delivered`：`true` = 这一轮已经交给主人私聊那颗脑子；`false` =
/// 没接住，`reason` 说明为什么（`busy` 可以 15 秒后重试，
/// `owner-active` / `unread-pending` 要等下一次触发）。
async fn mc_tick(
    axum::extract::State(state): axum::extract::State<Arc<AdminState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<McTickBody>,
) -> Result<Json<Value>, ApiError> {
    let provided = headers
        .get("x-mc-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(&state.token, provided) {
        return Err(ApiError::unauthorized("x-mc-token 不正确"));
    }
    let card = body.card.trim().to_string();
    if card.is_empty() || card.chars().count() > MAX_TICK_CARD_CHARS {
        return Err(ApiError::bad_request("card 长度不合法"));
    }
    let Some(bot) = state.bot.clone() else {
        return Err(ApiError::unavailable("机器人尚未就绪"));
    };
    let delivery = crate::surf_entry::inject_tick(bot, &card).await;
    Ok(Json(serde_json::json!({
        "ok": true,
        "delivered": delivery.delivered,
        "reason": delivery.reason,
    })))
}

#[derive(serde::Deserialize)]
struct IndexQuery {
    #[serde(default)]
    token: Option<String>,
    /// 可选落地页（白名单：config / memory / system / access），便于做深链接书签。
    #[serde(default)]
    page: Option<String>,
}

/// WP-B 只读节奏采集健康报告（不含正文与原始用户 ID）。
async fn cadence_report() -> Json<crate::yunxi::cadence_recorder::CadenceReport> {
    Json(crate::yunxi::cadence_recorder::global_report())
}

/// WP-B 显式逐空间采集许可开关（默认关闭）。
async fn cadence_set_consent(
    Json(consent): Json<crate::yunxi::cadence_recorder::CadenceConsent>,
) -> Json<Value> {
    let enabled = consent.enabled;
    let allowed: Vec<String> = consent.allowed_spaces.iter().cloned().collect();
    crate::yunxi::cadence_recorder::set_global_consent(consent);
    Json(json!({
        "ok": true,
        "enabled": enabled,
        "allowed_spaces": allowed,
        "report": crate::yunxi::cadence_recorder::global_report(),
    }))
}

/// WP-G / WP-H 只读连续环影子运行报告（默认关闭，不含正文与原始用户 ID）。
async fn shadow_report() -> Json<crate::yunxi::continuous_shadow::ContinuousShadowReport> {
    Json(crate::yunxi::continuous_shadow::global_report())
}

/// WP-G / WP-H 显式逐空间影子观测与真实自蒸馏许可开关（默认关闭）。
async fn shadow_set_consent(
    Json(consent): Json<crate::yunxi::continuous_shadow::ShadowConsent>,
) -> Json<Value> {
    let enabled = consent.enabled;
    let allowed: Vec<String> = consent.allowed_spaces.iter().cloned().collect();
    crate::yunxi::continuous_shadow::set_global_consent(consent);
    Json(json!({
        "ok": true,
        "enabled": enabled,
        "allowed_spaces": allowed,
        "report": crate::yunxi::continuous_shadow::global_report(),
    }))
}

/// WP-H 用已采真实自蒸馏样本训练纯 Rust 2,582 参数习惯网（仅过门禁才热切换）。
async fn shadow_train(
    Json(req): Json<crate::yunxi::continuous_shadow::ShadowTrainRequest>,
) -> Json<crate::yunxi::continuous_shadow::ShadowTrainResponse> {
    Json(crate::yunxi::continuous_shadow::train_global_habit(&req))
}

/// WP-H 零停机一键回滚影子习惯网回 Phase 1 规则基线。
async fn shadow_rollback() -> Json<crate::yunxi::continuous_shadow::ContinuousShadowReport> {
    Json(crate::yunxi::continuous_shadow::rollback_global_habit())
}

/// WP-G 主人通过后台下发即时纠正，立刻令指定空间自主习惯与程序性缓存失效。
async fn shadow_owner_correction(
    Json(req): Json<crate::yunxi::continuous_shadow::ShadowCorrectionRequest>,
) -> Json<crate::yunxi::continuous_shadow::ContinuousShadowReport> {
    Json(crate::yunxi::continuous_shadow::apply_global_owner_correction(req))
}

/// 组装路由。
pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let protected = Router::new()
        .route("/api/session", get(auth::session))
        .route("/api/logout", post(auth::logout))
        .route("/api/status", get(status_api::status))
        .route("/api/mc/event", post(mc_event))
        .route("/api/mc/tick", post(mc_tick))
        .route("/api/surf/state", get(surf_api::state))
        .route("/api/yunxi/cadence", get(cadence_report))
        .route("/api/yunxi/cadence/consent", post(cadence_set_consent))
        .route("/api/yunxi/shadow", get(shadow_report))
        .route("/api/yunxi/shadow/consent", post(shadow_set_consent))
        .route("/api/yunxi/shadow/train", post(shadow_train))
        .route("/api/yunxi/shadow/rollback", post(shadow_rollback))
        .route(
            "/api/yunxi/shadow/owner-correction",
            post(shadow_owner_correction),
        )
        .route("/api/access", get(access_api::list).post(access_api::add))
        .route(
            "/api/access/{kind}/{id}",
            axum::routing::delete(access_api::remove),
        )
        .route("/api/corpus/export", get(corpus_api::export))
        .route("/api/system", get(status_api::system))
        .route("/api/config/files", get(config_api::list_files))
        .route(
            "/api/config/file/{name}",
            get(config_api::read_file).put(config_api::write_raw),
        )
        .route("/api/config/patch", post(config_api::patch))
        .route("/api/config/reload", post(config_api::reload))
        .route("/api/config/backups", get(config_api::list_backups))
        .route("/api/config/restore", post(config_api::restore_backup))
        .route("/api/memory/records", get(memory_api::records))
        .route("/api/memory/record/{kind}/{id}", get(memory_api::record))
        .route("/api/memory/people", get(memory_api::people))
        .route("/api/memory/person/{id}", get(memory_api::person))
        .route("/api/memory/graph", get(memory_api::graph))
        .route("/api/memory/tags", get(memory_api::tags))
        .route("/api/memory/stats", get(memory_api::stats))
        .route("/api/tasks/entries", get(task_api::entries))
        .route("/api/tasks/proposals", get(task_api::proposals))
        .route("/api/tasks/truth/plant", post(truth_api::plant))
        .route("/api/tasks/truth/check", post(truth_api::check))
        .route("/api/tasks/truth/purge", post(truth_api::purge))
        .route("/api/tasks/register", post(task_api::register))
        .route("/api/tasks/{id}/start", post(task_api::start))
        .route("/api/tasks/{id}/run", post(task_api::run))
        .route("/api/tasks/run-due", post(task_api::run_due))
        .route("/api/tasks/{id}/renew-budget", post(task_api::renew_budget))
        .route("/api/assets", get(task_api::assets))
        .route("/api/assets/history", get(task_api::asset_history))
        .route("/api/assets/register", post(task_api::asset_register))
        .route("/api/assets/switch", post(task_api::asset_switch))
        .route("/api/assets/release-gate", get(task_api::release_gate))
        .route(
            "/api/stickers",
            get(sticker_api::list).post(sticker_api::upload).layer(
                // 上传体是原始图片字节，最大可到几 MB；axum 默认只收 2 MB。
                // 这一层只挂在这个路由上：别的接口（配置、记忆）不该跟着放宽。
                sticker_api::body_limit(),
            ),
        )
        .route(
            "/api/stickers/file/{name}",
            get(sticker_api::download).delete(sticker_api::remove),
        )
        .route("/api/oauth/providers", get(oauth_api::providers))
        .route("/api/oauth/login", post(oauth_api::login))
        .route("/api/oauth/complete", post(oauth_api::complete))
        .route("/api/oauth/logout", post(oauth_api::logout))
        // 多账号（2026-10-02）：`login` / `complete` 每次**新增**一个账号并设为当前使用，
        // 下面两条负责切换与删除。切换不必重载配置——`resolved_api_key()` 每次调用都重新
        // 读凭据文件，文件一改就生效，前端只要跟着重拉 `/api/model` 就够了。
        .route(
            "/api/oauth/accounts/activate",
            post(oauth_api::activate_account),
        )
        .route(
            "/api/oauth/accounts/remove",
            post(oauth_api::remove_account),
        )
        .route("/api/model", get(model_api::state))
        .route("/api/model/apply", post(model_api::apply))
        .route("/api/model/test", post(model_api::test))
        .route(
            "/api/model/profiles/{id}",
            axum::routing::delete(model_api::remove_profile),
        )
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            auth::require_session,
        ));

    Router::new()
        .route("/", get(index))
        .route("/assets/app.css", get(assets::css))
        .route("/assets/app.js", get(assets::js))
        .route("/api/login", post(auth::login))
        .route("/api/login/challenge", post(auth::challenge))
        // OAuth 回调必须匿名可达：浏览器是直接跳过来的，带不上会话 cookie。
        // 它的安全性由 state（随机、一次性、30 分钟过期、绑定 PKCE）提供。
        .route("/oauth/callback/{state}", get(oauth_api::callback))
        .merge(protected)
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::AdminState;

    #[test]
    fn token_comparison_accepts_only_the_exact_token() {
        let state = AdminState::for_test("s3cret-token");
        assert!(state.token_matches("s3cret-token"));
        assert!(!state.token_matches("s3cret-toke"));
        assert!(!state.token_matches("s3cret-tokenn"));
        assert!(!state.token_matches(""));
        assert!(!state.token_matches("S3cret-token"));
    }

    #[test]
    fn token_comparison_keeps_the_length_signal_for_long_differences() {
        // 长度差截成 u8 之后，相差 256 的整数倍时会归零（64 ^ 320 = 256 → 0），
        // "长度不同"这个信号就被抹掉了。常量时间原语不该有这种边角。
        let short = "a".repeat(64);
        let long = format!("{}{}", "a".repeat(319), "b");
        assert_eq!(short.len() ^ long.len(), 256);
        assert!(super::constant_time_eq(&short, &short));
        assert!(!super::constant_time_eq(&short, &long));
    }

    #[test]
    fn challenge_proofs_verify_and_reject_tampering() {
        let state = AdminState::for_test("s3cret-token");
        let proof = crate::admin::auth::login_proof("nonce-1", "s3cret-token");
        assert!(state.token_matches_proof("nonce-1", &proof));
        // 换个 nonce 就不再成立（防重放靠 nonce 单次使用，这里防的是拼装）。
        assert!(!state.token_matches_proof("nonce-2", &proof));
        // 改一位就不成立。
        let tampered = format!("{}0", &proof[..proof.len() - 1]);
        assert!(!state.token_matches_proof("nonce-1", &tampered));
        assert!(!state.token_matches_proof("nonce-1", ""));
    }

    #[test]
    fn pending_restart_accumulates_unique_sections() {
        let state = AdminState::for_test("t");
        assert!(state.pending_restart().is_empty());
        state.note_pending_restart(&["tools".to_string(), "admin".to_string()]);
        state.note_pending_restart(&["tools".to_string()]);
        let mut pending = state.pending_restart();
        pending.sort();
        assert_eq!(pending, vec!["admin".to_string(), "tools".to_string()]);
    }

    #[test]
    fn internal_errors_keep_their_detail_out_of_the_response() {
        // 后台能改全部配置、读全部记忆：绝对路径、SQL 报错、连接串细节不该回给浏览器。
        let error =
            super::ApiError::internal("无法写入 /srv/kovi/bot.conf.toml: Read-only file system");
        let rendered = format!("{error:?}");
        assert!(
            !rendered.contains("/srv/kovi"),
            "内部错误的回显里不该出现绝对路径: {rendered}"
        );
        assert!(
            rendered.contains("内部错误") && rendered.contains("编号"),
            "应当给出可对照日志的编号: {rendered}"
        );
    }

    #[test]
    fn explained_and_unavailable_errors_stay_readable() {
        // 这两类刻意保留原文：前者是"已经生效、只是没记下标记"这种必须说清的结论，
        // 后者是"连接池没起来"这种直接指向运维动作的原因。
        let explained =
            super::ApiError::internal_explained("模型设置已经切过去了，但没能记下正在用的是哪一套");
        assert!(format!("{explained:?}").contains("没能记下"));
        let unavailable = super::ApiError::unavailable("PostgreSQL 记忆连接池尚未初始化");
        assert!(format!("{unavailable:?}").contains("连接池尚未初始化"));
    }

    #[test]
    fn empty_tokens_never_match_each_other() {
        // 配置失误导致 Token 为空时，不能变成"空 Token 就能登录"。
        let state = AdminState::for_test("");
        assert!(!state.token_matches(""));
    }
}
