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

mod annotation_api;
mod assets;
mod auth;
mod config_api;
mod corpus_api;
mod memory_api;
mod model_api;
pub(crate) mod model_profiles;
mod oauth_api;
mod status_api;
mod task_api;
mod truth_api;

/// 主人确认后的窄域自调：和按字段 patch 同一条覆盖写入。
pub(crate) use config_api::{apply_self_tune_override, preview_self_tune_override};
/// 给聊天任务那一侧用：把 Core 本轮的状态迁移记进诊断环（面板上读得到）。
pub(crate) use status_api::record_state_transitions;
mod sticker_api;
mod token;
mod waiting_room_api;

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
use tracing::{error, info, warn};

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

    /// 为一次**危险配置写入**签发确认回执。
    ///
    /// 为什么要有这道门：`world_sensors.sensors[].command` 与 `tools.mcp_servers[].command`
    /// 都会在宿主上起进程，一次误点、一个被诱导的会话、一次粘贴错行，后果都不是"配置错了"
    /// 而是"宿主上执行了别人的命令"。确认回执把"人要为此点一次头"变成服务端的硬要求，
    /// 而不是前端的一个可选弹窗。
    pub(crate) fn issue_config_confirmation(&self, fingerprint: &str) -> String {
        self.challenges.issue_for_config_change(fingerprint)
    }

    /// 消费确认回执：指纹对不上、过期、重复使用、或拿的是登录 nonce 都返回 false。
    pub(crate) fn consume_config_confirmation(&self, nonce: &str, fingerprint: &str) -> bool {
        self.challenges.consume_config_change(nonce, fingerprint)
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

    /// 需要显式确认才能落盘的写入（当前只有"会在宿主上执行命令的配置键"）。
    ///
    /// 用 409 而不是 200 + 标志位：**这次请求什么都没写**，把它回成成功会让脚本、
    /// 日志与页面提示三处都以为改完了。回执 nonce 与被改内容的指纹绑定、单次使用、
    /// 两分钟过期，所以"确认"针对的是这一份改动，不是"以后都允许"。
    pub(crate) fn confirmation_required(
        message: impl Into<String>,
        dangerous_keys: &[String],
        nonce: String,
        expires_in_seconds: u64,
    ) -> Self {
        let mut error = Self::plain(StatusCode::CONFLICT, message);
        error
            .details
            .insert("needs_confirmation".to_string(), json!(true));
        error
            .details
            .insert("dangerous_keys".to_string(), json!(dangerous_keys));
        error.details.insert("nonce".to_string(), json!(nonce));
        error
            .details
            .insert("expires_in_seconds".to_string(), json!(expires_in_seconds));
        error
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

    // 标注目录由 admin.annotation_dir 推导，启动时就建好：运维部署完要能把批次
    // scp 进来（scp 到不存在的目录会直接失败），不该先让人手工 mkdir。建不出来
    // 只告警，标注页会把原因显示出来。
    match annotation_api::ensure_dir() {
        Ok(path) => info!("数据标注目录: {}", path.display()),
        Err(error) => warn!("数据标注目录不可用: {}", error.message),
    }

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
            Some("annotation") => "/#/annotation",
            Some("system") => "/#/system",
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
struct IndexQuery {
    #[serde(default)]
    token: Option<String>,
    /// 可选落地页（白名单：overview / config / memory），便于做深链接书签。
    #[serde(default)]
    page: Option<String>,
}

/// 组装路由。
pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let protected = Router::new()
        .route("/api/session", get(auth::session))
        .route("/api/logout", post(auth::logout))
        .route("/api/status", get(status_api::status))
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
        .route("/api/annotation/batches", get(annotation_api::batches))
        .route("/api/annotation/queue", get(annotation_api::queue))
        .route("/api/annotation/sample", get(annotation_api::sample))
        .route("/api/annotation/mark", post(annotation_api::mark))
        .route("/api/annotation/export", post(annotation_api::export))
        .route("/api/annotation/download", get(annotation_api::download))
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
        .route("/api/waiting-room/reclaim", post(waiting_room_api::reclaim))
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
