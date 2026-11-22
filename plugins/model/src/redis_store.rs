//! Redis 连接与健康检查。
//!
//! 当前只负责可选 Redis 的连接、重试与 readiness，不写入业务数据。

use anyhow::{Context, Result, anyhow};
use kovi::tokio::runtime::{Handle, Id as RuntimeId};
use kovi::tokio::sync::Mutex;
use redis::aio::ConnectionManager;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const REDIS_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REDIS_COMMAND_TIMEOUT: Duration = Duration::from_millis(800);
const REDIS_INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
const REDIS_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

static REDIS_STATE: LazyLock<Mutex<RedisConnectionState>> =
    LazyLock::new(|| Mutex::new(RedisConnectionState::default()));

struct RedisConnectionState {
    store: Option<Arc<RedisStore>>,
    configured_url: Option<String>,
    retry_after: Option<Instant>,
    retry_delay: Duration,
}

impl Default for RedisConnectionState {
    fn default() -> Self {
        Self {
            store: None,
            configured_url: None,
            retry_after: None,
            retry_delay: REDIS_INITIAL_RETRY_DELAY,
        }
    }
}

impl RedisConnectionState {
    fn schedule_retry(&mut self, now: Instant) {
        let retry_delay = self.retry_delay;
        self.retry_after = Some(now + retry_delay);
        self.retry_delay = retry_delay.saturating_mul(2).min(REDIS_MAX_RETRY_DELAY);
    }
}

#[derive(Clone)]
pub(crate) struct RedisStore {
    connection: ConnectionManager,
    runtime_id: RuntimeId,
}

/// 初始化 Redis。未设置 `REDIS_URL` 时保持纯本地运行，不阻断机器人启动。
pub(crate) async fn initialize() {
    if std::env::var("REDIS_URL")
        .ok()
        .is_none_or(|url| url.trim().is_empty())
    {
        info!("未设置 REDIS_URL，运行态继续使用本地内存");
        return;
    }

    if get().await.is_some() {
        info!("Redis 运行态存储已启用");
    } else {
        warn!("Redis 不可用，运行态回退本地内存");
    }
}

pub(crate) async fn get() -> Option<Arc<RedisStore>> {
    let url = std::env::var("REDIS_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())?;
    let url = url.trim().to_string();
    let runtime_id = Handle::current().id();
    let now = Instant::now();
    let mut state = REDIS_STATE.lock().await;

    // 配置改变时立即丢弃旧连接并重新建立，避免进程必须重启才能生效。
    if state.configured_url.as_deref() != Some(url.as_str()) {
        state.store = None;
        state.configured_url = Some(url.clone());
        state.retry_after = None;
        state.retry_delay = REDIS_INITIAL_RETRY_DELAY;
    }
    // redis::ConnectionManager caches reconnect futures and timer handles from the Tokio
    // runtime that created it. Reusing it from another runtime can poll a timer after its
    // original runtime has shut down (notably in parallel tests).
    if state
        .store
        .as_ref()
        .is_some_and(|store| store.runtime_id != runtime_id)
    {
        state.store = None;
        state.retry_after = None;
        state.retry_delay = REDIS_INITIAL_RETRY_DELAY;
    }
    if let Some(store) = &state.store {
        return Some(Arc::clone(store));
    }
    if state
        .retry_after
        .is_some_and(|retry_after| retry_after > now)
    {
        return None;
    }

    match connect(&url, runtime_id).await {
        Some(store) => {
            let store = Arc::new(store);
            state.store = Some(Arc::clone(&store));
            state.retry_after = None;
            state.retry_delay = REDIS_INITIAL_RETRY_DELAY;
            Some(store)
        }
        None => {
            state.schedule_retry(now);
            None
        }
    }
}

async fn connect(url: &str, runtime_id: RuntimeId) -> Option<RedisStore> {
    let client = match redis::Client::open(url) {
        Ok(client) => client,
        Err(error) => {
            warn!("Redis URL 无效: {}", error);
            return None;
        }
    };
    let connection =
        match kovi::tokio::time::timeout(REDIS_CONNECT_TIMEOUT, client.get_connection_manager())
            .await
        {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => {
                warn!("Redis 连接失败: {}", error);
                return None;
            }
            Err(_) => {
                warn!("Redis 连接超时");
                return None;
            }
        };
    Some(RedisStore {
        connection,
        runtime_id,
    })
}

async fn mark_connection_unavailable(store: &Arc<RedisStore>) {
    let mut state = REDIS_STATE.lock().await;
    if state
        .store
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, store))
    {
        state.store = None;
        state.retry_delay = REDIS_INITIAL_RETRY_DELAY;
        state.schedule_retry(Instant::now());
    }
}

/// 返回 Redis 当前配置与连通状态，供系统信息命令展示。
pub(crate) async fn health_status() -> String {
    let configured = std::env::var("REDIS_URL")
        .ok()
        .is_some_and(|url| !url.trim().is_empty());
    if !configured {
        return "未配置（本地内存兜底）".to_string();
    }

    let Some(store) = get().await else {
        return "已配置但不可用（本地内存兜底）".to_string();
    };
    match store.ping().await {
        Ok(()) => "已启用且连通".to_string(),
        Err(_) => {
            mark_connection_unavailable(&store).await;
            "已配置但不可用（本地内存兜底）".to_string()
        }
    }
}

/// 启动 readiness 使用的强校验：未配置 Redis 时明确表示该依赖是可选的；一旦配置，
/// 就不能用“本地兜底”冒充生产已就绪。
pub(crate) async fn check_readiness() -> Result<()> {
    let configured = std::env::var("REDIS_URL")
        .ok()
        .is_some_and(|url| !url.trim().is_empty());
    if !configured {
        return Ok(());
    }
    let store = get()
        .await
        .ok_or_else(|| anyhow!("REDIS_URL 已配置但 Redis 尚未连接"))?;
    store.ping().await
}

impl RedisStore {
    async fn ping(&self) -> Result<()> {
        let mut connection = self.connection.clone();
        let _: String = kovi::tokio::time::timeout(
            REDIS_COMMAND_TIMEOUT,
            redis::cmd("PING").query_async(&mut connection),
        )
        .await
        .map_err(|_| anyhow!("Redis 探活超时"))?
        .context("Redis 探活失败")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{REDIS_INITIAL_RETRY_DELAY, REDIS_MAX_RETRY_DELAY, RedisConnectionState, get};
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn connection_failures_schedule_bounded_retries_instead_of_caching_none_forever() {
        let mut state = RedisConnectionState::default();
        let now = Instant::now();
        state.schedule_retry(now);
        assert_eq!(state.retry_after, Some(now + REDIS_INITIAL_RETRY_DELAY));
        assert!(state.retry_delay > REDIS_INITIAL_RETRY_DELAY);

        for _ in 0..16 {
            state.schedule_retry(now);
        }
        assert_eq!(state.retry_delay, REDIS_MAX_RETRY_DELAY);
        assert!(state.retry_after.is_some());
    }

    #[test]
    #[ignore = "requires Redis via REDIS_URL"]
    fn redis_health_reconnects_across_tokio_runtimes() {
        let first_runtime = kovi::tokio::runtime::Runtime::new().expect("应创建首个测试运行时");
        let first_store = first_runtime.block_on(async {
            let store = get().await.expect("REDIS_URL 应指向可用 Redis");
            store.ping().await.expect("首个运行时应能 PING Redis");
            store
        });
        drop(first_runtime);

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建第二个测试运行时")
            .block_on(async {
                let store = get().await.expect("第二个运行时应重新连接 Redis");
                assert!(
                    !Arc::ptr_eq(&first_store, &store),
                    "不能复用已退出运行时创建的连接管理器"
                );
                assert_eq!(
                    store.runtime_id,
                    kovi::tokio::runtime::Handle::current().id()
                );
                super::check_readiness()
                    .await
                    .expect("第二个运行时的 Redis readiness 应通过");
                assert_eq!(super::health_status().await, "已启用且连通");
            });
    }
}
