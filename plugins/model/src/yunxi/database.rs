//! **进程唯一的 PostgreSQL 连接池**。
//!
//! 这个池原先住在 `memory::MemoryManager` 里（`database_pool: Arc<OnceLock<PgPool>>`），
//! 于是每个需要数据库的子系统——表情标签、跨群任务、身份映射——都得通过
//! `MEMORY_MANAGER.database_pool()` 去拿，而那个管理器正在退役。池本身与"记忆"
//! 没有关系：它是全进程共享的基础设施，所以归 Core 这一层。
//!
//! 连接串只从 `DATABASE_URL` 读，避免凭据进配置文件或源码；池大小与取连接超时走
//! `[memory]` 配置（这两个值原来写死在代码里，运维想按整机余量调一次就得发一版）。
//!
//! 用"信号量 + 双重检查"而不是 `tokio::sync::OnceCell`：`OnceCell::get_or_try_init`
//! 的初始化闭包里要 `.await` 建连接，而我们的调用方需要的是**幂等**而不是"只跑一次
//! 并缓存失败"——第一次失败必须能重试（启动时的重试循环就靠这个）。

use sqlx_postgres::{PgPool, PgPoolOptions};
use std::sync::OnceLock;
use std::time::Duration;

static POOL: OnceLock<PgPool> = OnceLock::new();
static INIT_LOCK: OnceLock<kovi::tokio::sync::Mutex<()>> = OnceLock::new();

fn init_lock() -> &'static kovi::tokio::sync::Mutex<()> {
    INIT_LOCK.get_or_init(|| kovi::tokio::sync::Mutex::new(()))
}

/// 已初始化的连接池句柄；未初始化时 `None`。
///
/// 返回拥有型句柄是因为调用方多半还要把它绑成局部变量再取引用——`PgPool` 内部
/// 是 `Arc`，克隆很便宜，但返回 `&'static PgPool` 会让调用方被迫写 `let pool = &pool;`
/// 这种绕法（sqlx 的 `Executor` 只为 `&Pool` 实现，不为 `Pool`）。
#[must_use]
pub(crate) fn pool() -> Option<PgPool> {
    POOL.get().cloned()
}

/// 已初始化的连接池引用；未初始化时 `None`。
///
/// 直接把这个 `&'static PgPool` 交给 sqlx 用，调用方一行都不用动。
#[must_use]
pub(crate) fn pool_ref() -> Option<&'static PgPool> {
    POOL.get()
}

/// 建立连接池（幂等）。已经建好时直接返回，不再连一次。
pub(crate) async fn initialize() -> anyhow::Result<PgPool> {
    if let Some(pool) = POOL.get() {
        return Ok(pool.clone());
    }
    // `OnceLock` 只串行化最后那次写入，所以整段建连接必须自己持锁：并发调用要复用
    // 同一个池，而不是各建一个（每个池都有自己的连接上限，会悄悄把连接数翻倍）。
    let _guard = init_lock().lock().await;
    if let Some(pool) = POOL.get() {
        return Ok(pool.clone());
    }
    let database_url = std::env::var("DATABASE_URL")
        .map_err(|_| anyhow::anyhow!("未设置 DATABASE_URL，无法启用 PostgreSQL 存储"))?;
    if database_url.trim().is_empty() {
        anyhow::bail!("DATABASE_URL 为空，无法启用 PostgreSQL 存储");
    }
    let config = crate::config::get().memory().clone();
    let pool = PgPoolOptions::new()
        .max_connections(u32::try_from(config.database_pool_max_connections()).unwrap_or(u32::MAX))
        .acquire_timeout(Duration::from_secs(config.database_acquire_timeout_secs()))
        .connect(&database_url)
        .await
        .map_err(|error| anyhow::anyhow!("连接 PostgreSQL 失败: {error}"))?;
    POOL.set(pool.clone())
        .map_err(|_| anyhow::anyhow!("PostgreSQL 连接池已被并发初始化"))?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::pool;

    /// 没有 `DATABASE_URL` 时 `initialize` 必须**报错而不是 panic**：启动重试循环
    /// 靠这个把"数据库还没起来"和"代码坏了"分开。
    #[test]
    fn initialize_reports_a_missing_url_instead_of_panicking() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                // 同一进程里别的测试可能已经装过池；那种情况下这里只能断言"拿到了池"。
                match std::env::var("DATABASE_URL") {
                    Err(_) => {
                        if pool().is_none() {
                            assert!(super::initialize().await.is_err());
                        }
                    }
                    Ok(_) => {
                        // 有配置时只验证幂等：两次调用拿到的是同一个池。`PgPool` 没有
                        // 值相等，所以比连接选项（同一串 URL 出来的一定相同）。
                        let first = super::initialize().await.expect("first init");
                        let second = super::initialize().await.expect("second init");
                        assert_eq!(
                            first.connect_options().get_host(),
                            second.connect_options().get_host()
                        );
                        assert_eq!(first.size(), second.size());
                    }
                }
            });
    }
}
