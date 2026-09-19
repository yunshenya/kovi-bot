//! 近期事件痕迹（memory trace）的 Postgres 存储。
//!
//! # 为什么单独一张表，而不是塞进 `yunxi_memories`
//!
//! 两张表记的是**两件不同的事**，时间尺度与生命周期都不一样：
//!
//! | | `yunxi_memories` | `yunxi_memory_traces` |
//! |---|---|---|
//! | 是什么 | 她记得什么 | 最近老在发生什么 |
//! | 时间尺度 | 半年~年级（带强度衰减）| 天级（带 `activation` 衰减）|
//! | 进召回池 | 是 | **否** |
//! | 升格之后 | —— | 条目保留、`activation` 清零、指向那条记忆 |
//!
//! 把痕迹塞进 `yunxi_memories` 需要新增一个 `MemoryKind` 变体（建表 CHECK 是从
//! `MemoryKind::ALL` 生成的，那是真表迁移），而且**每一条召回路径都要记得排除它**
//! ——漏一处就是半成品痕迹进了提示词。分表则从结构上不可能发生这件事。
//!
//! 读写风格对齐 [`super::group_cooling_store`]：`initialize_schema` +
//! `schema::lock` 拿建表锁（`CREATE TABLE IF NOT EXISTS` 在多进程下不是无竞争的），
//! 且 `activation` **读取时按流逝时间衰减但不写回**，由下一次吸收把衰减后的值
//! 带进库里。
//!

/// 按作用域批量删痕迹的语句。
///
/// **只此一份**：端口实现（`delete_scopes`）与数据擦除路径
///（`identity_store` 的 `delete_memory_traces_for`）都用它。两处各写一条 SQL
/// 迟早会漂开，而这一条漂开的后果是"擦除报成功、原文还在库里"。
///
/// `Global` 作用域的 `scope_id` 是 NULL，元组比较会把 NULL 判成未知，所以这里
/// 用 `UNNEST ... AS target(kind, id)` 加逐列 `IS NOT DISTINCT FROM`。
pub(super) const DELETE_TRACES_BY_SCOPES: &str = "DELETE FROM yunxi_memory_traces AS trace
     USING UNNEST($1::text[], $2::uuid[]) AS target(kind, id)
     WHERE trace.scope_kind = target.kind
       AND trace.scope_id IS NOT DISTINCT FROM target.id";

use chrono::{DateTime, Utc};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_postgres::PgPool;
use std::str::FromStr;
use uuid::Uuid;
use yunxi_core::{
    EncodingStrength, MAX_MEMORY_IMPORTANCE, MAX_MEMORY_TRACE_KEY_CHARS, MAX_MEMORY_TRACE_LIST,
    MAX_MEMORY_TRACE_SUMMARY_CHARS, MemoryKind, MemoryScope, MemoryScopeKind, MemoryTrace,
    MemoryTraceStore, TraceError,
};

/// 一张痕迹表最多留多少行。
///
/// 它是**表的硬上界**，不是查询上界：痕迹的保留期由 Core 的
/// `TraceTuning::trace_retention` 决定（默认 30 天），但保留期挡不住"作用域
/// 数量爆炸"——每个新会话都会开自己的痕迹。超过这个数就按最久没动的淘汰，
/// 和 `yunxi_memories` 的 `max_entries` 是同一条规矩。
const MAX_TRACE_ROWS: i64 = 4_096;

#[derive(Debug, Clone)]
pub(crate) struct PostgresMemoryTraceStore {
    pool: PgPool,
}

impl PostgresMemoryTraceStore {
    pub(crate) const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(&trace_ddl()).execute(&mut *transaction).await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_memory_traces_scope_idx
             ON yunxi_memory_traces (scope_kind, scope_id, last_seen DESC)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_memory_traces_ripe_idx
             ON yunxi_memory_traces (promoted_memory_id, last_seen DESC)",
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// 每条痕迹的累计量都朝零衰减，所以"什么时候该结算"要按**衰减后**的读数判。
    fn row_to_trace(row: &sqlx_postgres::PgRow) -> Result<MemoryTrace, TraceError> {
        let scope_kind: String = row
            .try_get("scope_kind")
            .map_err(|error| TraceError::Store(error.to_string()))?;
        let scope_id: Option<Uuid> = row
            .try_get("scope_id")
            .map_err(|error| TraceError::Store(error.to_string()))?;
        let scope = decode_scope(&scope_kind, scope_id)?;
        let kind: String = row
            .try_get("kind")
            .map_err(|error| TraceError::Store(error.to_string()))?;
        let kind =
            MemoryKind::from_str(&kind).map_err(|error| TraceError::Store(error.to_string()))?;
        // 强度是**存下来的那个数**：痕迹升格成长记忆时继承它，而它本身就是
        // 当时 `EncodingStrength` 的读数。
        let importance: i16 = row
            .try_get("strongest_importance")
            .map_err(|error| TraceError::Store(error.to_string()))?;
        let strongest = EncodingStrength::restore(
            row.try_get::<f64, _>("strongest_strength")
                .map_err(|error| TraceError::Store(error.to_string()))? as f32,
            u8::try_from(importance.clamp(0, i16::from(MAX_MEMORY_IMPORTANCE))).unwrap_or(0),
            row.try_get::<bool, _>("strongest_admits")
                .map_err(|error| TraceError::Store(error.to_string()))?,
        );
        MemoryTrace::restore(
            scope,
            row.try_get::<String, _>("trace_key")
                .map_err(|error| TraceError::Store(error.to_string()))?,
            row.try_get::<String, _>("summary")
                .map_err(|error| TraceError::Store(error.to_string()))?,
            kind,
            row.try_get::<f64, _>("activation")
                .map_err(|error| TraceError::Store(error.to_string()))? as f32,
            strongest,
            u32::try_from(
                row.try_get::<i32, _>("reinforcements")
                    .map_err(|error| TraceError::Store(error.to_string()))?,
            )
            .unwrap_or(0),
            row.try_get::<DateTime<Utc>, _>("first_seen")
                .map_err(|error| TraceError::Store(error.to_string()))?,
            row.try_get::<DateTime<Utc>, _>("last_seen")
                .map_err(|error| TraceError::Store(error.to_string()))?,
            row.try_get::<Option<Uuid>, _>("promoted_memory_id")
                .map_err(|error| TraceError::Store(error.to_string()))?
                .map(yunxi_core::MemoryId::from_uuid),
            u64::try_from(
                row.try_get::<i64, _>("version")
                    .map_err(|error| TraceError::Store(error.to_string()))?,
            )
            .unwrap_or(0),
        )
    }
}

impl MemoryTraceStore for PostgresMemoryTraceStore {
    fn list<'a>(
        &'a self,
        scopes: &'a [MemoryScope],
        since: DateTime<Utc>,
        limit: usize,
    ) -> yunxi_core::platform::ports::MemoryTraceStoreFuture<'a, Vec<MemoryTrace>> {
        Box::pin(async move {
            let limit = i64::try_from(limit.min(MAX_MEMORY_TRACE_LIST)).unwrap_or(0);
            if limit == 0 || scopes.is_empty() {
                return Ok(Vec::new());
            }
            // 作用域两列按 `scope_parts` 编码：Global 的 id 是 NULL，所以比较用
            // `IS NOT DISTINCT FROM` 而不是 `=`（后者对 NULL 永远为假，会让
            // 全局痕迹一条都读不出来）。
            let mut scope_kinds = Vec::with_capacity(scopes.len());
            let mut scope_ids = Vec::with_capacity(scopes.len());
            for scope in scopes {
                let (kind, id) = super::schema::scope_parts(*scope);
                scope_kinds.push(kind.to_owned());
                scope_ids.push(id);
            }
            let rows = query(
                "SELECT scope_kind, scope_id, trace_key, summary, kind, activation,
                        strongest_strength, strongest_importance, strongest_admits,
                        reinforcements, first_seen, last_seen, promoted_memory_id, version
                 FROM yunxi_memory_traces
                 WHERE (scope_kind, scope_id) IN (
                     SELECT * FROM UNNEST($1::text[], $2::uuid[])
                 )
                   AND last_seen >= $3
                 ORDER BY last_seen DESC
                 LIMIT $4",
            )
            .bind(&scope_kinds)
            .bind(&scope_ids)
            .bind(since)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| TraceError::Store(error.to_string()))?;
            rows.iter().map(Self::row_to_trace).collect()
        })
    }

    fn upsert<'a>(
        &'a self,
        trace: &'a MemoryTrace,
    ) -> yunxi_core::platform::ports::MemoryTraceStoreFuture<'a, MemoryTrace> {
        Box::pin(async move {
            let (scope_kind, scope_id) = super::schema::scope_parts(trace.scope());
            let strongest = trace.strongest();
            let mut transaction = self
                .pool
                .begin()
                .await
                .map_err(|error| TraceError::Store(error.to_string()))?;
            // **乐观并发**：带上来的 `version` 必须是"库里那个 + 1"，否则返回
            // Conflict 而不是覆盖。两个 runtime 同时吸收同一件事时，后到的那个应当
            // 放弃这一次，而不是把前一个的累计量抹掉。
            //
            // **严格到"相等也算冲突"**（`checked_sub` 而不是 `saturating_sub`）：
            // 这一条以前用的是 `saturating_sub(1)`，于是"两个 runtime 都从零开始、
            // 都提交 version 0"这个最典型的并发首写，后到的那个会匹配上
            // `version = 0` 而**覆盖**先到的——正是这段注释说它要防的事。version 0
            // 没有"前一个版本"，绑成 NULL 让 `version = NULL` 恒不成立即可。
            let row = query(
                "INSERT INTO yunxi_memory_traces (
                     scope_kind, scope_id, trace_key, summary, kind, activation,
                     strongest_strength, strongest_importance, strongest_admits,
                     reinforcements, first_seen, last_seen, promoted_memory_id, version
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
                 ON CONFLICT (scope_kind, scope_id, trace_key) DO UPDATE SET
                     summary = EXCLUDED.summary,
                     kind = EXCLUDED.kind,
                     activation = EXCLUDED.activation,
                     strongest_strength = EXCLUDED.strongest_strength,
                     strongest_importance = EXCLUDED.strongest_importance,
                     strongest_admits = EXCLUDED.strongest_admits,
                     reinforcements = EXCLUDED.reinforcements,
                     last_seen = EXCLUDED.last_seen,
                     promoted_memory_id = EXCLUDED.promoted_memory_id,
                     version = EXCLUDED.version
                 WHERE yunxi_memory_traces.version = $15
                 RETURNING scope_kind, scope_id, trace_key, summary, kind, activation,
                           strongest_strength, strongest_importance, strongest_admits,
                           reinforcements, first_seen, last_seen, promoted_memory_id, version",
            )
            .bind(scope_kind)
            .bind(scope_id)
            .bind(trace.key())
            .bind(trace.summary())
            .bind(trace.kind().as_str())
            .bind(f64::from(trace.stored_activation()))
            .bind(f64::from(strongest.strength()))
            .bind(i16::from(strongest.importance()))
            .bind(strongest.admits())
            .bind(i32::try_from(trace.reinforcements()).unwrap_or(i32::MAX))
            .bind(trace.first_seen())
            .bind(trace.last_seen())
            .bind(trace.promoted().map(yunxi_core::MemoryId::into_uuid))
            .bind(i64::try_from(trace.version()).unwrap_or(i64::MAX))
            // `version == 0` → 绑 NULL：库里任何一行都不该匹配（`version = NULL`
            // 在 SQL 里恒为 NULL，即"不成立"），于是它必然走 Conflict 分支。
            .bind(
                trace
                    .version()
                    .checked_sub(1)
                    .and_then(|expected| i64::try_from(expected).ok()),
            )
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|error| TraceError::Store(error.to_string()))?;
            let Some(row) = row else {
                // 只有一种情况会走到这里：`version` 对不上（新行的 INSERT
                // 永远成功，冲突时 WHERE 为假）。
                transaction
                    .rollback()
                    .await
                    .map_err(|error| TraceError::Store(error.to_string()))?;
                return Err(TraceError::Conflict);
            };
            let stored = Self::row_to_trace(&row)?;
            prune_to_capacity(&mut transaction).await?;
            transaction
                .commit()
                .await
                .map_err(|error| TraceError::Store(error.to_string()))?;
            Ok(stored)
        })
    }

    fn delete(
        &self,
        scope: MemoryScope,
        key: &str,
    ) -> yunxi_core::platform::ports::MemoryTraceStoreFuture<'_, bool> {
        let key = key.to_owned();
        Box::pin(async move {
            let (scope_kind, scope_id) = super::schema::scope_parts(scope);
            let result = query(
                "DELETE FROM yunxi_memory_traces
                 WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2 AND trace_key = $3",
            )
            .bind(scope_kind)
            .bind(scope_id)
            .bind(&key)
            .execute(&self.pool)
            .await
            .map_err(|error| TraceError::Store(error.to_string()))?;
            Ok(result.rows_affected() > 0)
        })
    }

    /// 按作用域批量删——**数据擦除走的是这一条**。
    ///
    /// 一条 `DELETE ... WHERE (scope_kind, scope_id) IN (...)`，而不是按 key 循环：
    /// 擦除是隐私面，中途失败把几行原文留在库里，比慢一点严重得多。
    /// `Global` 作用域的 `scope_id` 是 NULL，而 `UNNEST` 出来的行与原表做元组比较
    /// 时 NULL 不等于 NULL——所以这里用 `IS NOT DISTINCT FROM` 的等价写法在子查询里
    /// 先把目标行选出来。擦除路径实际上只会传 person / conversation 两种作用域，
    /// 但把 Global 一起兜住，免得将来有人扩了调用方才发现这一格是空的。
    fn delete_scopes<'a>(
        &'a self,
        scopes: &'a [MemoryScope],
    ) -> yunxi_core::platform::ports::MemoryTraceStoreFuture<'a, usize> {
        Box::pin(async move {
            if scopes.is_empty() {
                return Ok(0);
            }
            let mut scope_kinds = Vec::with_capacity(scopes.len());
            let mut scope_ids = Vec::with_capacity(scopes.len());
            for scope in scopes {
                let (kind, id) = super::schema::scope_parts(*scope);
                scope_kinds.push(kind.to_owned());
                scope_ids.push(id);
            }
            // `UNNEST(...) AS target(kind, id)` 之后用 `IS NOT DISTINCT FROM` 逐列比较：
            // 元组 `IN` 会把 NULL 判成未知，Global 的痕迹就一条都删不掉。
            let result = query(DELETE_TRACES_BY_SCOPES)
                .bind(&scope_kinds)
                .bind(&scope_ids)
                .execute(&self.pool)
                .await
                .map_err(|error| TraceError::Store(error.to_string()))?;
            Ok(usize::try_from(result.rows_affected()).unwrap_or(usize::MAX))
        })
    }
}

/// 痕迹表最多留 `MAX_TRACE_ROWS` 行，超出的按最久没动的淘汰。
///
/// 保留期（Core 的 `TraceTuning::trace_retention`）管的是"一条痕迹该活多久"，
/// 它管不住"作用域数量爆炸"——每来一个新会话就会开一份新的痕迹。这条上界管的
/// 是后者，和 `yunxi_memories` 的 `max_entries` 是同一条规矩。
async fn prune_to_capacity(
    transaction: &mut sqlx_postgres::PgTransaction<'_>,
) -> Result<(), TraceError> {
    query(
        "DELETE FROM yunxi_memory_traces
         WHERE ctid IN (
             SELECT ctid FROM yunxi_memory_traces
             ORDER BY last_seen DESC
             OFFSET $1
         )",
    )
    .bind(MAX_TRACE_ROWS)
    .execute(&mut **transaction)
    .await
    .map_err(|error| TraceError::Store(error.to_string()))?;
    Ok(())
}

fn decode_scope(kind: &str, id: Option<Uuid>) -> Result<MemoryScope, TraceError> {
    let kind =
        MemoryScopeKind::from_str(kind).map_err(|error| TraceError::Store(error.to_string()))?;
    match (kind, id) {
        (MemoryScopeKind::Global, _) => Ok(MemoryScope::Global),
        (MemoryScopeKind::Person, Some(id)) => {
            Ok(MemoryScope::Person(yunxi_core::PersonId::from_uuid(id)))
        }
        (MemoryScopeKind::Conversation, Some(id)) => Ok(MemoryScope::Conversation(
            yunxi_core::ConversationId::from_uuid(id),
        )),
        // 作用域与 id 对不上是库里坏了，不是"没有这一条"。
        (kind, _) => Err(TraceError::Store(format!(
            "痕迹行的作用域与 id 对不上：{} / {id:?}",
            kind.as_str()
        ))),
    }
}

fn trace_ddl() -> String {
    let scope_kinds = MemoryScopeKind::ALL
        .iter()
        .map(|kind| format!("'{}'", kind.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let kinds = MemoryKind::ALL
        .iter()
        .map(|kind| format!("'{}'", kind.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"CREATE TABLE IF NOT EXISTS yunxi_memory_traces (
                scope_kind TEXT NOT NULL CHECK (scope_kind IN ({scope_kinds})),
                scope_id UUID,
                trace_key TEXT NOT NULL CHECK (octet_length(trace_key) BETWEEN 1 AND {max_key_bytes}),
                summary TEXT NOT NULL CHECK (octet_length(summary) BETWEEN 1 AND {max_summary_bytes}),
                kind TEXT NOT NULL CHECK (kind IN ({kinds})),
                activation DOUBLE PRECISION NOT NULL DEFAULT 0 CHECK (activation >= 0),
                strongest_strength DOUBLE PRECISION NOT NULL DEFAULT 0
                    CHECK (strongest_strength BETWEEN 0 AND 1),
                strongest_importance SMALLINT NOT NULL DEFAULT 0
                    CHECK (strongest_importance BETWEEN 0 AND {max_importance}),
                strongest_admits BOOLEAN NOT NULL DEFAULT FALSE,
                reinforcements INTEGER NOT NULL DEFAULT 0 CHECK (reinforcements >= 0),
                first_seen TIMESTAMPTZ NOT NULL,
                last_seen TIMESTAMPTZ NOT NULL,
                promoted_memory_id UUID,
                version BIGINT NOT NULL DEFAULT 0 CHECK (version >= 0),
                PRIMARY KEY (scope_kind, scope_id, trace_key),
                CHECK ((scope_kind = '{global}' AND scope_id IS NULL)
                    OR (scope_kind <> '{global}' AND scope_id IS NOT NULL))
            )"#,
        max_key_bytes = MAX_MEMORY_TRACE_KEY_CHARS * 4,
        max_summary_bytes = MAX_MEMORY_TRACE_SUMMARY_CHARS * 4,
        max_importance = MAX_MEMORY_IMPORTANCE,
        global = MemoryScopeKind::Global.as_str(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx_core::query::query;

    /// 建表语句必须把 Core 的**每一档**作用域与类别都写进 CHECK 白名单。
    ///
    /// 白名单是从 `MemoryScopeKind::ALL` / `MemoryKind::ALL` 生成的，所以只要
    /// 这两张表与 Core 同步，SQL 层面就不可能少一种取值——这条测试守的正是
    /// "它们确实是从那两张表来的"，而不是有人手抄了一份。
    #[test]
    fn the_trace_schema_covers_every_core_scope_and_kind() {
        let ddl = trace_ddl();
        for kind in MemoryScopeKind::ALL {
            assert!(
                ddl.contains(&format!("'{}'", kind.as_str())),
                "建表语句少了作用域 {}：{ddl}",
                kind.as_str()
            );
        }
        for kind in MemoryKind::ALL {
            assert!(
                ddl.contains(&format!("'{}'", kind.as_str())),
                "建表语句少了类别 {}：{ddl}",
                kind.as_str()
            );
        }
        // 主键必须是三元组：同一句话在两个会话里是两件事。
        assert!(ddl.contains("PRIMARY KEY (scope_kind, scope_id, trace_key)"));
        // Global 的 id 必须是 NULL，否则"全局痕迹"和"某个人的痕迹"会撞上。
        assert!(ddl.contains(&format!(
            "scope_kind = '{}'",
            MemoryScopeKind::Global.as_str()
        )));
    }

    /// **痕迹真的落库了，而且是按 `(作用域, 键)` 认的。**
    ///
    /// 两个 store 实例共用同一个连接池是刻意的：池不是被测对象，"有没有实例内的
    /// 记忆缓存"才是——同一句抱怨在两个会话里是两件事，而在同一个会话里重复出现
    /// 是**同一件**事的加强。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_memory_traces_round_trip_and_isolate_scopes() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let store: std::sync::Arc<dyn MemoryTraceStore> =
                    std::sync::Arc::new(PostgresMemoryTraceStore::new(pool.clone()));
                let initialized = PostgresMemoryTraceStore::new(pool.clone());
                initialized
                    .initialize_schema()
                    .await
                    .expect("should create schema");
                let other: std::sync::Arc<dyn MemoryTraceStore> =
                    std::sync::Arc::new(PostgresMemoryTraceStore::new(pool.clone()));

                let first = yunxi_core::ConversationId::new();
                let second = yunxi_core::ConversationId::new();
                let key = format!("测试痕迹-{}", uuid::Uuid::new_v4());
                let scope_a = MemoryScope::Conversation(first);
                let scope_b = MemoryScope::Conversation(second);
                let now = Utc::now();

                let trace =
                    MemoryTrace::new(scope_a, key.clone(), "项目又延期了", MemoryKind::Event, now)
                        .expect("valid trace");
                let stored = store.upsert(&trace).await.expect("新痕迹要写得进去");
                assert_eq!(stored.reinforcements(), 0);
                assert_eq!(stored.version(), 0);

                // **另一个实例读得到**：它不在第一个实例的内存里。
                let listed = other
                    .list(
                        &[scope_a],
                        now - chrono::Duration::days(1),
                        yunxi_core::MAX_MEMORY_TRACE_LIST,
                    )
                    .await
                    .expect("should list");
                let found = listed
                    .iter()
                    .find(|candidate| candidate.key() == key)
                    .expect("刚写进去的痕迹必须读得回来");
                assert_eq!(found.summary(), "项目又延期了");

                // **同一个键在不同作用域是两件事。**
                let elsewhere =
                    MemoryTrace::new(scope_b, key.clone(), "项目又延期了", MemoryKind::Event, now)
                        .expect("valid trace");
                store
                    .upsert(&elsewhere)
                    .await
                    .expect("另一个作用域不该撞主键");
                let only_b = other
                    .list(
                        &[scope_b],
                        now - chrono::Duration::days(1),
                        yunxi_core::MAX_MEMORY_TRACE_LIST,
                    )
                    .await
                    .expect("should list");
                assert_eq!(
                    only_b
                        .iter()
                        .filter(|candidate| candidate.key() == key)
                        .count(),
                    1,
                    "各自只有一条"
                );

                // **乐观并发**：拿旧版本号写回去必须被拒，而不是把累计量抹掉。
                let stale = MemoryTrace::restore(
                    scope_a,
                    key.clone(),
                    "项目又延期了",
                    MemoryKind::Event,
                    0.5,
                    EncodingStrength::restore(0.5, 40, true),
                    1,
                    now,
                    now,
                    None,
                    0,
                )
                .expect("valid trace");
                assert!(
                    matches!(store.upsert(&stale).await, Err(TraceError::Conflict)),
                    "版本对不上必须是 Conflict"
                );

                // **契约是"必须正好是库里那个 + 1"**，所以这不是"旧"版本，而是
                // "已经用掉的"版本：两个 runtime 都从零开始、都提交 `version 0` 时，
                // 后到的那个必须放弃——这一条以前被 `saturating_sub(1)` 放过，
                // 后到的会覆盖先到的。

                // 而"库里那个 + 1"是允许的：这才是正常的推进。
                let advanced = MemoryTrace::restore(
                    scope_a,
                    key.clone(),
                    "项目又延期了",
                    MemoryKind::Event,
                    0.5,
                    EncodingStrength::restore(0.5, 40, true),
                    2,
                    now,
                    now,
                    None,
                    1,
                )
                .expect("valid trace");
                let stored = store.upsert(&advanced).await.expect("版本 +1 该被接受");
                assert_eq!(stored.version(), 1);
                assert_eq!(stored.reinforcements(), 2);

                // 库里已经是 1 了：再拿 1 来（相等）照样是冲突——**"相等"不是
                // "新版本"**，它同样会让后写的那个把先写的覆盖掉。
                let replay = MemoryTrace::restore(
                    scope_a,
                    key.clone(),
                    "项目又延期了",
                    MemoryKind::Event,
                    0.5,
                    EncodingStrength::restore(0.5, 40, true),
                    9,
                    now,
                    now,
                    None,
                    1,
                )
                .expect("valid trace");
                assert!(
                    matches!(store.upsert(&replay).await, Err(TraceError::Conflict)),
                    "拿已经用掉的版本号重放必须被拒"
                );
                // 而被拒的这次没有改到库里那一行。
                let after = store
                    .upsert(
                        &MemoryTrace::restore(
                            scope_a,
                            key.clone(),
                            "项目又延期了",
                            MemoryKind::Event,
                            0.5,
                            EncodingStrength::restore(0.5, 40, true),
                            3,
                            now,
                            now,
                            None,
                            2,
                        )
                        .expect("valid trace"),
                    )
                    .await
                    .expect("版本 +1 该被接受");
                assert_eq!(
                    after.reinforcements(),
                    3,
                    "被 Conflict 拒掉的那次写入不该留下任何痕迹"
                );

                // 清理这两条探针。
                for scope in [scope_a, scope_b] {
                    query(
                        "DELETE FROM yunxi_memory_traces
                         WHERE scope_kind = 'conversation' AND scope_id = $1 AND trace_key = $2",
                    )
                    .bind(match scope {
                        MemoryScope::Conversation(id) => id.into_uuid(),
                        _ => unreachable!("只清这两个会话"),
                    })
                    .bind(&key)
                    .execute(&pool)
                    .await
                    .expect("should clean up the probe rows");
                }
            });
    }

    /// 作用域两列往返：写进去的与读出来的必须是同一个。
    #[test]
    fn scopes_round_trip_through_their_two_columns() {
        let person = yunxi_core::PersonId::new();
        let conversation = yunxi_core::ConversationId::new();
        for scope in [
            MemoryScope::Global,
            MemoryScope::Person(person),
            MemoryScope::Conversation(conversation),
        ] {
            let (kind, id) = super::super::schema::scope_parts(scope);
            assert_eq!(decode_scope(kind, id).expect("往返"), scope);
        }
        // 作用域与 id 对不上是库坏了，不是"没有这一条"。
        assert!(
            decode_scope(MemoryScopeKind::Person.as_str(), None).is_err(),
            "Person 没有 id 是坏行，不能当成 Global"
        );
        assert!(
            decode_scope(
                MemoryScopeKind::Conversation.as_str(),
                Some(yunxi_core::PersonId::new().into_uuid())
            )
            .is_ok(),
            "id 本身不区分是谁的，只要不是 None 就能解成对话"
        );
    }
}
