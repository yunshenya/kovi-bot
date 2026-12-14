//! 带版本资产的持久化（计划 §7.4）。
//!
//! 旧表的唯一约束包含 kind，切换接口却只接受名称与版本。所有写入先按名称取得
//! 事务锁，确保并发登记、切换与回滚都基于同一个最新状态。历史歧义保留给人处理。
//!
//! # 审计是另一张表，只追加
//!
//! `yunxi_asset_switches` 只 INSERT，没有 UPDATE/DELETE。它与 `AssetRegistry::history`
//! 是同一件事的两种形态：内存里那本账给纯逻辑用，这张表给"事后查"用。

use chrono::{DateTime, Utc};
use sqlx_core::executor::Executor;
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgConnection, PgPool, PgRow, Postgres};
use yunxi_core::asset::{AssetError, AssetKind, AssetRegistry, AssetSwitch, AssetVersion};

pub(crate) const VERSIONS_TABLE: &str = "yunxi_asset_versions";
pub(crate) const SWITCHES_TABLE: &str = "yunxi_asset_switches";

/// 种类在库里的拼写必须与 `AssetKind` 的 serde 名一致。
fn kind_str(kind: AssetKind) -> &'static str {
    match kind {
        AssetKind::Weights => "weights",
        AssetKind::Adapter => "adapter",
        AssetKind::Reranker => "reranker",
        AssetKind::ThresholdBundle => "threshold_bundle",
    }
}

fn kind_from_str(raw: &str) -> Option<AssetKind> {
    match raw {
        "weights" => Some(AssetKind::Weights),
        "adapter" => Some(AssetKind::Adapter),
        "reranker" => Some(AssetKind::Reranker),
        "threshold_bundle" => Some(AssetKind::ThresholdBundle),
        _ => None,
    }
}

pub(crate) async fn initialize_schema(pool: &PgPool) -> anyhow::Result<()> {
    query(AssertSqlSafe(format!(
        "CREATE TABLE IF NOT EXISTS {VERSIONS_TABLE} (
            id         UUID PRIMARY KEY,
            kind       TEXT NOT NULL,
            name       TEXT NOT NULL,
            version    TEXT NOT NULL,
            sha256     TEXT NOT NULL,
            active     BOOLEAN NOT NULL DEFAULT FALSE,
            created_at TIMESTAMPTZ NOT NULL,
            UNIQUE (kind, name, version)
        )"
    )))
    .execute(pool)
    .await?;
    // **一条规则交给数据库**：同一 (kind, name) 下，active 的行至多一条。
    query(AssertSqlSafe(format!(
        "CREATE UNIQUE INDEX IF NOT EXISTS {VERSIONS_TABLE}_one_active
           ON {VERSIONS_TABLE} (kind, name) WHERE active"
    )))
    .execute(pool)
    .await?;
    query(AssertSqlSafe(format!(
        "CREATE TABLE IF NOT EXISTS {SWITCHES_TABLE} (
            id           UUID PRIMARY KEY,
            kind         TEXT NOT NULL,
            name         TEXT NOT NULL,
            to_version   TEXT NOT NULL,
            from_version TEXT,
            rollback     BOOLEAN NOT NULL,
            actor        TEXT NOT NULL,
            occurred_at  TIMESTAMPTZ NOT NULL
        )"
    )))
    .execute(pool)
    .await?;
    Ok(())
}

async fn lock_asset<'a>(pool: &'a PgPool, name: &str) -> anyhow::Result<Transaction<'a, Postgres>> {
    let mut tx = pool.begin().await?;
    query("SELECT pg_advisory_xact_lock(hashtext('yunxi-asset'), hashtext($1))")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// 与 Core 共用重复登记判据，类别与指纹均一致时才幂等。
pub(crate) async fn register(pool: &PgPool, version: &AssetVersion) -> anyhow::Result<()> {
    let mut tx = lock_asset(pool, &version.name).await?;
    let existing = versions(&mut *tx, &version.name).await?;
    let registered = existing.iter().any(|item| item.version == version.version);
    AssetRegistry::restore(existing, vec![], vec![]).register(version.clone())?;
    if registered {
        tx.commit().await?;
        return Ok(());
    }
    query(AssertSqlSafe(format!(
        "INSERT INTO {VERSIONS_TABLE} (id, kind, name, version, sha256, active, created_at)
         VALUES ($1, $2, $3, $4, $5, FALSE, $6)"
    )))
    .bind(uuid::Uuid::new_v4())
    .bind(kind_str(version.kind))
    .bind(&version.name)
    .bind(&version.version)
    .bind(&version.sha256)
    .bind(Utc::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// 当前生效的版本（没有就是 `None`）。
pub(crate) async fn active<'a>(
    db: impl Executor<'a, Database = Postgres>,
    name: &str,
) -> anyhow::Result<Option<String>> {
    let mut found: Vec<String> = query_scalar(AssertSqlSafe(format!(
        "SELECT version FROM {VERSIONS_TABLE} WHERE name = $1 AND active LIMIT 2"
    )))
    .bind(name)
    .fetch_all(db)
    .await?;
    anyhow::ensure!(
        found.len() <= 1,
        "资产 {name} 有多个生效版本，需核对历史登记"
    );
    Ok(found.pop())
}

/// 一个名字下登记过的所有版本。
pub(crate) async fn versions<'a>(
    db: impl Executor<'a, Database = Postgres>,
    name: &str,
) -> anyhow::Result<Vec<AssetVersion>> {
    let rows: Vec<PgRow> = query(AssertSqlSafe(format!(
        "SELECT kind, name, version, sha256 FROM {VERSIONS_TABLE} WHERE name = $1 ORDER BY created_at ASC"
    )))
    .bind(name)
    .fetch_all(db)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let kind = kind_from_str(&row.try_get::<String, _>("kind")?)
            .ok_or_else(|| anyhow::anyhow!("库里出现了认不得的资产种类"))?;
        out.push(AssetVersion::new(
            kind,
            row.try_get::<String, _>("name")?,
            row.try_get::<String, _>("version")?,
            row.try_get::<String, _>("sha256")?,
        )?);
    }
    Ok(out)
}

/// 把一个名字下的全部状态读进 [`AssetRegistry`]（版本 / 当前生效 / 历史）。
async fn load(conn: &mut PgConnection, name: &str) -> anyhow::Result<AssetRegistry> {
    let versions = versions(&mut *conn, name).await?;
    let active = active(&mut *conn, name).await?;
    let history = switches_for(conn, name).await?;
    Ok(AssetRegistry::restore(
        versions,
        active.map(|v| (name.to_owned(), v)).into_iter().collect(),
        history,
    ))
}

/// **切换**（`rollback` 为真时按"撤销最近一次"走）。
///
/// # 规则只在一处
///
/// 判定（同名只有一个生效、回滚是撤销最近一次、拒绝原因）**全部由
/// [`AssetRegistry`] 给出**——存储层只做三件事：读进、落盘、记审计。
/// 另写一份"先取消旧的再置新的"，两处迟早漂开，而漂开的那天"哪个在生效"就有两种答案。
///（数据库那条**部分唯一索引**仍在：它是最后的保险。）
pub(crate) async fn switch(
    pool: &PgPool,
    name: &str,
    to_version: &str,
    actor: &str,
    rollback: bool,
) -> anyhow::Result<AssetSwitch> {
    let mut tx = lock_asset(pool, name).await?;
    let mut registry = load(&mut tx, name).await?;
    let now = Utc::now();
    let moved: Result<AssetSwitch, AssetError> = if rollback {
        registry.rollback(name, actor, now)
    } else {
        registry.activate(name, to_version, actor, now)
    };
    let entry = moved?;
    persist(&mut tx, &entry).await?;
    tx.commit().await?;
    Ok(entry)
}

/// 落盘一次切换：一个事务里"取消旧的 + 置上新的 + 记一行审计"。
async fn persist(conn: &mut PgConnection, entry: &AssetSwitch) -> anyhow::Result<()> {
    query(AssertSqlSafe(format!(
        "UPDATE {VERSIONS_TABLE} SET active = FALSE WHERE name = $1 AND active"
    )))
    .bind(&entry.name)
    .execute(&mut *conn)
    .await?;
    let activated = query(AssertSqlSafe(format!(
        "UPDATE {VERSIONS_TABLE} SET active = TRUE WHERE name = $1 AND version = $2 AND kind = $3"
    )))
    .bind(&entry.name)
    .bind(&entry.to_version)
    .bind(kind_str(entry.kind))
    .execute(&mut *conn)
    .await?;
    anyhow::ensure!(
        activated.rows_affected() == 1,
        "切换必须恰好激活一个资产版本"
    );
    query(AssertSqlSafe(format!(
        "INSERT INTO {SWITCHES_TABLE}
           (id, kind, name, to_version, from_version, rollback, actor, occurred_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"
    )))
    .bind(uuid::Uuid::new_v4())
    .bind(kind_str(entry.kind))
    .bind(&entry.name)
    .bind(&entry.to_version)
    .bind(entry.from_version.clone())
    .bind(entry.rollback)
    .bind(&entry.actor)
    .bind(entry.at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// 某个名字下的切换历史（**正序**——`AssetRegistry::restore` 要正序）。
async fn switches_for(conn: &mut PgConnection, name: &str) -> anyhow::Result<Vec<AssetSwitch>> {
    let rows: Vec<PgRow> = query(AssertSqlSafe(format!(
        "SELECT kind, name, to_version, from_version, rollback, actor, occurred_at
           FROM {SWITCHES_TABLE} WHERE name = $1 ORDER BY occurred_at ASC, id ASC"
    )))
    .bind(name)
    .fetch_all(conn)
    .await?;
    rows_to_switches(rows)
}

/// 回滚 = **撤销最近一次切换**（规则在 `AssetRegistry::rollback` 里，这里只转发）。
pub(crate) async fn rollback(
    pool: &PgPool,
    name: &str,
    actor: &str,
) -> anyhow::Result<AssetSwitch> {
    switch(pool, name, "", actor, true).await
}

/// 审计：最近若干次切换（只读）。
pub(crate) async fn recent_switches(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<AssetSwitch>> {
    let rows: Vec<PgRow> = query(AssertSqlSafe(format!(
        "SELECT kind, name, to_version, from_version, rollback, actor, occurred_at
           FROM {SWITCHES_TABLE} ORDER BY occurred_at DESC, id DESC LIMIT $1"
    )))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows_to_switches(rows)
}

fn rows_to_switches(rows: Vec<PgRow>) -> anyhow::Result<Vec<AssetSwitch>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let kind = kind_from_str(&row.try_get::<String, _>("kind")?)
            .ok_or_else(|| anyhow::anyhow!("认不得的资产种类"))?;
        out.push(AssetSwitch {
            kind,
            name: row.try_get("name")?,
            to_version: row.try_get("to_version")?,
            from_version: row.try_get("from_version")?,
            rollback: row.try_get("rollback")?,
            actor: row.try_get("actor")?,
            at: row.try_get::<DateTime<Utc>, _>("occurred_at")?,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    async fn asset_identity_and_activation_are_atomic() -> anyhow::Result<()> {
        use sqlx_postgres::{PgConnectOptions, PgPoolOptions};
        let options = std::env::var("DATABASE_URL")?.parse::<PgConnectOptions>()?;
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await?;
        let schema = format!("assets_{}", uuid::Uuid::new_v4().simple());
        query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await?;
        initialize_schema(&pool).await?;
        let name = "example";
        let v1 = AssetVersion::new(AssetKind::Weights, name, "v1", "a".repeat(64))?;
        let alternate = AssetVersion {
            kind: AssetKind::Adapter,
            ..v1.clone()
        };
        let (left, right) = tokio::join!(register(&pool, &v1), register(&pool, &alternate));
        let first = match (left, right) {
            (Ok(()), Err(error)) if error.is::<AssetError>() => v1,
            (Err(error), Ok(())) if error.is::<AssetError>() => alternate,
            result => panic!("同名同版本只能登记一种资产: {result:?}"),
        };
        register(&pool, &first).await?;
        assert!(
            register(
                &pool,
                &AssetVersion {
                    sha256: "b".repeat(64),
                    ..first.clone()
                }
            )
            .await
            .unwrap_err()
            .is::<AssetError>()
        );
        assert_eq!(versions(&pool, name).await?, std::slice::from_ref(&first));
        switch(&pool, name, "v1", "test", false).await?;
        for version in ["v2", "v3"] {
            register(
                &pool,
                &AssetVersion {
                    version: version.into(),
                    ..first.clone()
                },
            )
            .await?;
        }
        let (left, right) = tokio::join!(
            switch(&pool, name, "v2", "test", false),
            switch(&pool, name, "v3", "test", false)
        );
        let (left, right) = (left?, right?);
        let (before, after) = if left.from_version.as_deref() == Some("v1") {
            (left, right)
        } else {
            (right, left)
        };
        assert_eq!(before.from_version.as_deref(), Some("v1"));
        assert_eq!(after.from_version.as_ref(), Some(&before.to_version));
        assert_eq!(active(&pool, name).await?, Some(after.to_version));
        let mut missing = rollback(&pool, name, "test").await?;
        assert_eq!(missing.to_version, before.to_version);
        // 若目标已消失，不能提交取消旧版本的更新，也不能追加审计。
        missing.to_version = "absent".into();
        let mut transaction = lock_asset(&pool, name).await?;
        assert!(persist(&mut transaction, &missing).await.is_err());
        transaction.rollback().await?;

        // 模拟存量数据存在两个同名同版本的目标，禁止挑第一条或改动旧状态。
        query(AssertSqlSafe(format!(
            "INSERT INTO {VERSIONS_TABLE} (id, kind, name, version, sha256, created_at)
            VALUES ($1, 'reranker', $2, 'v1', $3, NOW())"
        )))
        .bind(uuid::Uuid::new_v4())
        .bind(name)
        .bind(&first.sha256)
        .execute(&pool)
        .await?;
        let err = switch(&pool, name, "v1", "test", false).await.unwrap_err();
        assert!(err.is::<AssetError>());
        assert_eq!(active(&pool, name).await?, Some(before.to_version));
        query(AssertSqlSafe(format!(
            "UPDATE {VERSIONS_TABLE} SET active = TRUE WHERE kind = 'reranker'"
        )))
        .execute(&pool)
        .await?;
        assert!(active(&pool, name).await.is_err());
        assert!(rollback(&pool, name, "test").await.is_err());
        assert_eq!(recent_switches(&pool, 10).await?.len(), 4);
        pool.close().await;
        query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        Ok(())
    }

    /// 拼写必须与 `AssetKind` 的 serde 名一致——两个方向都要对得上。
    ///
    /// 这一条不需要数据库：它比的是"枚举 → 字符串"与"字符串 → 枚举"是不是互逆。
    /// 变异：把 `kind_str` 里 `Weights => "weights"` 改成 `"model_weights"` ⇒ 这条红。
    #[test]
    fn kind_spellings_round_trip() {
        for kind in [
            AssetKind::Weights,
            AssetKind::Adapter,
            AssetKind::Reranker,
            AssetKind::ThresholdBundle,
        ] {
            let raw = kind_str(kind);
            assert_eq!(kind_from_str(raw), Some(kind), "`{raw}` 要能解回它自己");
            // 与 serde 名对齐（库里那列就是按这个拼写写的）
            let serde_name = serde_json::to_string(&kind).expect("枚举该能序列化");
            assert_eq!(
                serde_name.trim_matches('"'),
                raw,
                "库里的拼写要与 AssetKind 的 serde 名一致"
            );
        }
        assert_eq!(
            kind_from_str("something_else"),
            None,
            "认不得的不能猜一个默认值"
        );
    }
}
