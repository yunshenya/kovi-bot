//! Yunxi 持久化与领域存储。
//!
//! legacy 回合退役后，这里只保留仍被 surf、管理后台与存储层使用的部分：
//! 连接池、身份/记忆/关系存储、语料与资产/任务账本，以及 canonical owner 路由。

pub(crate) mod asset_files;
pub(crate) mod asset_store;
pub(crate) mod corpus_export;
pub(crate) mod database;
pub(crate) mod dialogue_store;
pub(crate) mod embedding;
pub(crate) mod hygiene_verifiers;
mod identity_store;
mod memory_recall_log;
mod memory_store;
pub(crate) mod oauth;
mod owner_lock;
pub(crate) mod peer_context;
pub(crate) mod planted_truth;
pub(crate) mod qq;
mod relation_store;
pub(crate) mod release_gate;
mod retrieval_audit;
mod schema;
pub(crate) mod task_entry_store;
pub(crate) mod task_runner;
mod verifier_store;

use anyhow::{Context, Result};
use identity_store::PostgresIdentityStore;
use kovi::tokio::sync::RwLock as AsyncRwLock;
use memory_store::PostgresMemoryStore;
use relation_store::PostgresRelationStore;
use std::sync::{Arc, OnceLock, RwLock};
use tracing::{info, warn};

static IDENTITY_STORE: OnceLock<Arc<PostgresIdentityStore>> = OnceLock::new();
static MEMORY_STORE: OnceLock<Arc<PostgresMemoryStore>> = OnceLock::new();
static RELATION_STORE: OnceLock<Arc<PostgresRelationStore>> = OnceLock::new();

/// canonical owner 的 QQ 路由：配置里只给 `owner_person_id`，QQ 号要从身份存储解析。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerQqRoute {
    Unconfigured,
    Unavailable,
    Resolved(i64),
}

static OWNER_QQ_ROUTE: OnceLock<RwLock<OwnerQqRoute>> = OnceLock::new();
static DELIVERY_ROUTE_LOCK: AsyncRwLock<()> = AsyncRwLock::const_new(());

/// legacy Core 存储默认退役；只有显式 opt-in 时才建表/安装 store。
///
/// 2026-11-04 起 `yunxi_*` 数据面下线：生产只保留 `surf_*` 与连接池。
/// 离线导出、管理后台的历史页等需要旧表时，显式设 `KOVI_LEGACY_STORES=1`。
pub(crate) fn legacy_stores_enabled() -> bool {
    std::env::var("KOVI_LEGACY_STORES").is_ok_and(|value| value.trim() == "1")
}

/// 建表与 store 安装。重复调用是幂等的。
pub(crate) async fn initialize_database() -> Result<()> {
    if IDENTITY_STORE.get().is_some()
        && MEMORY_STORE.get().is_some()
        && RELATION_STORE.get().is_some()
    {
        return Ok(());
    }

    let pool = database::pool().context("PostgreSQL 连接池尚未初始化")?;
    if !legacy_stores_enabled() {
        info!(
            "legacy yunxi_* 存储已退役；本进程只初始化连接池（需要旧表时设 KOVI_LEGACY_STORES=1）"
        );
        return Ok(());
    }
    if IDENTITY_STORE.get().is_none() {
        let store = Arc::new(PostgresIdentityStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = IDENTITY_STORE.set(store);
    }
    initialize_owner_route().await;
    if MEMORY_STORE.get().is_none() {
        let identities = IDENTITY_STORE
            .get()
            .cloned()
            .context("Yunxi identity store 尚未初始化")?;
        let store = Arc::new(PostgresMemoryStore::new(identities, pool.clone()));
        store.initialize_schema().await?;
        let _ = MEMORY_STORE.set(store);
    }
    if RELATION_STORE.get().is_none() {
        let store = Arc::new(PostgresRelationStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = RELATION_STORE.set(store);
    }
    // 对话语料：只建表与擦除；建表失败要挡住启动，静默缺表会让写入以更难查的方式失败。
    dialogue_store::initialize_schema(&pool).await?;
    if let Err(error) = asset_store::initialize_schema(&pool).await {
        warn!("资产版本表初始化失败，资产切换与回滚没有落点: {error}");
    }
    if let Err(error) = task_entry_store::initialize_schema(&pool).await {
        warn!("任务条目表初始化失败，第 5 步的条目读数为空: {error}");
    }
    if let Err(error) = verifier_store::initialize_schema(&pool).await {
        warn!("验证器判定账本初始化失败，门禁判定不会留档: {error}");
    }
    Ok(())
}

async fn initialize_owner_route() {
    let _ = refresh_owner_route().await;
}

async fn resolve_owner_route_authoritatively() -> OwnerQqRoute {
    let Some(owner_uuid) = crate::config::get().identity().owner_person_id() else {
        return OwnerQqRoute::Unconfigured;
    };
    let Some(store) = IDENTITY_STORE.get() else {
        return OwnerQqRoute::Unavailable;
    };
    match store
        .qq_external_identities_for_person(yunxi_core::PersonId::from_uuid(owner_uuid))
        .await
    {
        Ok(ids) if ids.len() == 1 => ids[0]
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .map_or(OwnerQqRoute::Unavailable, OwnerQqRoute::Resolved),
        Ok(ids) => {
            kovi::log::warn!(
                "canonical Yunxi owner must have exactly one QQ identity, found {}",
                ids.len()
            );
            OwnerQqRoute::Unavailable
        }
        Err(error) => {
            kovi::log::warn!("canonical Yunxi owner QQ route lookup failed: {error}");
            OwnerQqRoute::Unavailable
        }
    }
}

fn cache_owner_route(route: OwnerQqRoute) {
    let cache = OWNER_QQ_ROUTE.get_or_init(|| RwLock::new(OwnerQqRoute::Unavailable));
    if let Ok(mut cached) = cache.write() {
        *cached = route;
    }
}

fn cached_owner_route() -> Option<OwnerQqRoute> {
    OWNER_QQ_ROUTE.get().map(|cache| {
        cache
            .read()
            .map_or(OwnerQqRoute::Unavailable, |route| *route)
    })
}

/// Whether a QQ user is the configured canonical owner. `Some(false)` means
/// the canonical owner is configured and this user is not it; `None` means the
/// canonical owner is not configured and callers may apply legacy fallback.
pub(crate) fn canonical_owner_matches(user_id: i64) -> Option<bool> {
    match cached_owner_route() {
        Some(OwnerQqRoute::Resolved(owner)) => Some(owner == user_id),
        Some(OwnerQqRoute::Unavailable) => Some(false),
        Some(OwnerQqRoute::Unconfigured) => None,
        None => crate::config::get()
            .identity()
            .owner_person_id()
            .map(|_| false),
    }
}

async fn refresh_owner_route() -> OwnerQqRoute {
    let _route_guard = DELIVERY_ROUTE_LOCK.read().await;
    refresh_owner_route_while_locked().await
}

async fn refresh_owner_route_while_locked() -> OwnerQqRoute {
    let route = resolve_owner_route_authoritatively().await;
    cache_owner_route(route);
    route
}

pub(crate) fn identity_store() -> Option<Arc<PostgresIdentityStore>> {
    IDENTITY_STORE.get().cloned()
}

pub(crate) fn memory_store() -> Option<Arc<PostgresMemoryStore>> {
    MEMORY_STORE.get().cloned()
}

#[allow(dead_code)]
pub(crate) fn relation_store() -> Option<Arc<PostgresRelationStore>> {
    RELATION_STORE.get().cloned()
}

pub(crate) async fn export_person_json(person_id: uuid::Uuid) -> Result<String> {
    let store = IDENTITY_STORE
        .get()
        .context("Yunxi identity store 尚未初始化")?;
    let export = store
        .export_person(yunxi_core::PersonId::from_uuid(person_id))
        .await
        .map_err(anyhow::Error::from)?;
    serde_json::to_string_pretty(&export).context("serialize Yunxi person export")
}

pub(crate) async fn import_person_json(payload: &str) -> Result<uuid::Uuid> {
    let _route_guard = DELIVERY_ROUTE_LOCK.write().await;
    let store = IDENTITY_STORE
        .get()
        .context("Yunxi identity store 尚未初始化")?;
    let export: identity_store::PortablePersonExport =
        serde_json::from_str(payload).context("parse Yunxi person export")?;
    let person_id = store
        .import_person(&export)
        .await
        .map_err(anyhow::Error::from)?;
    let _ = refresh_owner_route_while_locked().await;
    Ok(person_id.into_uuid())
}

pub(crate) async fn unlink_external_identity(platform: &str, external_id: &str) -> Result<bool> {
    let _route_guard = DELIVERY_ROUTE_LOCK.write().await;
    let store = IDENTITY_STORE
        .get()
        .context("Yunxi identity store 尚未初始化")?;
    let platform = yunxi_core::PlatformId::new(platform.to_owned())
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let external = yunxi_core::ExternalIdentity::new(platform, external_id.to_owned())
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    if crate::config::get().identity().owner_person_id().is_some() {
        cache_owner_route(OwnerQqRoute::Unavailable);
    }
    let unlinked = store
        .unlink_external_identity(&external)
        .await
        .map_err(anyhow::Error::from);
    let _ = refresh_owner_route_while_locked().await;
    let unlinked = unlinked?;
    Ok(unlinked)
}
