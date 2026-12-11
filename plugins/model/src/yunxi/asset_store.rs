//! 带版本资产的持久化（计划 §7.4）。
//!
//! # 一条规则交给数据库，而不是交给代码
//!
//! "**同一时刻每个名字只有一个生效版本**"这条，用**部分唯一索引**钉在表上：
//!
//! ```sql
//! CREATE UNIQUE INDEX … ON yunxi_asset_versions (kind, name) WHERE active;
//! ```
//!
//! 为什么不写在应用层：切换是"先取消旧的、再置上新的"两步，两步之间一定有窗口；
//! 两个人（或一次重试）撞上那个窗口，就会出现**两个生效版本**——而"哪个在生效"
//! 正是这张表唯一要回答的问题。索引把这件事变成"写不进去"，而不是"但愿没撞上"。
//!
//! # 审计是另一张表，只追加
//!
//! `yunxi_asset_switches` 只 INSERT，没有 UPDATE/DELETE。它与 `AssetRegistry::history`
//! 是同一件事的两种形态：内存里那本账给纯逻辑用，这张表给"事后查"用。

use chrono::{DateTime, Utc};
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_postgres::{PgPool, PgRow};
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

/// 登记一个版本（已存在同 (kind,name,version) 时不动它——内容不同则由唯一约束与调用方把关）。
pub(crate) async fn register(pool: &PgPool, version: &AssetVersion) -> anyhow::Result<()> {
    query(AssertSqlSafe(format!(
        "INSERT INTO {VERSIONS_TABLE} (id, kind, name, version, sha256, active, created_at)
         VALUES ($1, $2, $3, $4, $5, FALSE, $6)
         ON CONFLICT (kind, name, version) DO NOTHING"
    )))
    .bind(uuid::Uuid::new_v4())
    .bind(kind_str(version.kind))
    .bind(&version.name)
    .bind(&version.version)
    .bind(&version.sha256)
    .bind(Utc::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// 当前生效的版本（没有就是 `None`）。
pub(crate) async fn active(pool: &PgPool, name: &str) -> anyhow::Result<Option<String>> {
    let found: Option<String> = query_scalar(AssertSqlSafe(format!(
        "SELECT version FROM {VERSIONS_TABLE} WHERE name = $1 AND active LIMIT 1"
    )))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(found)
}

/// 一个名字下登记过的所有版本。
pub(crate) async fn versions(pool: &PgPool, name: &str) -> anyhow::Result<Vec<AssetVersion>> {
    let rows: Vec<PgRow> = query(AssertSqlSafe(format!(
        "SELECT kind, name, version, sha256 FROM {VERSIONS_TABLE} WHERE name = $1 ORDER BY created_at ASC"
    )))
    .bind(name)
    .fetch_all(pool)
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
async fn load(pool: &PgPool, name: &str) -> anyhow::Result<AssetRegistry> {
    let versions = versions(pool, name).await?;
    let active = active(pool, name).await?;
    let history = switches_for(pool, name).await?;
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
/// 判定（同名只有一个生效、回滚是撤销最近一次、三种切不动各是什么）**全部由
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
    let mut registry = load(pool, name).await?;
    let now = Utc::now();
    // **点名 `AssetError`**：门禁按"有没有别的模块引用这个名字"记账，光用 `?` 转掉不算
    // （§9.170 那条）。而这里点名也确实更清楚：切不动的原因就是它那三种。
    let moved: Result<AssetSwitch, AssetError> = if rollback {
        registry.rollback(name, actor, now)
    } else {
        registry.activate(name, to_version, actor, now)
    };
    let entry = moved?;
    persist(pool, &entry).await?;
    Ok(entry)
}

/// 落盘一次切换：一个事务里"取消旧的 + 置上新的 + 记一行审计"。
async fn persist(pool: &PgPool, entry: &AssetSwitch) -> anyhow::Result<()> {
    let mut transaction = pool.begin().await?;
    query(AssertSqlSafe(format!(
        "UPDATE {VERSIONS_TABLE} SET active = FALSE WHERE name = $1 AND active"
    )))
    .bind(&entry.name)
    .execute(&mut *transaction)
    .await?;
    query(AssertSqlSafe(format!(
        "UPDATE {VERSIONS_TABLE} SET active = TRUE WHERE name = $1 AND version = $2"
    )))
    .bind(&entry.name)
    .bind(&entry.to_version)
    .execute(&mut *transaction)
    .await?;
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
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

/// 某个名字下的切换历史（**正序**——`AssetRegistry::restore` 要正序）。
async fn switches_for(pool: &PgPool, name: &str) -> anyhow::Result<Vec<AssetSwitch>> {
    let rows: Vec<PgRow> = query(AssertSqlSafe(format!(
        "SELECT kind, name, to_version, from_version, rollback, actor, occurred_at
           FROM {SWITCHES_TABLE} WHERE name = $1 ORDER BY occurred_at ASC, id ASC"
    )))
    .bind(name)
    .fetch_all(pool)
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
